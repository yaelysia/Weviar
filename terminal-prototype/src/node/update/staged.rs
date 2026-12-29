//! A package is acquired only from the fixed official release repository.
 //! The receiver allocates a private scratch slot; no request supplies a local
 //! install path. SFTP only writes scratch bytes. A separately verified sealed
 //! snapshot is the sole input of the existing installer.
use weviar_core::clock::seconds as now;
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
    weviar_core::identity::hex_id(id, 32)
}
use crate::node::{exclusive_lock, open_lock, sync_json as record};
pub(crate) struct Cached {
    pub package:Package,
    pub path:PathBuf,
    _pin:File,
}
pub(crate) fn acquire(app:&Path,state:&Path,version:&str,target:&str)->Result<Cached>{
    version_key(version)?;
    let config=json_file(&app.join("wevia-release.json"))?;
    ensure!(config["repository"]==REPOSITORY,"发行配置不属于 Weviar。");
    let (release,authenticated)=provider_release(Some(version))?.context("所选发行不存在或尚未公开。")?;
    release_version(&release,Some(version))?;
    let asset=release_asset(&release,&config,target,version)?;
    let package=Package{repository:REPOSITORY.into(),version:version.into(),target:target.into(),
        name:asset["name"].as_str().context("发行包名称无效。")?.into(),size:asset["size"].as_u64().context("发行包大小无效。")?,
        digest:asset["digest"].as_str().context("发行包摘要无效。")?.into()};
    package.validate(&config)?;
    let folder=state.join("updates/package-cache");
    private_directory(&folder)?;
    let path=folder.join(format!("{}-{}.zip",package.name.trim_end_matches(".zip"),&package.digest[7..]));
    // Only identical assets serialize downloads. Different platforms can
    // fetch concurrently, and an active distribution holds a shared pin.
    let build = exclusive_lock(path.with_extension("build.lock"))?;
    let pin=open_lock(path.with_extension("lock"))?;
    pin.lock_shared()?;
    if verify_archive(asset,&path).is_err(){
        pin.unlock()?;
        pin.lock()?;
        let temp=tempfile::Builder::new().prefix("download-").tempdir_in(&folder)?;
        let archive=temp.path().join("asset.zip");
        download(version,asset,&archive,authenticated)?;
        OpenOptions::new().write(true).open(&archive)?.sync_all()?;
        if path.exists(){fs::remove_file(&path)?;}
        fs::rename(&archive,&path)?;
        pin.unlock()?;
        pin.lock_shared()?;
    }
    // The build lock protects the handoff from the exclusive publication
    // lock to the shared reader pin. Pruning must acquire both locks.
    drop(build);
    prune_cache(&folder,&path);
    Ok(Cached{package,path,_pin:pin})
}
fn prune_cache(folder:&Path,current:&Path){
    let Ok(guard)=open_lock(folder.join("cache.lock"))else{return;};
    if guard.try_lock().is_err(){return;}
    let Ok(entries)=fs::read_dir(folder)else{return;};
    let mut items=entries.flatten().filter(|p|p.path().extension().and_then(|e|e.to_str())==Some("zip"))
        .map(|p|(p.metadata().and_then(|m|m.modified()).ok(),p.path())).collect::<Vec<_>>();
    items.sort_by_key(|(time,_)|*time);
    let mut count=items.len();
    for (_,path) in items{
        if count<=4{break;}
        if path==current{continue;}
        let Ok(build)=open_lock(path.with_extension("build.lock"))else{continue;};
        if build.try_lock().is_err(){continue;}
        if let Ok(pin)=open_lock(path.with_extension("lock")){
            if pin.try_lock().is_ok()&&fs::remove_file(&path).is_ok(){
                // Keep the small stable lock files: unlinking an open
                // lock can split its identity between two waiting writers.
                count-=1;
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
    fn identity(&self,state:&Path)->Result<()>{
        ensure!(valid_id(&self.id),"安装包暂存编号无效。");
        self.provider.check(state)?;
        ensure!(self.recipient==MemberRef::local(state)?&&self.provider!=self.recipient,"安装包所属节点身份不匹配。");
        Ok(())
    }
    fn validate(&self,app:&Path,state:&Path)->Result<()>{
        self.identity(state)?;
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
// Rclone may leave a randomly suffixed partial file when a tunnel dies.
// Only remove scratch files belonging to this fixed, closed stage.
fn clear_upload(folder: &Path) {
    for file in ["witness","upload.zip"] { let _=fs::remove_file(folder.join(file)); }
    if let Ok(entries)=fs::read_dir(folder) {
        for entry in entries.flatten() {
            let name=entry.file_name();
            if let Some(tag)=name.to_str().and_then(|s|s.strip_prefix("upload.zip.")).and_then(|s|s.strip_suffix(".partial")) {
                if tag.len()==8 && tag.bytes().all(|b|b.is_ascii_hexdigit()) {
                    let _=fs::remove_file(entry.path());
                }
            }
        }
    }
}

fn expire_prepared(root:&Path)->Result<usize>{
    let mut count=0;
    for entry in fs::read_dir(root)?{
        let entry=entry?;
        if !entry.file_name().to_str().is_some_and(valid_id)||!entry.file_type()?.is_dir(){continue;}
        let folder=entry.path();
        let Ok(guard)=open_lock(folder.join("stage.lock"))else{continue;};
        if guard.try_lock().is_err(){
            // A sealing stage still consumes its prepared-slot capacity.
            if read(&folder).is_ok_and(|r|r["phase"]=="prepared"){count+=1;}
            continue;
        }
        let Ok(mut row)=read(&folder)else{continue;};
        if matches!(row["phase"].as_str(),Some("error"|"expired"|"complete")){
            clear_upload(&folder);
            let _=fs::remove_file(folder.join("sealed.zip"));
            continue;
        }
        if row["phase"]=="prepared"{
            if now().saturating_sub(row["created"].as_u64().unwrap_or(0))>86400{
                update(&folder,&mut row,"expired",None)?;
                clear_upload(&folder);
                let _=fs::remove_file(folder.join("sealed.zip"));
            }else{count+=1;}
        }
    }
    Ok(count)
}

pub(crate) fn reap(state:&Path)->Result<()>{
    let root=state.join("updates/incoming");
    if !root.is_dir(){return Ok(());}
    let guard=open_lock(root.join("admission.lock"))?;
    if guard.try_lock().is_err(){return Ok(());}
    expire_prepared(&root)?;
    // recover_install obtains operation/stage locks nonblocking, and never
    // starts or replays an updater.
    for entry in fs::read_dir(&root)?{
        let entry=entry?;
        if !entry.file_name().to_str().is_some_and(valid_id)||!entry.file_type()?.is_dir(){continue;}
        let folder=entry.path();
        if let Ok(mut row)=read(&folder){recover_install(state,&folder,&mut row)?;}
    }
    Ok(())
}

#[cfg(windows)]
fn allow_staged_upload(folder: &Path) -> Result<()> {
    let powershell = PathBuf::from(std::env::var_os("WINDIR").context("找不到系统目录")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut cmd = Command::new(powershell);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", include_str!("stage-access.ps1")])
        .env("WEVIAR_UPDATE_STAGE", folder);
    output(&mut cmd, 12, 4096).map(|_| ()).context("无法核对当前节点账户对暂存安装包的读取权限。")
}

pub(crate) fn prepare(app:&Path,state:&Path,request:&Request)->Result<Value>{
    request.identity(state)?;
    let folder=incoming(state,&request.id)?;
    let root=folder.parent().unwrap();
    private_directory(root)?;
    let _admission = exclusive_lock(root.join("admission.lock"))?;
    let count=expire_prepared(root)?;
    private_directory(&folder)?;
    let _guard = exclusive_lock(folder.join("stage.lock"))?;
    let row=if folder.join("receipt.json").is_file(){
        let row=read(&folder)?;
        check_request(&row,request)?;
        row
    }else{
        request.validate(app,state)?;
        ensure!(count<4,"目标节点的安装包暂存任务已满。");
        #[cfg(windows)]
        allow_staged_upload(&folder)?;
        let witness=rclone::token()?;
        let row=json!({"request":request,"created":now(),"phase":"prepared","witness":witness});
        record(&folder.join("receipt.json"),&row)?;
        row
    };
    let mut result=json!({"phase":row["phase"],"request":request});
    if row["phase"]=="prepared"{
        request.validate(app,state)?;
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
        result["can_discard"]=json!(true);
    }
    Ok(result)
}

pub(crate) fn discard_upload(state:&Path,request:&Request)->Result<Value>{
    let folder=incoming(state,&request.id)?;
    let _guard=exclusive_lock(folder.join("stage.lock"))?;
    let mut row=read(&folder)?;
    check_request(&row,request)?;
    ensure!(row["phase"]=="prepared" && row["sealed"]!=true && row["admitted_at"].is_null(),
        "原安装任务已进入校验或已结束，请查询原回执。");
    row["not_admitted"]=json!(true);
    update(&folder,&mut row,"error",Some("安装包传输失败，未提交安装。".into()))?;
    clear_upload(&folder);
    Ok(json!({"request_id":request.id,"not_admitted":true}))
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
    let mut input=File::open(&upload).context("目标节点无法读取上传的安装包，请核对暂存文件的所属账户和读取权限。")?;
    ensure!(input.metadata()?.is_file()&&same_file::Handle::from_file(input.try_clone()?)?==same_file::Handle::from_path(&upload)?,"安装包暂存文件已变化。");
    let mut temp=tempfile::NamedTempFile::new_in(folder)?;
    // Hash the exact bytes written into the independent snapshot, instead
    // of reading the entire ZIP a second time before publication.
    ensure!((1..=MAX_DOWNLOAD).contains(&package.size),"安装包大小无效。");
    let mut input=(&mut input).take(package.size+1);
    let mut hash=Sha256::new();
    let mut bytes=vec![0u8;128*1024];
    let mut written=0u64;
    loop{
        let count=input.read(&mut bytes)?;
        if count==0{break;}
        written+=count as u64;
        ensure!(written<=package.size,"安装包传输不完整或大小不符。");
        temp.write_all(&bytes[..count])?;
        hash.update(&bytes[..count]);
    }
    ensure!(written==package.size,"安装包传输不完整或大小不符。");
    ensure!(package.digest==format!("sha256:{:x}",hash.finalize()),"安装包与 GitHub 发布的 SHA-256 不一致。");
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&sealed)?;
    Ok(())
}

// Hashing/copying an archive may take seconds or minutes. Only the stage
// lock is held here; do not stall node management, power or copy admission
// while validating scratch bytes. Admission below rechecks the version and
// lifecycle after this operation.
pub(crate) fn seal_request(app:&Path,state:&Path,request:&Request)->Result<()>{
    let folder=incoming(state,&request.id)?;
    let _guard = exclusive_lock(folder.join("stage.lock"))?;
    let mut row=read(&folder)?;
    check_request(&row,request)?;
    if matches!(row["phase"].as_str(),Some("installing"|"complete")){return Ok(());}
    ensure!(row["phase"]=="prepared"&&now().saturating_sub(row["created"].as_u64().unwrap_or(0))<=86400,"安装包暂存请求已结束或过期。");
    request.validate(app,state)?;
    if let Err(e)=seal(&folder,&request.package){
        update(&folder,&mut row,"error",Some(e.to_string()))?;
        for file in ["witness","upload.zip","sealed.zip"]{let _=fs::remove_file(folder.join(file));}
        return Err(e);
    }
    // The scratch copy is no longer needed. The installer will hash the
    // sealed snapshot again under the operation lock.
    clear_upload(&folder);
    row["sealed"]=json!(true);
    record(&folder.join("receipt.json"),&row)?;
    Ok(())
}

// A lifecycle refusal is conclusive only while the exact sealed request
// is still unadmitted. Never remove an archive an updater may have opened.
pub(crate) fn reject_unadmitted(state:&Path,request:&Request,reason:&str)->Result<()>{
    let folder=incoming(state,&request.id)?;
    let _guard = exclusive_lock(folder.join("stage.lock"))?;
    let mut row=read(&folder)?;
    check_request(&row,request)?;
    if row["phase"]!="prepared" || row["sealed"]!=true || !row["admitted_at"].is_null() {
        return Ok(());
    }
    row["not_admitted"]=json!(true);
    update(&folder,&mut row,"error",Some(format!("目标未受理安装，已释放暂存名额。{reason}请稍后新建分发任务。")))?;
    for name in ["witness","upload.zip","sealed.zip"] { let _=fs::remove_file(folder.join(name)); }
    Ok(())
}

// Called with the existing node lifecycle lock held. Do not hash large
// packages here. Only a sealed receipt may launch the detached updater.
pub(crate) fn admit(app:&Path,state:&Path,request:&Request,workbench:bool)->Result<Option<Child>>{
    let folder=incoming(state,&request.id)?;
    let guard=open_lock(folder.join("stage.lock"))?;
    // A concurrent seal/recovery must not make admission wait while holding
    // the node lifecycle lock.
    match guard.try_lock(){
        Ok(())=>(),
        Err(std::fs::TryLockError::WouldBlock)=>bail!("安装包暂存正在使用，请查询原请求状态。"),
        Err(std::fs::TryLockError::Error(e))=>return Err(e.into()),
    }
    let mut row=read(&folder)?;
    check_request(&row,request)?;
    if row["phase"]=="installing"||row["phase"]=="complete"{return Ok(None);}
    ensure!(row["phase"]=="prepared"&&now().saturating_sub(row["created"].as_u64().unwrap_or(0))<=86400,"安装包暂存请求已结束或过期。");
    request.validate(app,state)?;
    ensure!(row["sealed"]==true&&fs::symlink_metadata(folder.join("sealed.zip")).is_ok_and(|m|m.is_file()&&m.len()==request.package.size),
        "安装包尚未封存或已变化。");
    row["admitted_at"]=json!(now());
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
// Only a completion report belonging to this exact request or the exact
// committed installation slot proves success. A matching version alone
// could have come from a different update.
fn interrupted_committed(row:&Value,status:&Value,current:&Value)->bool{
    let request=&row["request"];
    if status["request_id"]!=request["id"]||status["latest"]!=request["package"]["version"]{return false;}
    if status["phase"]=="complete"{return true;}
    status["phase"]=="switching"&&status["slot"].is_string()&&status["slot"]==current["slot"]
        &&current["version"]==request["package"]["version"]
}
fn recover_install(state:&Path,folder:&Path,row:&mut Value)->Result<()>{
    if row["phase"]!="installing"||now().saturating_sub(row["admitted_at"].as_u64().or_else(||row["created"].as_u64()).unwrap_or(0))<30{return Ok(());}
    let operation=operation_lock(&state.join("updates"))?;
    match operation.try_lock(){
        Ok(())=>(),
        Err(std::fs::TryLockError::WouldBlock)=>return Ok(()),
        Err(std::fs::TryLockError::Error(e))=>return Err(e.into()),
    }
    let guard=open_lock(folder.join("stage.lock"))?;
    match guard.try_lock(){
        Ok(())=>(),
        Err(std::fs::TryLockError::WouldBlock)=>return Ok(()),
        Err(std::fs::TryLockError::Error(e))=>return Err(e.into()),
    }
    *row=read(folder)?;
    if row["phase"]!="installing"{return Ok(());}
    let status=json_file(&state.join("updates/status.json")).unwrap_or(Value::Null);
    let current=json_file(&state.join("updates/current.json")).unwrap_or(Value::Null);
    let (phase,message)=if interrupted_committed(row,&status,&current){
        ("complete","已核实原安装提交记录。")
    }else{
        ("error","原安装进程已中断，未确认安装成功。请检查目标节点运行版本。")
    };
    update(folder,row,phase,Some(message.into()))?;
    if status["request_id"]==row["request"]["id"]&&matches!(status["phase"].as_str(),Some("checking"|"switching")){
        let mut report=status;
        report["phase"]=json!(phase);report["message"]=json!(message);
        record(&state.join("updates/status.json"),&report)?;
    }
    for file in ["witness","upload.zip","sealed.zip"]{let _=fs::remove_file(folder.join(file));}
    Ok(())
}
pub(crate) fn status(state:&Path,request:&Request)->Result<Value>{
    let folder=incoming(state,&request.id)?;
    let mut row=read(&folder)?;
    check_request(&row,request)?;
    request.identity(state)?;
    recover_install(state,&folder,&mut row)?;
    Ok(json!({"phase":row["phase"],"message":row["message"],"request_id":request.id,"version":request.package.version,
        "sealed":row["phase"]=="prepared" && row["sealed"]==true,"not_admitted":row["not_admitted"]==true}))
}
pub(super) fn run_install(app:&Path,state:&Path,pid:u32,id:&str,workbench:bool)->Result<()>{
    let folder=incoming(state,id)?;
    let _guard = exclusive_lock(folder.join("stage.lock"))?;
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
    #[cfg(windows)]
    #[test]
    fn elevated_upload_inherits_node_read_only_on_legacy_slots() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("updates/incoming");
        fs::create_dir_all(&root)?;
        let shell = |script: &str| -> Result<()> {
            let mut cmd = Command::new("powershell.exe");
            let script = format!("$PSModuleAutoLoadingPreference='None'\n{script}");
            cmd.args(["-NoProfile","-NonInteractive","-Command",&script]).env("TEST_INCOMING",&root);
            let result = cmd.output().context("启动暂存目录权限测试脚本")?;
            ensure!(result.status.success(), "{}",String::from_utf8_lossy(&result.stderr));
            Ok(())
        };
        // Reproduce the inherited SYSTEM / Administrators / OWNER RIGHTS ACL.
        shell(r#"
$ErrorActionPreference='Stop'
$user=[Security.Principal.WindowsIdentity]::GetCurrent().User
$legacy=[Security.AccessControl.DirectorySecurity]::new()
$legacy.SetOwner($user)
$legacy.SetAccessRuleProtection($true,$false)
foreach ($id in 'S-1-3-4','S-1-5-18','S-1-5-32-544') {
    $sid=[Security.Principal.SecurityIdentifier]::new($id)
    $legacy.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
}
# Assign owners first. Setting an owner after inheriting OWNER RIGHTS can strip that ACE.
foreach ($name in ('a'*32),('b'*32)) {
    $slot=[IO.Directory]::CreateDirectory([IO.Path]::Combine($env:TEST_INCOMING,$name))
    $acl=$slot.GetAccessControl()
    $acl.SetOwner($user)
    $slot.SetAccessControl($acl)
}
[IO.Directory]::SetAccessControl($env:TEST_INCOMING,$legacy)
# The second slot has a custom protected ACL and must be left unchanged.
$acl=$slot.GetAccessControl()
$acl.SetAccessRuleProtection($true,$true)
$slot.SetAccessControl($acl)
"#)?;
        for letter in ["a","b"] {
            let slot = root.join(letter.repeat(32));
            allow_staged_upload(&slot)?;
            fs::write(slot.join("upload.zip"), b"fixture")
                .with_context(|| format!("写入测试暂存包 {letter}"))?;
        }
        shell(r#"
$ErrorActionPreference='Stop'
$user=[Security.Principal.WindowsIdentity]::GetCurrent().User
foreach ($name in ('a'*32),('b'*32)) {
    $acl=[IO.File]::GetAccessControl([IO.Path]::Combine($env:TEST_INCOMING,$name,'upload.zip'))
    $rules=@($acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier]) | Where-Object { $_.IdentityReference -eq $user })
    if ($name -eq 'a'*32) {
        if ($rules.Count -ne 1 -or !$rules[0].IsInherited -or $rules[0].FileSystemRights -ne 'Read, Synchronize') { throw 'Incorrect inherited read permission' }
    } elseif ($rules.Count) { throw 'Custom ACL was changed' }
}
"#)
    }
    #[test]
    fn refusal_after_sealing_releases_only_a_never_admitted_slot()->Result<()>{
        let tmp=tempfile::tempdir()?;
        let state=tmp.path();
        let member=|id:&str|MemberRef{device:id.into(),member:id.into(),incarnation:id.into(),account:"user".into()};
        let request=Request{id:"a".repeat(32),provider:member("from"),recipient:member("to"),
            package:Package{repository:REPOSITORY.into(),version:"1.2.3".into(),target:"linux".into(),
                name:"test.zip".into(),size:4,digest:"fixture".into()}};
        let folder=incoming(state,&request.id)?;
        fs::create_dir_all(&folder)?;
        let root=folder.parent().unwrap();
        let mut row=json!({"request":request,"created":now(),"phase":"prepared","sealed":true});
        record(&folder.join("receipt.json"),&row)?;
        fs::write(folder.join("sealed.zip"),b"test")?;
        assert_eq!(expire_prepared(root)?,1);
        assert!(discard_upload(state,&request).is_err());
        assert!(folder.join("sealed.zip").is_file());
        reject_unadmitted(state,&request,"正在复制。")?;
        assert_eq!(expire_prepared(root)?,0);
        assert_eq!(read(&folder)?["not_admitted"],true);
        assert!(!folder.join("sealed.zip").exists());
        assert!(admit(state,state,&request,false).is_err());
        row["phase"]=json!("installing");
        row["admitted_at"]=json!(now());
        record(&folder.join("receipt.json"),&row)?;
        fs::write(folder.join("sealed.zip"),b"test")?;
        reject_unadmitted(state,&request,"正在复制。")?;
        assert_eq!(read(&folder)?["phase"],"installing");
        assert!(discard_upload(state,&request).is_err());
        assert!(folder.join("sealed.zip").exists());
        Ok(())
    }

    #[test]
    fn cache_pruning_respects_active_download_and_read_pins()->Result<()>{
        let dir=tempfile::tempdir()?;
        let folder=dir.path();
        let paths=(0..6).map(|i|folder.join(format!("asset-{i}.zip"))).collect::<Vec<_>>();
        for path in &paths{fs::write(path,b"asset")?;}
        let _build = exclusive_lock(paths[0].with_extension("build.lock"))?;
        let reader=open_lock(paths[1].with_extension("lock"))?;
        reader.lock_shared()?;
        prune_cache(folder,&paths[5]);
        assert!(paths[0].exists()&&paths[1].exists()&&paths[5].exists());
        assert_eq!(paths.iter().filter(|p|p.exists()).count(),4);
        Ok(())
    }
    #[test]
    fn interrupted_install_recovers_only_its_own_committed_slot()->Result<()>{
        let dir=tempfile::tempdir()?;
        let state=dir.path();
        let folder=state.join("updates/incoming/fixture");
        fs::create_dir_all(&folder)?;
        let row=json!({"request":{"id":"one","package":{"version":"9.8.7"}},"phase":"installing","admitted_at":0});
        let status=json!({"request_id":"one","latest":"9.8.7","slot":"v9.8.7-original","phase":"switching"});
        let current=json!({"version":"9.8.7","slot":"v9.8.7-original"});
        assert!(interrupted_committed(&row,&status,&current));
        assert!(!interrupted_committed(&row,&status,&json!({"version":"9.8.7","slot":"different"})));
        let mut other=status.clone();other["request_id"]=json!("two");
        assert!(!interrupted_committed(&row,&other,&current));
        record(&state.join("updates/status.json"),&status)?;
        record(&state.join("updates/current.json"),&current)?;
        record(&folder.join("receipt.json"),&row)?;
        fs::write(folder.join("sealed.zip"),b"fixture")?;
        let operation=operation_lock(&state.join("updates"))?;
        operation.lock()?;
        let mut active=row.clone();
        recover_install(state,&folder,&mut active)?;
        assert_eq!(active["phase"],"installing");
        drop(operation);
        recover_install(state,&folder,&mut active)?;
        assert_eq!(active["phase"],"complete");
        assert!(!folder.join("sealed.zip").exists());
        record(&folder.join("receipt.json"),&row)?;
        record(&state.join("updates/status.json"),&other)?;
        let mut failed=row;
        recover_install(state,&folder,&mut failed)?;
        assert_eq!(failed["phase"],"error");
        Ok(())
    }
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
