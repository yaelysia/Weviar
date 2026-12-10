//! A package is acquired only from the fixed official release repository.
 //! The receiver allocates a private scratch slot; no request supplies a local
 //! install path. SFTP only writes scratch bytes. A separately verified sealed
 //! snapshot is the sole input of the existing installer.
use super::*;
use crate::storage::{rclone,reservation::MemberRef};
use serde::{Deserialize,Serialize};
use std::io::Write;

#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Package {
    pub repository:String,
    pub version:String,
    pub target:String,
    pub name:String,
    pub size:u64,
    pub digest:String,
}
impl Package{
    fn asset(&self)->Value {json!({"name":self.name,"size":self.size,"digest":self.digest})}
    fn validate(&self,config:&Value)->Result<()>{
        ensure!(config["repository"]==REPOSITORY&&self.repository==REPOSITORY,"发行仓库不匹配。");
        version_key(&self.version)?;
        ensure!(self.name.ends_with(".zip")&&self.name.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'-'|b'_'|b'.')),"安装包名称无效。");
        let release=json!({"assets":[self.asset()]});
        release_asset(&release,config,&self.target,&self.version)?;
        Ok(())
    }
}
pub(crate) fn valid_id(id:&str)->bool{
    id.len()==32&&id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
fn lock(path:&Path)->Result<File>{
    Ok(OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?)
}
fn record(path:&Path,value:&Value)->Result<()>{
    write_json(path,value)?;
    OpenOptions::new().write(true).open(path)?.sync_all()?;
    #[cfg(unix)] File::open(path.parent().context("状态文件缺少目录。")?)?.sync_all()?;
    Ok(())
}
fn now()->u64{
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub(crate) struct Cached {
    pub package:Package,
    pub path:PathBuf,
    _pin:File,
}
pub(crate) fn acquire(app:&Path,state:&Path,version:&str,target:&str)->Result<Cached>{
    version_key(version)?;
    let config=json_file(&app.join("wevia-release.json"))?;
    ensure!(config["repository"]==REPOSITORY,"发行配置不属于 Weviar。");
    let (release,authenticated)=release(&format!("tags/v{version}"))?.context("所选正式发行不存在。")?;
    ensure!(release_version(&release)?==version,"发行包与所选版本不一致。");
    let asset=release_asset(&release,&config,target,version)?;
    let package=Package{repository:REPOSITORY.into(),version:version.into(),target:target.into(),
        name:asset["name"].as_str().context("发行包名称无效。")?.into(),size:asset["size"].as_u64().context("发行包大小无效。")?,
        digest:asset["digest"].as_str().context("发行包摘要无效。")?.into()};
    package.validate(&config)?;
    let folder=state.join("updates/package-cache");
    private_directory(&folder)?;
    let guard=lock(&folder.join("cache.lock"))?;
    guard.lock()?;
    let path=folder.join(format!("{}-{}.zip",package.name.trim_end_matches(".zip"),&package.digest[7..]));
    let pin=lock(&path.with_extension("lock"))?;
    // The cache lock serializes publication. A reader's shared lease prevents
    // eviction while Rclone still opens the cached archive by path.
    if verify_archive(asset,&path).is_err(){
        pin.lock()?;
        let temp=tempfile::Builder::new().prefix("download-").tempdir_in(&folder)?;
        let archive=temp.path().join("asset.zip");
        download(version,asset,&archive,authenticated)?;
        OpenOptions::new().write(true).open(&archive)?.sync_all()?;
        if path.exists(){fs::remove_file(&path)?;}
        fs::rename(&archive,&path)?;
        pin.unlock()?;
    }
    pin.lock_shared()?;
    prune_cache(&folder,&path);
    Ok(Cached{package,path,_pin:pin})
}
fn prune_cache(folder:&Path,current:&Path){
    let Ok(entries)=fs::read_dir(folder)else{return;};
    let mut items=entries.flatten().filter(|p|p.path().extension().and_then(|e|e.to_str())==Some("zip"))
        .map(|p|(p.metadata().and_then(|m|m.modified()).ok(),p.path())).collect::<Vec<_>>();
    items.sort_by_key(|(time,_)|*time);
    let mut count=items.len();
    for (_,path) in items{
        if count<=4{break;}
        if path==current{continue;}
        if let Ok(pin)=lock(&path.with_extension("lock")){
            if pin.try_lock().is_ok()&&fs::remove_file(&path).is_ok(){
                count-=1;drop(pin);let _=fs::remove_file(path.with_extension("lock"));
            }
        }
    }
}

#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request{
    pub id:String,
    pub provider:MemberRef,
    pub recipient:MemberRef,
    pub package:Package,
}
impl Request{
    fn validate(&self,app:&Path,state:&Path)->Result<()>{
        ensure!(valid_id(&self.id),"安装包暂存编号无效。");
        self.provider.check(state)?;
        ensure!(self.recipient==MemberRef::local(state)?&&self.provider!=self.recipient,"安装包所属节点身份不匹配。");
        let config=json_file(&app.join("wevia-release.json"))?;
        self.package.validate(&config)?;
        ensure!(self.package.target==arch(),"安装包平台与本机不匹配。");
        ensure!(version_key(&self.package.version)?>version_key(&version(app)?)?,"目标已经是所选版本或更新版本。");
        Ok(())
    }
}
fn incoming(state:&Path,id:&str)->Result<PathBuf>{
    ensure!(valid_id(id),"安装包暂存编号无效。");
    Ok(state.join("updates/incoming").join(id))
}
fn read(folder:&Path)->Result<Value>{json_file(&folder.join("receipt.json"))}
fn update(folder:&Path,row:&mut Value,phase:&str,message:Option<String>)->Result<()>{
    row["phase"]=json!(phase);
    if let Some(m)=message{row["message"]=json!(m);}
    record(&folder.join("receipt.json"),row)
}
fn check_request(row:&Value,request:&Request)->Result<()>{
    ensure!(row["request"]==serde_json::to_value(request)?,"安装包请求编号已用于不同的任务。");
    Ok(())
}
// SFTP absolute paths use /C:/... on Windows. No user input chooses the
// destination; the provider receives only the owner-allocated scratch path.
fn wire_dir(folder:&Path)->Result<String>{
    let path=dunce::canonicalize(folder)?;
    let raw=path.to_str().context("暂存路径不是有效文本。")?;
    #[cfg(windows)]
    let raw=format!("/{}",raw.replace('\\',"/"));
    #[cfg(not(windows))]
    let raw=raw.to_owned();
    ensure!(raw.starts_with('/')&&!raw.starts_with("//")&&!raw.bytes().any(|b|b<32),"当前状态目录不能映射到 SFTP 暂存区。");
    #[cfg(windows)]
    ensure!(raw.as_bytes().get(2..4)==Some(b":/"),"安装包暂存区必须位于可访问的本机驱动器。");
    Ok(raw)
}
fn expire_prepared(root:&Path)->Result<usize>{
    let mut count=0;
    for entry in fs::read_dir(root)?{
        let entry=entry?;
        if !entry.file_name().to_str().is_some_and(valid_id)||!entry.file_type()?.is_dir(){continue;}
        let folder=entry.path();
        let Ok(guard)=lock(&folder.join("stage.lock"))else{continue;};
        if guard.try_lock().is_err(){continue;}
        let Ok(mut row)=read(&folder)else{continue;};
        if row["phase"]=="prepared"{
            if now().saturating_sub(row["created"].as_u64().unwrap_or(0))>86400{
                update(&folder,&mut row,"expired",None)?;
                let _=fs::remove_file(folder.join("upload.zip"));
                let _=fs::remove_file(folder.join("witness"));
                let _=fs::remove_file(folder.join("sealed.zip"));
            }else{count+=1;}
        }
    }
    Ok(count)
}

pub(crate) fn prepare(app:&Path,state:&Path,request:&Request)->Result<Value>{
    request.validate(app,state)?;
    let folder=incoming(state,&request.id)?;
    let root=folder.parent().unwrap();
    private_directory(root)?;
    let admission=lock(&root.join("admission.lock"))?;
    admission.lock()?;
    let count=expire_prepared(root)?;
    private_directory(&folder)?;
    let guard=lock(&folder.join("stage.lock"))?;
    guard.lock()?;
    let row=if folder.join("receipt.json").is_file(){
        let row=read(&folder)?;
        check_request(&row,request)?;
        row
    }else{
        ensure!(count<4,"目标节点的安装包暂存任务已满。");
        let witness=rclone::token()?;
        let row=json!({"request":request,"created":now(),"phase":"prepared","witness":witness});
        record(&folder.join("receipt.json"),&row)?;
        row
    };
    let mut result=json!({"phase":row["phase"],"request":request});
    if row["phase"]=="prepared"{
        let witness=row["witness"].as_str().filter(|v|valid_id(v)).context("暂存路径证明无效。")?;
        let path=folder.join("witness");
        // A crash before witness publication can be repaired from the
        // immutable prepared receipt. Never create a second scratch slot.
        match File::create_new(&path){
            Ok(mut file)=>{file.write_all(witness.as_bytes())?;file.sync_all()?;}
            Err(e) if e.kind()==io::ErrorKind::AlreadyExists=>{
                ensure!(fs::read(&path)?==witness.as_bytes(),"暂存路径证明已变化。");
            }
            Err(e)=>return Err(e.into()),
        }
        result["directory"]=json!(wire_dir(&folder)?);
        result["witness"]=row["witness"].clone();
    }
    Ok(result)
}

// The uploaded file is scratch, not the installation input. Copy into an
// owner-created sealed snapshot and verify that exact snapshot. A truncated,
// oversized, symlinked or modified upload cannot be published as an update.
fn seal(folder:&Path,package:&Package)->Result<()>{
    let upload=folder.join("upload.zip");
    let sealed=folder.join("sealed.zip");
    if sealed.is_file(){return verify_archive(&package.asset(),&sealed);}
    let meta=fs::symlink_metadata(&upload)?;
    ensure!(meta.is_file()&&meta.len()==package.size,"安装包传输不完整或大小不符。");
    let mut input=File::open(&upload)?;
    ensure!(input.metadata()?.is_file()&&same_file::Handle::from_file(input.try_clone()?)?==same_file::Handle::from_path(&upload)?,"安装包暂存文件已变化。");
    let mut temp=tempfile::NamedTempFile::new_in(folder)?;
    ensure!(io::copy(&mut (&mut input).take(package.size+1),&mut temp)?==package.size,"安装包传输不完整或大小不符。");
    temp.as_file().sync_all()?;
    verify_archive(&package.asset(),temp.path())?;
    temp.persist_noclobber(&sealed)?;
    Ok(())
}

// Admission is invoked with the node's existing lifecycle lock held, after
// checking ordinary/owner-side copy occupancy. The staged installer takes the
// same operation lock as the direct updater.
pub(crate) fn admit(app:&Path,state:&Path,request:&Request,workbench:bool)->Result<Option<Child>>{
    let folder=incoming(state,&request.id)?;
    let guard=lock(&folder.join("stage.lock"))?;
    guard.lock()?;
    let mut row=read(&folder)?;
    check_request(&row,request)?;
    if row["phase"]=="installing"||row["phase"]=="complete"{return Ok(None);}
    ensure!(row["phase"]=="prepared"&&now().saturating_sub(row["created"].as_u64().unwrap_or(0))<=86400,"安装包暂存请求已结束或过期。");
    request.validate(app,state)?;
    if let Err(e)=seal(&folder,&request.package){
        update(&folder,&mut row,"error",Some(e.to_string()))?;
        let _=fs::remove_file(folder.join("upload.zip"));
        let _=fs::remove_file(folder.join("witness"));
        return Err(e);
    }
    update(&folder,&mut row,"installing",None)?;
    let result=spawn(app,state,"install-staged",&request.id,workbench);
    match result{
        Ok(child)=>Ok(Some(child)),
        Err(e)=>{
            update(&folder,&mut row,"error",Some(e.to_string()))?;
            for file in ["witness","upload.zip","sealed.zip"]{let _=fs::remove_file(folder.join(file));}
            Err(e)
        }
    }
}
pub(crate) fn status(state:&Path,request:&Request)->Result<Value>{
    let row=read(&incoming(state,&request.id)?)?;
    check_request(&row,request)?;
    ensure!(request.recipient==MemberRef::local(state)?,"安装包所属节点身份已变化。");
    request.provider.check(state)?;
    Ok(json!({"phase":row["phase"],"message":row["message"],"request_id":request.id,"version":request.package.version}))
}
pub(super) fn run_install(app:&Path,state:&Path,pid:u32,id:&str,workbench:bool)->Result<()>{
    let folder=incoming(state,id)?;
    let guard=lock(&folder.join("stage.lock"))?;
    guard.lock()?;
    let mut row=read(&folder)?;
    let request:Request=serde_json::from_value(row["request"].clone())?;
    ensure!(request.id==id&&row["phase"]=="installing","没有已受理的暂存安装请求。");
    let report=|mut value:Value|->Result<()>{
        value["request_id"]=json!(id);
        value["latest"]=json!(request.package.version);
        record(&state.join("updates/status.json"),&value)
    };
    let result=(||->Result<()>{
        request.validate(app,state)?;
        report(json!({"phase":"checking","message":"正在复核成员提供的安装包。"}))?;
        let archive=folder.join("sealed.zip");
        verify_archive(&request.package.asset(),&archive)?;
        install_archive(app,state,pid,workbench,&archive,&request.package.version,&request.package.target,&report)
    })();
    match &result{
        Ok(())=>update(&folder,&mut row,"complete",None)?,
        Err(e)=>{report(json!({"phase":"error","message":e.to_string()}))?;
            update(&folder,&mut row,"error",Some(e.to_string()))?;}
    }
    for file in ["witness","upload.zip","sealed.zip"]{let _=fs::remove_file(folder.join(file));}
    result
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn stage_seals_only_verified_bytes_and_does_not_install_scratch()->Result<()>{
        let dir=tempfile::tempdir()?;
        let payload=b"official fixture";
        let package=Package{repository:REPOSITORY.into(),version:"9.8.7".into(),target:arch(),name:"fixture.zip".into(),
            size:payload.len() as u64,digest:format!("sha256:{:x}",Sha256::digest(payload))};
        let upload=dir.path().join("upload.zip");
        fs::write(&upload,b"bad")?;
        assert!(seal(dir.path(),&package).is_err());
        fs::write(&upload,vec![0;payload.len()])?;
        assert!(seal(dir.path(),&package).is_err());
        fs::write(&upload,payload)?;
        seal(dir.path(),&package)?;
        fs::write(&upload,b"changed after sealing")?;
        verify_archive(&package.asset(),&dir.path().join("sealed.zip"))?;
        fs::write(dir.path().join("sealed.zip"),b"bad")?;
        assert!(seal(dir.path(),&package).is_err());
        assert!(incoming(dir.path(),"../outside").is_err());
        Ok(())
    }
}
