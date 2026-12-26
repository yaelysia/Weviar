#![cfg(feature = "rpc")]
use std::{collections::BTreeMap, fs, path::PathBuf, sync::{Arc,Mutex,atomic::{AtomicBool,AtomicUsize,Ordering}},time::Duration};
use serde_json::json;
use tokio::{io::{AsyncReadExt,AsyncWriteExt,DuplexStream},sync::Notify,time::timeout};
use weviar_core::{identity::{MemberRef,Profile,SigningIdentity},ledger::{Change,Instance,Proof},
    rpc::{self,Dispatcher,ErrorCode,ReadOnlySnapshot,SnapshotHandler,RpcError},
    storage::{DataClient,DataOperation,DataRequest,DataState,ObjectRef,StorageContext,StorageDispatcher,StorageOperation,
        StorageProvider,StorageFuture,ReadRequest,ReadStream,WriteRequest,WriteStream},
    tls::{AuthenticatedIo,NativeCredentials,NativeTls,NativeTrust}};

struct Fixture {profiles:Vec<Profile>,credentials:Vec<NativeCredentials>,signer:SigningIdentity,proof:Proof}
impl Fixture {
    fn new()->Self {
        let mut profiles=Vec::new();let mut credentials=Vec::new();
        for id in 1u8..=2 {
            let signer=SigningIdentity::from_seed(&[id;32]).unwrap();
            let credential=NativeCredentials::generate().unwrap();
            let member=MemberRef {endpoint:format!("{id:02x}").repeat(32),member:signer.member(),incarnation:format!("{id:02x}").repeat(16)};
            profiles.push(Profile::native(member,"storage fixture".into(),credential.native_access().unwrap()).unwrap());
            credentials.push(credential);
        }
        let signer=SigningIdentity::from_seed(&[1;32]).unwrap();
        let proof=Proof::create(profiles[0].clone(),&signer).unwrap().changed(&MemberRef::from(&profiles[0]),
            Change::Include(profiles[1].clone()),&signer).unwrap();
        Self {profiles,credentials,signer,proof}
    }
    fn member(&self,index:usize)->MemberRef {MemberRef::from(&self.profiles[index])}
    fn trust(&self)->NativeTrust {NativeTrust::from_verified_view(&self.proof.verify().unwrap()).unwrap()}
    async fn pair(&self,trust:NativeTrust)->(AuthenticatedIo<tokio_rustls::client::TlsStream<DuplexStream>>,
        AuthenticatedIo<tokio_rustls::server::TlsStream<DuplexStream>>) {
        let client=NativeTls::new(self.member(0),&self.credentials[0],trust.clone()).unwrap();
        let server=NativeTls::new(self.member(1),&self.credentials[1],trust).unwrap();
        let (left,right)=tokio::io::duplex(64*1024);
        let source=self.member(0);let target=self.member(1);
        let (client,server)=tokio::join!(client.connect(left,&target),server.accept(right,&source));
        (client.unwrap(),server.unwrap())
    }
}
#[derive(Clone)]
struct Intent {caller:MemberRef,name:String,state:&'static str,unknown_length:bool}
struct Files {
    directory:PathBuf,
    owner:MemberRef,
    intents:Mutex<BTreeMap<String,Intent>>,
    calls:AtomicUsize,
    writes:AtomicUsize,
    granted:AtomicBool,
    opened:Notify,
    held:Mutex<Vec<DuplexStream>>,
    closed:Mutex<Option<(u64,String)>>,
}
#[derive(Clone)]
struct Provider(Arc<Files>);
impl Provider {
    fn new(directory:PathBuf,owner:MemberRef)->Self {Self(Arc::new(Files {directory,owner,intents:Mutex::new(BTreeMap::new()),
        calls:AtomicUsize::new(0),writes:AtomicUsize::new(0),granted:AtomicBool::new(true),opened:Notify::new(),held:Mutex::new(Vec::new()),closed:Mutex::new(None)}))}
    fn object(&self,id:&str)->ObjectRef {ObjectRef {owner:self.0.owner.clone(),root:"fixture-root".into(),
        grant_version:1,object_id:id.into(),version:None}}
    fn context(&self,member:MemberRef,id:&str)->StorageContext {StorageContext {member,owner_account:"fixture-account".into(),
        request_id:id.into(),deadline_unix_ms:u64::MAX}}
    fn grant(files:&Files,reference:&ObjectRef)->Result<(),RpcError> {
        if !files.granted.load(Ordering::SeqCst) || reference.root!="fixture-root" || reference.grant_version!=1 {
            return Err(RpcError::before(ErrorCode::GrantRevoked,"fixture grant revoked"));
        }
        Ok(())
    }
}
impl StorageProvider for Provider {
    fn control(&self,context:StorageContext,operation:StorageOperation)->StorageFuture {
        let files=self.0.clone();
        Box::pin(async move {
            files.calls.fetch_add(1,Ordering::SeqCst);
            match operation {
                StorageOperation::AndroidRelease { download:true, alpha } => {
                    let mut package = Provider(files.clone()).object("apk");
                    package.version = Some("fixture-v1".into());
                    Ok(json!({"version":alpha.as_deref().unwrap_or("1.2.3"),"object":package}))
                }
                StorageOperation::Mkdir {parent,name}=>{
                    Self::grant(&files,&parent)?;
                    fs::create_dir(files.directory.join(&name)).map_err(|e|RpcError::before(ErrorCode::Conflict,e.to_string()))?;
                    if name=="uncertain" {std::future::pending::<()>().await;}
                    Ok(json!({"name":name,"directory":true}))
                }
                StorageOperation::BeginWrite {parent,name,intent_id,size,..}=>{
                    Self::grant(&files,&parent)?;
                    if files.directory.join(&name).exists() {return Err(RpcError::before(ErrorCode::Conflict,"existing target"));}
                    let mut intents=files.intents.lock().unwrap();
                    if intents.contains_key(&intent_id) {return Err(RpcError::before(ErrorCode::Conflict,"existing intent"));}
                    fs::OpenOptions::new().write(true).create_new(true).open(files.directory.join(format!("pending-{intent_id}"))).unwrap();
                    intents.insert(intent_id.clone(),Intent {caller:context.member,name,state:"ready",unknown_length:size.is_none()});
                    Ok(json!({"intent_id":intent_id,"state":"ready"}))
                }
                StorageOperation::Finish {intent_id,bytes_written}=>{
                    let mut intents=files.intents.lock().unwrap();let intent=intents.get_mut(&intent_id).unwrap();
                    if intent.caller!=context.member {return Err(RpcError::before(ErrorCode::PermissionDenied,"wrong caller"));}
                    if intent.state!="streaming" {return Err(RpcError::before(ErrorCode::Conflict,"not streaming"));}
                    fs::hard_link(files.directory.join(format!("pending-{intent_id}")),files.directory.join(&intent.name))
                        .map_err(|e|RpcError::before(ErrorCode::Conflict,e.to_string()))?;
                    fs::remove_file(files.directory.join(format!("pending-{intent_id}"))).unwrap();
                    intent.state="completed";
                    Ok(json!({"intent_id":intent_id,"state":"completed","bytes_written":bytes_written}))
                }
                StorageOperation::Abort {intent_id}=>{
                    let mut intents=files.intents.lock().unwrap();let intent=intents.get_mut(&intent_id).unwrap();
                    if intent.caller!=context.member {return Err(RpcError::before(ErrorCode::PermissionDenied,"wrong caller"));}
                    if intent.state!="completed" {
                        let path=files.directory.join(format!("pending-{intent_id}"));
                        if path.exists() {fs::remove_file(path).unwrap();} intent.state="aborted";
                    }
                    Ok(json!({"intent_id":intent_id,"state":intent.state}))
                }
                StorageOperation::Receipt {intent_id}=>{
                    let intents=files.intents.lock().unwrap();let intent=intents.get(&intent_id).unwrap();
                    if intent.caller!=context.member {return Err(RpcError::before(ErrorCode::PermissionDenied,"wrong caller"));}
                    Ok(json!({"intent_id":intent_id,"state":intent.state}))
                }
                StorageOperation::Stat {reference}=>{
                    Self::grant(&files,&reference)?;Ok(json!({"object":reference,"directory":true}))
                }
                _=>Err(RpcError::before(ErrorCode::UnsupportedCapability,"fixture operation")),
            }
        })
    }
    fn open_read(&self,_context:StorageContext,request:ReadRequest)->StorageFuture<ReadStream> {
        let files=self.0.clone();
        Box::pin(async move {
            Self::grant(&files,&request.reference)?;
            if request.reference.object_id=="stall" {
                let (reader,writer)=tokio::io::duplex(1024);
                files.held.lock().unwrap().push(writer);
                files.opened.notify_one();
                return Ok(ReadStream {reader:Box::new(reader),length:None});
            }
            let intent=files.intents.lock().unwrap().get(&request.reference.object_id).cloned().unwrap();
            let file=tokio::fs::File::open(files.directory.join(intent.name)).await.unwrap();
            let length=if intent.unknown_length {None}else{Some(file.metadata().await.unwrap().len())};
            Ok(ReadStream {reader:Box::new(file),length})
        })
    }
    #[cfg(unix)]
    fn resume_write(&self,context:StorageContext,request:WriteRequest,previous:String,hash:String)->StorageFuture<WriteStream> {
        let files=self.0.clone();
        Box::pin(async move {
            use std::os::fd::IntoRawFd;
            let intent=files.intents.lock().unwrap().get(&request.intent_id).cloned().unwrap();
            assert_eq!(context.member,intent.caller);
            assert_eq!(previous,"part-one");
            assert_eq!(intent.state,"streaming");
            let file=fs::OpenOptions::new().read(true).write(true)
                .open(files.directory.join(format!("pending-{}",request.intent_id))).unwrap();
            weviar_core::storage::fd::NativeFd {fd:file.into_raw_fd(),offset:request.offset,length:request.length}
                .into_verified_append(request.offset,&hash).await
        })
    }
    fn witness_write(&self, context:StorageContext, intent_id:String)
        -> Option<Box<dyn FnOnce(u64, String, Option<String>) -> StorageFuture<()> + Send>> {
        if intent_id != "item" || context.request_id != "part-one" { return None; }
        let files=self.0.clone();
        Some(Box::new(move |bytes,digest,_stamp| Box::pin(async move {
            *files.closed.lock().unwrap()=Some((bytes,digest));
            Ok(())
        })))
    }
    fn open_write(&self,context:StorageContext,request:WriteRequest)->StorageFuture<WriteStream> {
        let files=self.0.clone();
        Box::pin(async move {
            if !files.granted.load(Ordering::SeqCst) {return Err(RpcError::before(ErrorCode::GrantRevoked,"grant revoked"));}
            {
                let mut intents=files.intents.lock().unwrap();let intent=intents.get_mut(&request.intent_id).unwrap();
                if intent.caller!=context.member || intent.state!="ready" {
                    return Err(RpcError::before(ErrorCode::Conflict,"intent cannot reopen"));
                }
                intent.state="streaming";
            }
            files.writes.fetch_add(1,Ordering::SeqCst);
            let file=tokio::fs::OpenOptions::new().write(true)
                .open(files.directory.join(format!("pending-{}",request.intent_id))).await.unwrap();
            files.opened.notify_one();
            Ok(WriteStream {writer:Box::new(file)})
        })
    }
}
fn dispatcher(storage:Arc<StorageDispatcher>)->Arc<Dispatcher> {
    let dispatcher=Arc::new(Dispatcher::new("fixture-account".into(),Arc::new(SnapshotHandler::new(ReadOnlySnapshot::default()))).unwrap());
    dispatcher.set_storage(storage).unwrap();dispatcher
}
async fn data_client(fixture:&Fixture,storage:Arc<StorageDispatcher>,trust:NativeTrust)->(DataClient,tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (client,server)=fixture.pair(trust.clone()).await;
    let service=tokio::spawn(rpc::serve(server,dispatcher(storage),trust.clone()));
    (DataClient::connect(client,trust).await.unwrap(),service)
}
async fn settle(service:tokio::task::JoinHandle<anyhow::Result<()>>) {
    let _=timeout(Duration::from_secs(2),service).await.unwrap();
}

#[tokio::test]
async fn durable_mutation_receipts_reject_changed_params_and_do_not_replay_unknown() {
    let fixture=Fixture::new();let temp=tempfile::tempdir().unwrap();
    let provider=Provider::new(temp.path().to_owned(),fixture.member(1));
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    let context=provider.context(fixture.member(0),"mkdir-once");
    let operation=StorageOperation::Mkdir {parent:provider.object("root"),name:"created-once".into()};
    let first=storage.control(context.clone(),operation.clone()).await.unwrap();
    assert_eq!(storage.control(context.clone(),operation.clone()).await.unwrap(),first);
    drop(storage);
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    assert_eq!(storage.control(context.clone(),operation).await.unwrap(),first);
    assert_eq!(provider.0.calls.load(Ordering::SeqCst),1);
    let error=storage.control(context,StorageOperation::Mkdir {parent:provider.object("root"),name:"changed".into()}).await.unwrap_err();
    assert_eq!(error.code,ErrorCode::RequestConflict);assert!(!temp.path().join("changed").exists());

    let context=provider.context(fixture.member(0),"uncertain-mkdir");
    let operation=StorageOperation::Mkdir {parent:provider.object("root"),name:"uncertain".into()};
    assert!(timeout(Duration::from_millis(20),storage.control(context.clone(),operation.clone())).await.is_err());
    assert!(temp.path().join("uncertain").is_dir());drop(storage);
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    let error=storage.control(context.clone(),operation).await.unwrap_err();
    assert_eq!(error.code,ErrorCode::ResultUnknown);assert_eq!(provider.0.calls.load(Ordering::SeqCst),2);
    let receipt=storage.control(provider.context(fixture.member(0),"query-uncertain"),
        StorageOperation::RequestReceipt {request_id:context.request_id}).await.unwrap();
    assert_eq!(receipt["state"],"unknown");
    let mut wrong=provider.object("root");wrong.owner.incarnation="ff".repeat(16);
    assert_eq!(storage.control(provider.context(fixture.member(0),"wrong-owner"),
        StorageOperation::Stat {reference:wrong}).await.unwrap_err().code,ErrorCode::InvalidRequest);
    provider.0.granted.store(false,Ordering::SeqCst);
    assert_eq!(storage.control(provider.context(fixture.member(0),"revoked-grant"),
        StorageOperation::Mkdir {parent:provider.object("root"),name:"forbidden".into()}).await.unwrap_err().code,ErrorCode::GrantRevoked);
    assert!(!temp.path().join("forbidden").exists());
}

#[tokio::test]
async fn rejected_finish_remains_not_started_in_its_durable_receipt() {
    let fixture=Fixture::new();let temp=tempfile::tempdir().unwrap();
    let provider=Provider::new(temp.path().to_owned(),fixture.member(1));
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    let context=provider.context(fixture.member(0),"finish-before-stream");
    let operation=StorageOperation::Finish {intent_id:"never-streamed".into(),bytes_written:0};
    let error=storage.control(context.clone(),operation.clone()).await.unwrap_err();
    assert_eq!(error.code,ErrorCode::InvalidRequest);
    assert_eq!(error.execution,rpc::ExecutionState::NotStarted);
    assert_eq!(provider.0.calls.load(Ordering::SeqCst),0);
    drop(storage);
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    let repeated=storage.control(context,operation).await.unwrap_err();
    assert_eq!(repeated.code,ErrorCode::InvalidRequest);
    assert_eq!(repeated.execution,rpc::ExecutionState::NotStarted);
    let receipt=storage.control(provider.context(fixture.member(0),"query-rejected-finish"),
        StorageOperation::RequestReceipt {request_id:"finish-before-stream".into()}).await.unwrap();
    assert_eq!(receipt["state"],"completed");
    assert_eq!(receipt["error"]["execution"],"not_started");
    assert_eq!(provider.0.calls.load(Ordering::SeqCst),0);
}

#[tokio::test]
async fn sequential_bodies_known_and_unknown_sizes_finish_with_durable_file_receipts() {
    let fixture=Fixture::new();let temp=tempfile::tempdir().unwrap();let trust=fixture.trust();
    let provider=Provider::new(temp.path().to_owned(),fixture.member(1));
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    for known in [true,false] {
        let id=if known {"known"}else{"unknown"};let bytes=vec![if known {19}else{31};384*1024+37];
        let length=known.then_some(bytes.len() as u64);
        storage.control(provider.context(fixture.member(0),&format!("begin-{id}")),StorageOperation::BeginWrite {
            parent:provider.object("root"),name:format!("{id}.bin"),mime_type:None,size:length,intent_id:id.into()
        }).await.unwrap();
        let (mut client,service)=data_client(&fixture,storage.clone(),trust.clone()).await;
        let request=DataRequest::new(format!("put-{id}"),DataOperation::Write {intent_id:id.into(),offset:0,length},Duration::from_secs(5));
        let receipt=client.put(request.clone(),Box::new(std::io::Cursor::new(bytes.clone()))).await.unwrap();
        assert_eq!(receipt.state,DataState::Completed);assert_eq!(receipt.bytes_transferred,bytes.len() as u64);
        client.close().await;settle(service).await;
        // Lost acceptance/response recovery uses the same stream receipt, without
        // opening the file again, even if the requester presents a body again.
        let (mut repeated,service)=data_client(&fixture,storage.clone(),trust.clone()).await;
        let replay=repeated.put(request,Box::new(std::io::Cursor::new(bytes.clone()))).await.unwrap();
        assert_eq!(replay.bytes_transferred,receipt.bytes_transferred);repeated.close().await;settle(service).await;
        let receipt=storage.control(provider.context(fixture.member(0),&format!("receipt-{id}")),
            StorageOperation::Receipt {intent_id:id.into()}).await.unwrap();
        assert_eq!(receipt["stream_receipt"]["state"],"completed");
        storage.control(provider.context(fixture.member(0),&format!("finish-{id}")),
            StorageOperation::Finish {intent_id:id.into(),bytes_written:bytes.len() as u64}).await.unwrap();
        assert_eq!(fs::read(temp.path().join(format!("{id}.bin"))).unwrap(),bytes);
        let (mut reader,service)=data_client(&fixture,storage.clone(),trust.clone()).await;
        let request=DataRequest::new(format!("get-{id}"),DataOperation::Read {object:provider.object(id),offset:0,length:if known {None}else{Some(bytes.len() as u64+1000)}},Duration::from_secs(5));
        let mut received=Vec::new();let read=reader.get(request,&mut received).await.unwrap();
        assert_eq!(read.state,DataState::Completed);assert_eq!(received,bytes);reader.close().await;settle(service).await;
        let (mut reader,service)=data_client(&fixture,storage.clone(),trust.clone()).await;
        let request=DataRequest::new(format!("bounded-get-{id}"),DataOperation::Read {object:provider.object(id),offset:0,length:Some(4096)},Duration::from_secs(5));
        let mut prefix=Vec::new();let read=reader.get(request,&mut prefix).await.unwrap();
        assert_eq!(read.bytes_transferred,4096);assert_eq!(prefix,&bytes[..4096]);reader.close().await;settle(service).await;
    }
    assert_eq!(provider.0.writes.load(Ordering::SeqCst),2);
}

#[tokio::test]
async fn incomplete_file_does_not_reopen_or_publish_and_abort_preserves_other_files() {
    let fixture=Fixture::new();let temp=tempfile::tempdir().unwrap();let trust=fixture.trust();
    fs::write(temp.path().join("untouched"),b"existing").unwrap();
    let provider=Provider::new(temp.path().to_owned(),fixture.member(1));
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    storage.control(provider.context(fixture.member(0),"begin-short"),StorageOperation::BeginWrite {
        parent:provider.object("root"),name:"short.bin".into(),mime_type:None,size:Some(100),intent_id:"short".into()
    }).await.unwrap();
    let (mut client,service)=data_client(&fixture,storage.clone(),trust.clone()).await;
    let request=DataRequest::new("put-short".into(),DataOperation::Write {intent_id:"short".into(),offset:0,length:Some(100)},Duration::from_secs(3));
    // Keep the source open until the receiver has actually claimed/opened
    // the intent. An immediately short Cursor can fail in Hyper before any
    // request is sent, which correctly leaves the intent available.
    let (reader,mut source)=tokio::io::duplex(1024);
    let observed=provider.0.clone();
    let producer=tokio::spawn(async move {
        source.write_all(&[1;5]).await.unwrap();
        timeout(Duration::from_secs(4),observed.opened.notified()).await
            .expect("short upload never opened the destination");
        source.shutdown().await.unwrap();
    });
    let outcome=client.put(request,Box::new(reader)).await;
    producer.await.unwrap();
    assert_eq!(provider.0.writes.load(Ordering::SeqCst),1,"first attempt must reach the receiver");
    assert!(outcome.is_err() || outcome.unwrap().state!=DataState::Completed);
    client.close().await;settle(service).await;
    assert!(!temp.path().join("short.bin").exists());
    let (mut client,service)=data_client(&fixture,storage.clone(),trust).await;
    let request=DataRequest::new("must-not-reopen".into(),DataOperation::Write {intent_id:"short".into(),offset:0,length:None},Duration::from_secs(3));
    let error=client.put(request,Box::new(std::io::Cursor::new(vec![2;100]))).await.unwrap_err();
    assert_eq!(error.code,ErrorCode::RequestConflict);client.close().await;settle(service).await;
    assert_eq!(provider.0.writes.load(Ordering::SeqCst),1);
    assert!(storage.control(provider.context(fixture.member(0),"finish-short"),
        StorageOperation::Finish {intent_id:"short".into(),bytes_written:5}).await.is_err());
    storage.control(provider.context(fixture.member(0),"abort-short"),StorageOperation::Abort {intent_id:"short".into()}).await.unwrap();
    assert!(!temp.path().join("pending-short").exists());assert_eq!(fs::read(temp.path().join("untouched")).unwrap(),b"existing");
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_upload_resumes_only_the_verified_prefix_in_the_original_intent() {
    use sha2::{Digest,Sha256};
    let fixture=Fixture::new();
    let temp=tempfile::tempdir().unwrap();
    let provider=Provider::new(temp.path().to_owned(),fixture.member(1));
    let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
    storage.control(provider.context(fixture.member(0),"begin"),StorageOperation::BeginWrite {
        parent:provider.object("root"),name:"test.bin".into(),mime_type:None,size:Some(8),intent_id:"item".into()
    }).await.unwrap();
    let (mut client,server)=data_client(&fixture,storage.clone(),fixture.trust()).await;
    let first=DataRequest::new("part-one".into(),DataOperation::Write{
        intent_id:"item".into(),offset:0,length:Some(8)},Duration::from_secs(5));
    let (reader,mut input)=tokio::io::duplex(32);
    let sending=tokio::spawn(async move { client.put(first,Box::new(reader)).await });
    input.write_all(b"start").await.unwrap();
    timeout(Duration::from_secs(3),async {
        while fs::metadata(temp.path().join("pending-item")).unwrap().len()!=5 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    storage.changed();
    let _=sending.await.unwrap();
    settle(server).await;
    assert_eq!(provider.0.closed.lock().unwrap().as_ref(),Some(&(5,format!("{:x}", Sha256::digest(b"start")))));
    assert!(!temp.path().join("test.bin").exists());
    let (client,server)=data_client(&fixture,storage.clone(),fixture.trust()).await;
    let second=DataRequest::new("part-two".into(),DataOperation::ResumeWrite{
        intent_id:"item".into(),previous:"part-one".into(),offset:5,length:3,
        prefix_sha256:format!("{:x}",Sha256::digest(b"start"))},Duration::from_secs(5));
    let mut client=client.with_progress_lease();
    let receipt=client.put(second,Box::new(std::io::Cursor::new(b"end"))).await.unwrap();
    assert_eq!((receipt.state,receipt.bytes_transferred),(DataState::Completed,8));
    client.close().await;
    settle(server).await;
    storage.control(provider.context(fixture.member(0),"finish"),
        StorageOperation::Finish{intent_id:"item".into(),bytes_written:8}).await.unwrap();
    assert_eq!(fs::read(temp.path().join("test.bin")).unwrap(),b"startend");
}

#[tokio::test]
async fn grant_change_and_member_retirement_terminate_inflight_data_reads() {
    for retire in [false,true] {
        let fixture=Fixture::new();let temp=tempfile::tempdir().unwrap();let trust=fixture.trust();
        let provider=Provider::new(temp.path().to_owned(),fixture.member(1));
        let storage=Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider.clone())).unwrap());
        let (mut client,service)=data_client(&fixture,storage.clone(),trust.clone()).await;
        let request=DataRequest::new("stalled-read".into(),DataOperation::Read {object:provider.object("stall"),offset:0,length:None},Duration::from_secs(3));
        let receiver=tokio::spawn(async move {let mut bytes=Vec::new();client.get(request,&mut bytes).await});
        timeout(Duration::from_secs(4),provider.0.opened.notified()).await
            .expect("stalled read never opened the source before revocation");
        if retire {
            let proof=fixture.proof.changed(&fixture.member(0),Change::Remove(Instance::from(&fixture.profiles[0])),&fixture.signer).unwrap();
            trust.update_verified_view(&proof.verify().unwrap()).unwrap();
        } else {provider.0.granted.store(false,Ordering::SeqCst);storage.changed();}
        assert!(timeout(Duration::from_secs(1),receiver).await.unwrap().unwrap().is_err());
        settle(service).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn detached_fd_reads_nonseekable_unknown_length_and_closes_on_drop() {
    use std::os::fd::{FromRawFd,IntoRawFd};
    use weviar_core::storage::fd::NativeFd;
    let mut fds=[-1;2];assert_eq!(unsafe {libc::pipe(fds.as_mut_ptr())},0);
    let mut writer=unsafe {fs::File::from_raw_fd(fds[1])};
    std::io::Write::write_all(&mut writer,b"pipe-content").unwrap();drop(writer);
    let mut stream=NativeFd {fd:fds[0],offset:0,length:None}.into_reader().unwrap();
    let mut bytes=Vec::new();stream.reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes,b"pipe-content");assert_eq!(stream.length,None);drop(stream);
    use std::os::unix::net::UnixStream;
    let (owned,mut peer)=UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    drop(NativeFd {fd:owned.into_raw_fd(),offset:0,length:None});
    let mut byte=[0;1];
    assert_eq!(std::io::Read::read(&mut peer,&mut byte).unwrap(),0,"unconsumed callback FD must close");

    let (owned,mut peer)=UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut pending=NativeFd {fd:owned.into_raw_fd(),offset:0,length:None}.into_reader().unwrap();
    let task=tokio::spawn(async move {let mut byte=[0;1];pending.reader.read_exact(&mut byte).await});
    tokio::task::yield_now().await;
    task.abort();let _=task.await;
    assert_eq!(std::io::Read::read(&mut peer,&mut byte).unwrap(),0,"cancelled nonseekable read must close its FD");
}

#[tokio::test]
async fn upload_receipt_for_another_file_intent_is_rejected() {
    use bytes::Bytes;
    use http_body_util::{BodyExt,Full};
    use hyper_util::rt::TokioIo;
    let fixture=Fixture::new();let trust=fixture.trust();
    let (client,server)=fixture.pair(trust.clone()).await;
    let (io,_)=server.into_parts();
    let server=tokio::spawn(async move {
        let service=hyper::service::service_fn(|request:hyper::Request<hyper::body::Incoming>|async move {
            request.into_body().collect().await.unwrap();
            let receipt=json!({"protocol":1,"request_id":"bound-upload","intent_id":"another-file",
                "bytes_transferred":5,"state":"completed"});
            Ok::<_,std::convert::Infallible>(hyper::Response::builder().status(200).header("Connection","close")
                .header("Content-Type","application/json").body(Full::new(Bytes::from(receipt.to_string()))).unwrap())
        });
        hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(io),service).await
    });
    let mut client=DataClient::connect(client,trust).await.unwrap();
    let request=DataRequest::new("bound-upload".into(),DataOperation::Write {
        intent_id:"selected-file".into(),offset:0,length:Some(5)},Duration::from_secs(3));
    let error=client.put(request,Box::new(std::io::Cursor::new(vec![1;5]))).await.unwrap_err();
    assert_eq!(error.code,ErrorCode::InvalidResponse);
    assert_eq!(error.execution,weviar_core::rpc::ExecutionState::Unknown);
    client.close().await;let _=timeout(Duration::from_secs(2),server).await.unwrap();
}

#[tokio::test]
async fn apk_delivery_uses_authenticated_storage_and_a_versioned_object() {
    use rpc::{RpcClient, RpcOperation, RpcRequest, RpcResponse};
    let fixture = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let trust = fixture.trust();
    let provider = Provider::new(temp.path().to_owned(), fixture.member(1));
    let body = vec![33; 132 * 1024 + 7];
    fs::write(temp.path().join("app.apk"), &body).unwrap();
    provider.0.intents.lock().unwrap().insert("apk".into(), Intent {
        caller:fixture.member(0), name:"app.apk".into(), state:"complete", unknown_length:false
    });
    let storage = Arc::new(StorageDispatcher::new(fixture.member(1),temp.path(),Arc::new(provider)).unwrap());
    let (client,server) = fixture.pair(trust.clone()).await;
    let service = tokio::spawn(rpc::serve(server,dispatcher(storage.clone()),trust.clone()));
    let mut control = RpcClient::connect(client,trust.clone()).await.unwrap();
    let operation = serde_json::from_value::<RpcOperation>(json!({
        "method":"storage","operation":{"method":"storage.android_release","download":true}
    })).unwrap();
    let result = control.call(RpcRequest::new("catalog".into(),operation,Duration::from_secs(5))).await.unwrap();
    let RpcResponse::Ok {result,..} = result else { panic!("catalog rejected"); };
    assert_eq!(result["version"], "1.2.3");
    let operation = serde_json::from_value::<RpcOperation>(json!({
        "method":"storage","operation":{"method":"storage.android_release","download":true,"alpha":"1.2.1-alpha.5"}
    })).unwrap();
    let result = control.call(RpcRequest::new("alpha".into(),operation,Duration::from_secs(5))).await.unwrap();
    let RpcResponse::Ok {result,..} = result else { panic!("alpha rejected"); };
    assert_eq!(result["version"], "1.2.1-alpha.5");
    let object: ObjectRef = serde_json::from_value(result["object"].clone()).unwrap();
    assert_eq!(object.owner, fixture.member(1));
    assert_eq!(object.version.as_deref(), Some("fixture-v1"));
    drop(control);
    settle(service).await;
    let (mut reader,service) = data_client(&fixture,storage,trust).await;
    let request = DataRequest::new("apk-download".into(),DataOperation::Read {
        object, offset:0, length:Some(body.len() as u64)
    },Duration::from_secs(5));
    let mut received = Vec::new();
    let result = reader.get(request,&mut received).await.unwrap();
    assert_eq!(result.state,DataState::Completed);
    assert_eq!(received,body);
    reader.close().await;
    settle(service).await;
}
