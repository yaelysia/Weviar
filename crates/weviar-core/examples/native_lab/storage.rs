//! Synthetic file provider and data commands for emulator acceptance only.
//! The production desktop worker remains in terminal-prototype/storage.
use anyhow::{ensure,Context,Result};
use serde_json::{json,Value};
use sha2::{Digest,Sha256};
use std::{fs,io::{Read,Write},path::{Path,PathBuf},sync::Arc};
use weviar_core::{identity::{self,MemberRef},network::{CallTarget,NativeNode},
    rpc::{ErrorCode,RpcError},storage::{DataRequest,ObjectRef,ReadRequest,ReadStream,
        StorageContext,StorageFuture,StorageOperation,StorageProvider,WriteRequest,WriteStream}};

fn label(name:&str)->Result<()> {
    ensure!(!name.is_empty() && name.len()<=128 && name!="." && name!=".."
        && name.bytes().all(|b|b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-'|b'.')),"夹具文件名称无效。");
    Ok(())
}
fn sources(directory:&Path)->PathBuf {directory.join("storage-fixture").join("sources")}
fn object(owner:&MemberRef,id:String)->ObjectRef {
    ObjectRef {owner:owner.clone(),root:"synthetic-files".into(),grant_version:1,object_id:id,version:None}
}
fn object_id(name:&str)->String {identity::hex(&Sha256::digest(name.as_bytes()))}
fn available(path:&Path)->Result<Vec<PathBuf>> {
    let mut files=Vec::new();
    for entry in fs::read_dir(path)? {
        let entry=entry?;
        if entry.file_type()?.is_file() {files.push(entry.path());}
    }
    ensure!(files.len()<=128,"夹具最多保存128个源文件。");
    files.sort();Ok(files)
}
fn version(meta:&fs::Metadata)->Result<String> {
    Ok(format!("{}-{}",meta.len(),meta.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_nanos()))
}
fn entry(owner:&MemberRef,path:&Path)->Result<Value> {
    let name=path.file_name().and_then(|v|v.to_str()).context("夹具文件名不是UTF-8。")?;
    let meta=fs::metadata(path)?;
    let mut reference=object(owner,object_id(name));
    reference.version=Some(version(&meta)?);
    Ok(json!({"object":reference,"name":name,"directory":false,"size":meta.len(),
        "version":reference.version,"mime_type":"application/octet-stream","capabilities":{"read":true,"seek":true,"write":false}}))
}
struct Provider {owner:MemberRef,directory:PathBuf}
fn failure(error:impl std::fmt::Display)->RpcError {RpcError::before(ErrorCode::InvalidRequest,error.to_string())}
impl StorageProvider for Provider {
    fn control(&self,_context:StorageContext,operation:StorageOperation)->StorageFuture {
        let owner=self.owner.clone();let directory=self.directory.clone();
        Box::pin(async move {
            let root=json!({"object":object(&owner,"root".into()),"name":"Synthetic source files","directory":true,
                "size":Value::Null,"version":Value::Null,"granted":true,"enabled":true,
                "capabilities":{"list":true,"read":true,"write":false}});
            match operation {
                StorageOperation::Roots=>Ok(json!({"roots":[root]})),
                StorageOperation::Stat {reference} if reference.object_id=="root"=>Ok(root),
                StorageOperation::Stat {reference}=>{
                    let path=available(&directory).map_err(failure)?.into_iter().find(|path|
                        path.file_name().and_then(|v|v.to_str()).is_some_and(|name|object_id(name)==reference.object_id))
                        .ok_or_else(||RpcError::before(ErrorCode::NotFound,"夹具对象不存在。"))?;
                    entry(&owner,&path).map_err(failure)
                }
                StorageOperation::List {reference,after,limit,query,sort,order}=>{
                    if reference.object_id!="root" {return Err(failure("夹具对象不是目录。"));}
                    if sort.as_deref().is_some_and(|v|v!="name") {return Err(RpcError::before(ErrorCode::UnsupportedCapability,"夹具仅按名称排序。"));}
                    let mut entries:Vec<_>=available(&directory).map_err(failure)?.into_iter()
                        .map(|path|entry(&owner,&path)).collect::<Result<Vec<_>>>().map_err(failure)?;
                    if let Some(query)=query {entries.retain(|entry|entry["name"].as_str().is_some_and(|v|v.contains(&query)));}
                    if order.as_deref()==Some("desc") {entries.reverse();}
                    let start=after.map(|v|v.parse::<usize>()).transpose().map_err(failure)?.unwrap_or(0);
                    let end=start.saturating_add(limit.unwrap_or(128) as usize).min(entries.len());
                    if start>entries.len() {return Err(failure("夹具分页游标无效。"));}
                    let next=(end<entries.len()).then(||end.to_string());
                    Ok(json!({"entries":entries[start..end],"next":next}))
                }
                _=>Err(RpcError::before(ErrorCode::UnsupportedCapability,"此合成 provider 只提供源文件读取。")),
            }
        })
    }
    fn open_read(&self,_context:StorageContext,request:ReadRequest)->StorageFuture<ReadStream> {
        let directory=self.directory.clone();
        Box::pin(async move {
            use tokio::io::AsyncSeekExt;
            let path=available(&directory).map_err(failure)?.into_iter().find(|path|
                path.file_name().and_then(|v|v.to_str()).is_some_and(|name|object_id(name)==request.reference.object_id))
                .ok_or_else(||RpcError::before(ErrorCode::NotFound,"夹具源对象不存在。"))?;
            let mut file=tokio::fs::File::open(path).await.map_err(failure)?;
            let meta=file.metadata().await.map_err(failure)?;
            if let Some(expected)=request.reference.version {
                if version(&meta).map_err(failure)?!=expected {return Err(failure("夹具源文件版本已变化。"));}
            }
            let remaining=meta.len().checked_sub(request.offset).ok_or_else(||failure("读取偏移越界。"))?;
            file.seek(std::io::SeekFrom::Start(request.offset)).await.map_err(failure)?;
            let length=Some(remaining);
            Ok(ReadStream {reader:Box::new(file),length})
        })
    }
    fn open_write(&self,_context:StorageContext,_request:WriteRequest)->StorageFuture<WriteStream> {
        Box::pin(async {Err(RpcError::before(ErrorCode::UnsupportedCapability,"夹具接收由data_get执行。"))})
    }
}
pub fn register(node:&NativeNode,directory:&Path,owner:MemberRef)->Result<Value> {
    let directory=sources(directory);fs::create_dir_all(&directory)?;
    node.set_storage_provider(Arc::new(Provider {owner:owner.clone(),directory}))?;
    Ok(json!({"root":object(&owner,"root".into())}))
}
pub fn seed(directory:&Path,name:&str,size:u64)->Result<Value> {
    label(name)?;ensure!(size<=8*1024*1024,"合成文件最多8MiB。");
    let root=sources(directory);fs::create_dir_all(&root)?;
    ensure!(available(&root)?.len()<128,"夹具源文件数量已达到上限。");
    let mut file=fs::OpenOptions::new().write(true).create_new(true).open(root.join(name))?;
    let mut digest=Sha256::new();let mut offset=0u64;
    while offset<size {
        let length=(size-offset).min(64*1024) as usize;
        let bytes:Vec<u8>=(0..length).map(|i|(((offset+i as u64)*31+17)%251) as u8).collect();
        file.write_all(&bytes)?;digest.update(&bytes);offset+=length as u64;
    }
    file.sync_all()?;
    Ok(json!({"name":name,"size":size,"object_id":object_id(name),"sha256":identity::hex(&digest.finalize())}))
}
pub fn get(node:&NativeNode,directory:&Path,target:CallTarget,request:DataRequest,name:&str)->Result<Value> {
    label(name)?;let root=directory.join("storage-fixture").join("received");fs::create_dir_all(&root)?;
    let path=root.join(name);
    ensure!(!path.exists(),"同名夹具文件已存在。");
    let pending=tempfile::NamedTempFile::new_in(&root)?;
    let file=pending.reopen()?;
    let receipt=node.data_get(target,request,Box::new(tokio::fs::File::from_std(file)))?;
    pending.persist_noclobber(&path)?;
    let mut file=fs::File::open(&path)?;let mut digest=Sha256::new();let mut buffer=[0u8;64*1024];
    loop {let size=file.read(&mut buffer)?;if size==0 {break;}digest.update(&buffer[..size]);}
    Ok(json!({"receipt":receipt,"name":name,"size":fs::metadata(path)?.len(),"sha256":identity::hex(&digest.finalize())}))
}
pub fn put(node:&NativeNode,directory:&Path,target:CallTarget,request:DataRequest,name:&str)->Result<Value> {
    label(name)?;let file=fs::File::open(sources(directory).join(name))?;
    Ok(serde_json::to_value(node.data_put(target,request,Box::new(tokio::fs::File::from_std(file)))?)?)
}

#[tokio::test]
async fn advertised_version_and_offset_address_the_seeded_bytes() -> Result<()> {
    use tokio::io::AsyncReadExt;
    let tmp=tempfile::tempdir()?;
    seed(tmp.path(),"range.bin",32)?;
    let owner=MemberRef {endpoint:"01".repeat(32),member:"02".repeat(32),incarnation:"03".repeat(16)};
    let context=StorageContext {member:owner.clone(),owner_account:"fixture".into(),
        request_id:"read-range".into(),deadline_unix_ms:u64::MAX};
    let provider=Provider {owner,directory:sources(tmp.path())};
    let path=provider.directory.join("range.bin");
    let advertised=entry(&provider.owner,&path)?;
    assert_eq!(advertised["capabilities"]["seek"],true);
    let reference:ObjectRef=serde_json::from_value(advertised["object"].clone())?;
    assert!(reference.version.is_some());
    let mut request=ReadRequest {reference,offset:11,length:None};
    let mut stream=provider.open_read(context.clone(),request.clone()).await.unwrap();
    assert_eq!(stream.length,Some(21));
    let mut body=Vec::new();
    stream.reader.read_to_end(&mut body).await?;
    assert_eq!(body.as_slice(),&fs::read(&path)?[11..]);
    drop(stream);
    request.offset=33;
    assert!(provider.open_read(context.clone(),request.clone()).await.is_err());
    request.offset=11;
    fs::write(path,b"new revision")?;
    assert!(provider.open_read(context,request).await.is_err());
    Ok(())
}
