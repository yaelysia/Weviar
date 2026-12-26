//! Account-local structured execution. Short commands use the existing
//! process-group helper; durable commands are workers of the existing
//! workbench-terminal service, not children of an MCP/SSH connection.
mod capture;
pub(crate) use capture::capture_short;

use crate::{agent::transport::ChildGroup, node, terminal_client as terminal};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// 2: receipts for short commands, WSL and bash scripts, `background-wait`
/// and, next to `terminal-rpc`, the `storage-helper` operation.
pub const PROTOCOL: u32 = 2;
/// Advertised by nodes whose installed helper answers with this protocol.
pub(crate) const COMMAND_V2: &str = "terminal.command.v2";
const MAX_OUTPUT: u64 = 65536;
// The public MCP endpoint accepts up to 4 MiB of JSON. SSH adds Base64
// framing and Windows PowerShell may append a transport CRLF.
pub(crate) const MAX_RPC_JSON: usize = 4 * 1024 * 1024;
const MAX_REQUEST: u64 = (MAX_RPC_JSON.div_ceil(3) * 4 + 2) as u64;
fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}
fn hex(id: &str, len: usize) -> bool {
    id.len() == len && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().context(format!("无效参数 {key}"))
}
fn number(v: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let value = match v.get(key) {
        None => default,
        Some(value) => value.as_u64().context(format!("无效参数 {key}"))?,
    };
    ensure!((min..=max).contains(&value), "参数 {key} 超出范围");
    Ok(value)
}
fn cwd(v: &Value) -> Result<Option<PathBuf>> {
    let Some(value) = v.get("cwd") else { return Ok(None) };
    let path = PathBuf::from(value.as_str().context("工作目录无效")?);
    ensure!(path.is_absolute() && path.is_dir(), "工作目录必须是执行账户可访问的绝对目录");
    Ok(Some(path))
}
fn input_file(text: &str) -> Result<File> {
    let mut input=tempfile::tempfile()?;
    input.write_all(text.as_bytes())?;
    input.rewind()?;
    Ok(input)
}
fn shell(v: &Value) -> Result<Command> {
    let script = string(v,"command")?;
    ensure!(!script.trim().is_empty() && script.len() <= 32768 && !script.contains('\0'), "命令为空或过长");
    let kind = v.get("shell").map(|s|s.as_str().context("Shell 类型无效")).transpose()?.unwrap_or("native");
    if let Some(name) = v.get("wsl_distribution") {
        let dir = v.get("cwd").map(|s|s.as_str().context("工作目录无效")).transpose()?;
        let (mut cmd, launcher) = crate::terminal_shell::wsl_script(name.as_str().context("WSL 发行版名称无效")?, kind, dir, script)?;
        cmd.stdin(input_file(&launcher)?).current_dir(std::env::home_dir().context("找不到执行账户主目录")?);
        return Ok(cmd);
    }
    let kind = if kind=="native" { if cfg!(windows) {"powershell"}else{"sh"} } else {kind};
    let mut cmd = match kind {
        "sh" | "bash" if !cfg!(windows) => {
            // A service environment may have a minimal PATH.
            let system=Path::new("/bin/bash");
            let mut cmd=Command::new(if kind=="sh" {Path::new("/bin/sh")} else if system.is_file() {system} else {Path::new("bash")});
            cmd.args(["-c",script]).stdin(Stdio::null());
            cmd
        }
        "powershell" => {
            let program=if cfg!(windows) {
                env::var_os("SystemRoot").or_else(||env::var_os("WINDIR"))
                    .map(|p|PathBuf::from(p).join("System32/WindowsPowerShell/v1.0/powershell.exe"))
                    .unwrap_or_else(||PathBuf::from("powershell.exe"))
            }else{PathBuf::from("pwsh")};
            let mut cmd=Command::new(program);
            // Noninteractive PowerShell progress records (including module
            // autoload progress) are serialized onto stderr as CLIXML. Keep
            // command stdout/stderr separate from the host progress UI.
            // Commands may explicitly opt back into progress reporting.
            // The script is user code, not part of the SSH transport wrapper.
            // Windows limits the entire command line to 32,767 UTF-16 units.
            // Read the user's UTF-8 script from a bounded anonymous input file
            // so Base64 expansion cannot reject a valid long command.
            let code=r#"$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $global:LASTEXITCODE=0; & ([ScriptBlock]::Create(([IO.StreamReader]::new([Console]::OpenStandardInput(),[Text.Encoding]::UTF8)).ReadToEnd())); if (-not $?) { if ($LASTEXITCODE -ne 0) {exit $LASTEXITCODE}; exit 1 }; exit $LASTEXITCODE"#;
            // Security software treats an encoded command as suspicious, and
            // PowerShell reports its errors as CLIXML instead of text.
            cmd.args(["-NoLogo","-NoProfile","-NonInteractive","-Command",code]).stdin(input_file(script)?);
            cmd
        }
        _ => bail!("目标系统不支持所选 Shell"),
    };
    let dir=cwd(v)?.or_else(std::env::home_dir).context("找不到执行账户主目录")?;
    cmd.current_dir(dir);
    Ok(cmd)
}
fn lock(path: &Path) -> Result<File> {
    let f=OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    f.try_lock().context("该请求正在处理，请查询原任务")?;
    Ok(f)
}
fn held(path:&Path)->Result<bool> {
    let f=OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    match f.try_lock() {
        Ok(())=>Ok(false),
        Err(std::fs::TryLockError::WouldBlock)=>Ok(true),
        Err(std::fs::TryLockError::Error(e))=>Err(e.into()),
    }
}
fn run(cmd:&mut Command, out:&File, err:&File, timeout:Option<Duration>, cancel:impl Fn()->bool) -> Result<Value> {
    if cancel() {return Ok(json!({"phase":"cancelled","exit_code":null}));}
    let mut child=ChildGroup::spawn(cmd.stdout(out.try_clone()?).stderr(err.try_clone()?))?;
    let start=Instant::now();
    loop {
        if let Some(code)=child.wait_for(Duration::from_millis(80))? {
            return Ok(json!({"phase":if code.success(){"complete"}else{"error"},"exit_code":code.code(),"success":code.success()}));
        }
        if cancel() {
            drop(child);
            return Ok(json!({"phase":"cancelled","exit_code":null,"success":false}));
        }
        if timeout.is_some_and(|limit|start.elapsed()>=limit) {
            drop(child);
            return Ok(json!({"phase":"timed_out","exit_code":null,"success":false}));
        }
    }
}
pub(crate) fn page(file:&mut File, offset:u64, limit:u64, format:&str, live:bool)->Result<Value> {
    let size=file.metadata()?.len();
    ensure!(offset<=size,"输出位置超出已有内容");
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes=Vec::new();
    file.take(limit.min(size-offset)).read_to_end(&mut bytes)?;
    // Keep complete UTF-8 sequences together when a text page ends inside
    // one. Binary output can always be paged at exact byte offsets in Base64.
    let at_end=offset+bytes.len() as u64==size;
    let mut waiting=false;
    if format=="text" && (!at_end || live) {
        let mut rest=bytes.as_slice();
        while let Err(error)=std::str::from_utf8(rest) {
            if let Some(invalid)=error.error_len() {
                rest=&rest[error.valid_up_to()+invalid..];
            } else {
                let end=bytes.len()-rest.len()+error.valid_up_to();
                waiting=at_end;
                ensure!(end>0 || waiting,"文本分页大小不足以容纳一个字符，请增大 limit 或选择 base64");
                bytes.truncate(end);
                break;
            }
        }
    }
    let next=offset+bytes.len() as u64;
    let data=match format {
        "text"=>String::from_utf8_lossy(&bytes).into_owned(),
        "base64"=>STANDARD.encode(&bytes),
        _=>bail!("输出格式无效"),
    };
    Ok(json!({"data":data,"encoding":if format=="base64"{"base64"}else{"utf-8-lossy"},
        "offset":offset,"next_offset":next,"bytes":bytes.len(),"size":size,"more":!waiting && next<size}))
}
/// Short commands keep their result this long. A reply lost on the way is
/// fetched again under the same ID instead of running the command twice.
const RUN_KEEP: Duration = Duration::from_secs(24 * 60 * 60);
const TAIL: u64 = 2048;
fn root()->Result<PathBuf> { store("command-jobs") }
fn store(name:&str)->Result<PathBuf> {
    let home=terminal::home()?;
    node::private_directory(&home)?;
    #[cfg(unix)]
    terminal::check_directory(&home)?;
    let root=home.join(name);
    node::private_directory(&root)?;
    #[cfg(unix)]
    terminal::check_directory(&root)?;
    Ok(dunce::canonicalize(root)?)
}
pub(crate) fn job_dir(id:&str)->Result<PathBuf> {
    ensure!(hex(id,32),"后台任务 ID 无效");
    Ok(root()?.join(id))
}
/// Background jobs and short commands share one ID space for queries.
fn find_job(id:&str)->Result<PathBuf> {
    let dir=job_dir(id)?;
    if !dir.is_dir() {
        let short=store("command-runs")?.join(id);
        if short.is_dir() {return Ok(short);}
    }
    Ok(dir)
}
fn active(v:&Value)->bool {
    matches!(v["phase"].as_str(),Some("queued"|"running"))
}
fn record(dir:&Path)->Result<Value> {
    let row=node::json_file(&dir.join("status.json")).context("找不到后台命令任务")?;
    let id=dir.file_name().and_then(|name|name.to_str()).context("后台任务目录无效")?;
    ensure!(row["id"]==id && row["phase"].is_string(),"后台任务记录无效");
    Ok(row)
}
fn status_at(dir:&Path)->Result<Value> {
    let mut v=record(dir)?;
    if active(&v) && !held(&dir.join("submission.lock"))? && !held(&dir.join("runner.lock"))? {
        // The detached service is also the authority during worker startup.
        // A lost service/worker is not evidence of a successful or failed command.
        // A short command has no worker beyond the process holding its lock.
        let home=terminal::home()?;
        let alive=v["worker_key"].as_str().and_then(|key|terminal::client(&home,"process-status",key).ok())
            .and_then(|(_,b)|serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|r|r["running"]==true);
        v=record(dir)?;
        if active(&v) && !alive && !held(&dir.join("runner.lock"))? && !held(&dir.join("submission.lock"))? {
            v["last_known_phase"]=v["phase"].clone();
            v["phase"]="unknown".into();
            v["message"]="执行进程状态无法确认；请核对原任务，不要重复提交".into();
        }
    }
    v.as_object_mut().context("后台任务记录无效")?.remove("worker_key");
    v["cancel_requested"]=dir.join("cancel").exists().into();
    Ok(v)
}
fn process_environment(environment: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<(String, String)> {
    environment.into_iter().filter_map(|(key, value)| {
        let key = key.into_string().ok()?;
        // Windows includes per-drive working directory entries like =C: in
        // the environment block. They are not ordinary process variables.
        if key.is_empty() || key.contains('=') {
            return None;
        }
        Some((key, value.into_string().ok()?))
    }).collect()
}

// Both command workers and Codex use the existing process-start protocol.
pub(crate) fn managed_payload(dir:&Path,worker:&Path,args:&[&str])->Result<String> {
    let mut fields=vec![dir.to_str().context("任务目录无法表示")?.to_owned(),
        dir.join("worker.log").to_str().context("日志目录无法表示")?.to_owned(),
        worker.to_str().context("组件路径无法表示")?.to_owned()];
    let environment=process_environment(env::vars_os());
    ensure!(environment.len()<=512,"执行环境变量过多");
    fields.push(environment.len().to_string());
    for (k,v) in environment {fields.push(k);fields.push(v);}
    fields.extend(args.iter().map(|s|s.to_string()));
    let payload=fields.join("\0");
    ensure!(payload.len()<=terminal::MAX_FRAME,"后台执行环境过大");
    Ok(payload)
}
/// `receipt` makes the command repeatable: the same ID waits for the first run
/// and returns its result, it never starts a second process. Callers send it as
/// `run-once`, which a helper that ignores receipts refuses.
fn run_short(v:&Value)->Result<Value> {
    let timeout=number(v,"timeout_seconds",15,1,30)?;
    let limit=number(v,"output_limit",32768,1,MAX_OUTPUT)?;
    let Some(id)=v.get("receipt") else {return capture_short(&mut shell(v)?,timeout,limit,||false);};
    let id=id.as_str().filter(|id|hex(id,32)).context("命令回执 ID 无效")?;
    let root=store("command-runs")?;
    let dir=root.join(id);
    node::private_directory(&dir)?;
    #[cfg(unix)]
    terminal::check_directory(&dir)?;
    let patience=Instant::now()+Duration::from_secs(timeout+5);
    let runner=loop {
        match lock(&dir.join("runner.lock")) {
            Ok(guard)=>break guard,
            Err(_) if Instant::now()<patience=>std::thread::sleep(Duration::from_millis(50)),
            Err(_)=>return status_at(&dir),
        }
    };
    let (request,path)=(dir.join("request.json"),dir.join("status.json"));
    let mut spec=v.clone();
    for key in ["op","receipt"] {spec.as_object_mut().context("命令参数无效")?.remove(key);}
    if request.is_file() {
        ensure!(node::json_file(&request)?==spec,"同一命令回执 ID 已用于不同命令");
        // The record precedes the process. Without it nothing was started.
        if path.is_file() {
            drop(runner);
            return status_at(&dir);
        }
    }
    prune_runs(&root,&dir);
    let mut cmd=shell(v)?;
    node::write_json(&request,&spec)?;
    let mut row=json!({"id":id,"phase":"running","created":now(),"short":true});
    node::write_json(&path,&row)?;
    let result=capture_short(&mut cmd,timeout,limit,||false);
    match &result {
        Ok(v)=>{
            for (k,value) in v.as_object().unwrap() {row[k]=value.clone();}
            for stream in ["stdout","stderr"] {
                let _=fs::write(dir.join(format!("{stream}.log")),v[stream].as_str().unwrap_or(""));
            }
        }
        Err(e)=>{row["phase"]="error".into();row["message"]=e.to_string().into();}
    }
    row["finished"]=now().into();
    // The caller still gets a finished command's result when only its copy fails.
    if let Err(e)=node::write_json(&path,&row) {eprintln!("Command receipt: {e}");}
    result
}
fn prune_runs(root:&Path,current:&Path) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let old=entry.metadata().and_then(|m|m.modified()).ok()
            .and_then(|at|at.elapsed().ok()).is_some_and(|age|age>RUN_KEEP);
        if old && entry.path()!=current && hex(&entry.file_name().to_string_lossy(),32) {
            let _=fs::remove_dir_all(entry.path());
        }
    }
}
/// Hold one request until the job ends, so that nobody has to poll for it.
fn wait(v:&Value)->Result<Value> {
    let dir=find_job(string(v,"id")?)?;
    let end=Instant::now()+Duration::from_secs(number(v,"seconds",30,0,600)?);
    if !dir.join("status.json").is_file() {return Ok(json!({"missing":true}));}
    let status=loop {
        // Checking the worker costs a service request; the record is a file.
        let status=status_at(&dir)?;
        if !active(&status) || Instant::now()>=end {break status;}
        let check=end.min(Instant::now()+Duration::from_secs(5));
        while Instant::now()<check && active(&record(&dir)?) {std::thread::sleep(Duration::from_millis(200));}
    };
    let mut result=json!({"record":status});
    if !active(&result["record"]) {
        for stream in ["stdout","stderr"] {result[stream]=tail(&dir.join(format!("{stream}.log")))?;}
    }
    Ok(result)
}
fn tail(path:&Path)->Result<Value> {
    let mut file=match File::open(path) {
        Ok(file)=>file,
        Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(json!({"tail":"","bytes":0})),
        Err(e)=>return Err(e.into()),
    };
    let size=file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL)))?;
    let mut bytes=Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    // Do not begin inside a multibyte character.
    let start=if size>TAIL {bytes.iter().take(3).take_while(|b|(**b&0xc0)==0x80).count()} else {0};
    Ok(json!({"tail":String::from_utf8_lossy(&bytes[start..]),"bytes":size}))
}
fn start(v:&Value,worker:Option<&Path>)->Result<Value> {
    let id=string(v,"request_id")?;
    let dir=job_dir(id)?;
    node::private_directory(&dir)?;
    #[cfg(unix)]
    terminal::check_directory(&dir)?;
    let _submission=lock(&dir.join("submission.lock"))?;
    let request=dir.join("request.json");
    let record=dir.join("status.json");
    let mut spec=v.clone();
    spec.as_object_mut().context("命令参数无效")?.remove("op");
    if request.is_file() {
        ensure!(node::json_file(&request)?==spec,"同一 request_id 已用于不同命令");
        if record.is_file() {
            drop(_submission);
            return status_at(&dir);
        }
    }
    // Validate new submissions only; querying an existing receipt must still
    // work when its original directory or executable has since disappeared.
    let _=shell(v)?;
    number(v,"timeout_seconds",0,0,604800)?;
    let worker=dunce::canonicalize(worker.context("当前执行账户缺少 Workbench 工作进程组件")?)?;
    terminal::client(&terminal::home()?,"ping","").context("当前执行账户的持久进程服务不可用")?;
    // The durable receipt precedes submission; retry with the same ID never
    // launches a second process even when the transport result is unknown.
    let mut bytes=[0u8;8];
    getrandom::getrandom(&mut bytes).map_err(|e|anyhow::anyhow!("{e}"))?;
    let worker_key:String=bytes.iter().map(|b|format!("{b:02x}")).collect();
    let payload=managed_payload(&dir,&worker,&["command-worker",dir.to_str().context("任务目录无法表示")?])?;
    node::write_json(&request,&spec)?;
    let mut initial=json!({"id":id,"phase":"queued","created":now(),"worker_key":worker_key});
    node::write_json(&record,&initial)?;
    let submitted=terminal::request(&terminal::home()?,"process-start",&worker_key,Some(payload.as_bytes()));
    let rejection=submitted.as_ref().err().and_then(terminal::start_rejection);
    if let Some(reason)=rejection {
        initial["phase"]="error".into();
        initial["finished"]=now().into();
        initial["success"]=false.into();
        initial["exit_code"]=Value::Null;
        initial["message"]=format!("后台命令未启动：{reason}").into();
        node::write_json(&record,&initial)?;
    }
    drop(_submission);
    let mut result=status_at(&dir)?;
    if let Some(e)=submitted.as_ref().err().filter(|_| rejection.is_none()) {
        result["submission_warning"]=format!("未取得后台启动确认：{e}；使用相同任务 ID 查询，不要重新派单").into();
    }
    Ok(result)
}
pub fn worker(dir:&Path)->Result<()> {
    let id=dir.file_name().and_then(|s|s.to_str()).context("任务目录无效")?;
    ensure!(hex(id,32) && dunce::canonicalize(dir)?==job_dir(id)?,"任务目录无效");
    let _runner=lock(&dir.join("runner.lock"))?;
    let path=dir.join("status.json");
    let mut record=node::json_file(&path)?;
    if record["phase"]!="queued" {return Ok(());}
    record["phase"]="running".into();
    record["started"]=now().into();
    node::write_json(&path,&record)?;
    let result=(||->Result<Value>{
        let spec=node::json_file(&dir.join("request.json"))?;
        let timeout=number(&spec,"timeout_seconds",0,0,604800)?;
        let mut cmd=shell(&spec)?;
        let out=File::create(dir.join("stdout.log"))?;
        let err=File::create(dir.join("stderr.log"))?;
        run(&mut cmd,&out,&err,(timeout!=0).then(||Duration::from_secs(timeout)),||dir.join("cancel").exists())
    })();
    match result {
        Ok(v)=>{for (k,value) in v.as_object().unwrap(){record[k]=value.clone();}},
        Err(e)=>{record["phase"]="error".into();record["message"]=e.to_string().into();record["exit_code"]=Value::Null;}
    }
    record["finished"]=now().into();
    node::write_json(&path,&record)
}
// SSH terminal-rpc uses a fresh process for every read. Share immutable
// creation keys between readers. The filesystem alone supplies job IDs and
// paths; neither live state nor command output is served from the index.
#[derive(Default)]
struct CommandIndex {
    root:PathBuf,
    stamp:Option<node::MetadataStamp>,
    times:std::collections::HashMap<String,u64>,
    ordered:Vec<PathBuf>,
    pending:Vec<(PathBuf,Option<node::MetadataStamp>)>,
}

fn receipt_stamp(path:&Path)->Option<node::MetadataStamp> {
    node::metadata_stamp(&fs::metadata(path).ok()?)
}

impl CommandIndex {
    fn refresh(&mut self,root:&Path)->Result<()> {
        let stamp=receipt_stamp(root);
        if self.root==root && stamp.is_some() && self.stamp==stamp &&
            self.pending.iter().all(|(p,old)|receipt_stamp(p)==*old) {
            return Ok(());
        }
        let cache=root.with_file_name("command-created-v1.json");
        if self.root!=root {
            self.times=fs::read(&cache).ok().and_then(|b|serde_json::from_slice(&b).ok()).unwrap_or_default();
        }
        let mut rows=Vec::with_capacity(self.times.len());
        let mut current=std::collections::HashMap::with_capacity(self.times.len());
        let mut pending=vec![];
        for entry in fs::read_dir(root)? {
            let entry=entry?;
            let Some(id)=entry.file_name().to_str().filter(|id|hex(id,32)).map(str::to_owned) else {continue};
            if !entry.file_type()?.is_dir() {continue;}
            let dir=entry.path();
            let created=match self.times.get(&id).copied().map(f64::from_bits).filter(|t|t.is_finite()) {
                Some(time)=>time,
                None=>{
                    let path=dir.join("status.json");
                    let before=receipt_stamp(&path);
                    let time=record(&dir).ok().and_then(|r|r["created"].as_f64());
                    let Some(time)=time else {
                        // A refused start can leave an empty job directory.
                        // Recheck just that receipt, not the entire history.
                        pending.push((path,before));
                        if before.is_none() {continue;}
                        rows.push((dir,0.));
                        continue;
                    };
                    time
                }
            };
            current.insert(id,created.to_bits());
            rows.push((dir,created));
        }
        rows.sort_unstable_by(|(a,ta),(b,tb)|tb.total_cmp(ta).then_with(||a.cmp(b)));
        if self.times!=current {
            let _=node::write_json(&cache,&json!(current));
        }
        self.ordered=rows.into_iter().map(|(dir,_)|dir).collect();
        self.times=current;
        self.root=root.to_owned();
        self.stamp=stamp;
        self.pending=pending;
        Ok(())
    }
}

fn list(v:&Value)->Result<Value> {
    let offset=number(v,"cursor",0,0,9_007_199_254_740_991)?;
    let limit=number(v,"limit",50,1,100)? as usize;
    use std::sync::{LazyLock,Mutex};
    static CREATED: LazyLock<Mutex<CommandIndex>> = LazyLock::new(Mutex::default);
    let mut index=CREATED.lock().map_err(|_|anyhow::anyhow!("任务索引不可用"))?;
    index.refresh(&root()?)?;
    let total=index.ordered.len();
    let offset=offset.min(total as u64) as usize;
    let selected=index.ordered[offset..total.min(offset+limit)].to_vec();
    drop(index);
    let page=selected.into_iter().map(|dir|{
        status_at(&dir).unwrap_or_else(|e|json!({"id":dir.file_name().and_then(|id|id.to_str()),
            "phase":"unknown","message":e.to_string()}))
    }).collect::<Vec<_>>();
    Ok(json!({"jobs":page,"total":total,
        "next_cursor":(offset+limit<total).then_some(offset+limit)}))
}
fn output(v:&Value)->Result<Value> {
    let dir=find_job(string(v,"id")?)?;
    let status=status_at(&dir)?;
    let stream=string(v,"stream")?;
    ensure!(matches!(stream,"stdout"|"stderr"),"请选择 stdout 或 stderr");
    let offset=number(v,"offset",0,0,9_007_199_254_740_991)?;
    let limit=number(v,"limit",MAX_OUTPUT,1,MAX_OUTPUT)?;
    let format=v.get("format").map(|v|v.as_str().context("输出格式无效")).transpose()?.unwrap_or("text");
    ensure!(matches!(format,"text"|"base64"),"输出格式无效");
    let path=dir.join(format!("{stream}.log"));
    let mut result=match File::open(path) {
        Ok(mut file)=>page(&mut file,offset,limit,format,active(&status) || status["phase"]=="unknown")?,
        Err(e) if e.kind()==io::ErrorKind::NotFound && offset==0=>json!({"data":"","encoding":if format=="base64"{"base64"}else{"utf-8-lossy"},"offset":0,"next_offset":0,"bytes":0,"size":0,"more":false}),
        Err(e)=>return Err(e.into()),
    };
    result["phase"]=status["phase"].clone();
    Ok(result)
}
fn terminal_op(v:&Value,op:&str)->Result<Value> {
    let directory=terminal::home()?;
    let create = matches!(op,"agent-new"|"agent-new-wsl");
    let id=if op=="list" || create {""}else{string(v,"session_id")?};
    ensure!(op=="list" || create || hex(id,16),"终端会话 ID 无效");
    let payload=match op {
        "agent-new"|"agent-new-wsl"=>{
            if op!="agent-new-wsl" || !v["cwd"].as_str().is_some_and(|p|p.starts_with('/')) {
                cwd(v)?;
            }
            let mut options=json!({"cwd":v["cwd"],"rows":number(v,"rows",30,1,300)?,"cols":number(v,"cols",100,1,500)?});
            if op=="agent-new-wsl" {
                let name=string(v,"wsl_distribution")?;
                crate::terminal_shell::check_distribution(name)?;
                options["wsl_distribution"]=json!(name);
            }
            Some(serde_json::to_vec(&options)?)
        }
        "agent-write"=>{
            let data=string(v,"input")?.as_bytes();
            ensure!(!data.is_empty() && data.len()<=8192,"终端输入必须为 1—8192 字节");
            Some(data.to_vec())
        }
        "agent-resize"=>Some(serde_json::to_vec(&json!({"rows":number(v,"rows",0,1,300)?,"cols":number(v,"cols",0,1,500)?}))?),
        _=>None,
    };
    let response=terminal::request(&directory,op,id,payload.as_deref());
    let (_,body)=if op=="agent-new-wsl" {
        response.map_err(|error| {
            if error.to_string()=="Unknown terminal command" {
                anyhow::anyhow!("当前持久终端服务需要更新才能新建 WSL 会话。")
            } else {
                anyhow::anyhow!("新建 WSL 会话失败（{error}）。")
            }
        })?
    } else {
        response.context("终端服务操作失败；若正在使用旧版持久服务，请保留已有会话并在空闲时更新终端服务")?
    };
    if op=="close" {return Ok(json!({"accepted":true}));}
    let data:Value=serde_json::from_slice(&body)?;
    Ok(match op {"list"=>json!({"sessions":data}),"agent-new"|"agent-new-wsl"=>json!({"session":data}),_=>data})
}
pub fn execute(v:&Value,worker_path:Option<&Path>)->Result<Value> {
    let op=string(v,"op")?;
    if op.starts_with("codex-") {return crate::agent::owned::execute(v,worker_path);}
    match op {
        "run"|"run-once"=>run_short(v),
        "session-shells"=>{
            let names=crate::terminal_shell::distributions();
            let persistent_wsl=!names.is_empty() && terminal::home().and_then(|dir|terminal::client(&dir,"wsl-features", ""))
                .is_ok_and(|(_,body)|body==b"1");
            Ok(json!({"native":true,"wsl_distributions":names,"persistent_wsl":persistent_wsl}))
        }
        "session-list"=>terminal_op(v,"list"),
        "session-create"=>terminal_op(v,if v.get("wsl_distribution").is_some(){"agent-new-wsl"}else{"agent-new"}),
        "session-read"=>terminal_op(v,"agent-read"),
        "session-write"=>terminal_op(v,"agent-write"),
        "session-resize"=>terminal_op(v,"agent-resize"),
        "session-close"=>terminal_op(v,"close"),
        "background-start"=>start(v,worker_path),
        "background-list"=>list(v),
        "background-get"=>status_at(&find_job(string(v,"id")?)?),
        "background-wait"=>wait(v),
        "background-output"=>output(v),
        "background-cancel"=>{
            let dir=job_dir(string(v,"id")?)?;
            let status=status_at(&dir)?;
            if active(&status) || status["phase"]=="unknown" {
                OpenOptions::new().create(true).append(true).open(dir.join("cancel"))?;
            }
            Ok(json!({"accepted":true,"id":status["id"],"phase":status["phase"],"cancel_requested":dir.join("cancel").exists()}))
        }
        _=>bail!("未知结构化终端操作"),
    }
}
/// ASCII framing across the existing SSH exec channel avoids platform console
/// codepage conversion and never embeds user command text in the SSH wrapper.
pub fn cli()->Result<()> {
    let mut data=Vec::new();
    io::stdin().take(MAX_REQUEST+1).read_to_end(&mut data)?;
    ensure!(data.len() as u64<=MAX_REQUEST,"终端请求过大");
    let decoded=STANDARD.decode(std::str::from_utf8(&data)?.trim())?;
    ensure!(decoded.len()<=MAX_RPC_JSON,"终端请求过大");
    let mut request:Value=serde_json::from_slice(&decoded)?;
    // An empty line tells the caller that its request arrived in full. Older
    // callers do not ask for it, and the reply is trimmed either way.
    if request.as_object_mut().and_then(|fields|fields.remove("ack")).is_some_and(|ack|ack==true) {
        println!();
        io::stdout().flush()?;
    }
    let exe=env::current_exe()?;
    let reply=match execute(&request,Some(&exe)) {
        Ok(value)=>json!({"value":value}),
        Err(e)=>json!({"error":e.to_string()}),
    };
    println!("{}",STANDARD.encode(serde_json::to_vec(&reply)?));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_environment_omits_drive_entries_and_keeps_real_values() {
        let env = [("=C:", r"C:\work"), ("NORMAL", "a=b"), ("EMPTY", "")];
        let values = process_environment(env.map(|(key, value)| (key.into(), value.into())));
        assert_eq!(values, [("NORMAL".to_owned(), "a=b".to_owned()), ("EMPTY".to_owned(), String::new())]);
    }

    #[test]
    fn text_pages_preserve_multibyte_boundaries_and_binary_offsets() {
        let mut log=tempfile::tempfile().unwrap();
        log.write_all("a中文".as_bytes()).unwrap();
        let first=page(&mut log,0,3,"text",false).unwrap();
        assert_eq!(first["data"],"a");
        assert_eq!(first["next_offset"],1);
        let second=page(&mut log,1,4,"text",false).unwrap();
        assert_eq!(second["data"],"中");
        assert_eq!(second["next_offset"],4);
        assert_eq!(page(&mut log,4,3,"text",false).unwrap()["data"],"文");
        assert!(page(&mut log,1,1,"text",false).is_err());
        assert_eq!(page(&mut log,1,1,"base64",false).unwrap()["next_offset"],2);
    }

    #[test]
    fn fresh_readers_reuse_creation_times_and_late_receipts_join_in_order()->Result<()> {
        let tmp=tempfile::tempdir()?;
        let root=tmp.path().join("command-jobs");
        let old=root.join("a".repeat(32));
        let late=root.join("b".repeat(32));
        fs::create_dir_all(&old)?;
        fs::create_dir(&late)?;
        let save=|dir:&Path,t:u64|node::write_json(&dir.join("status.json"),
            &json!({"id":dir.file_name().unwrap().to_str(),"phase":"complete","created":t}));
        save(&old,1)?;
        let mut first=CommandIndex::default();
        first.refresh(&root)?;
        assert_eq!(first.ordered,vec![old.clone()]);
        // Simulate an unreadable old body, then a new process and a
        // receipt published after the parent directory was already scanned.
        fs::write(old.join("status.json"),"{")?;
        let mut second=CommandIndex::default();
        second.refresh(&root)?;
        assert_eq!(second.times,first.times);
        assert!(status_at(&old).is_err());
        save(&late,2)?;
        second.refresh(&root)?;
        assert_eq!(second.ordered,vec![late,old]);
        Ok(())
    }

    #[test]
    fn live_output_waits_for_complete_character_without_advancing() {
        for ch in ["中","😀"] {
            let bytes=ch.as_bytes();
            let mut log=tempfile::tempfile().unwrap();
            log.write_all(&bytes[..2]).unwrap();
            let wait=page(&mut log,0,32,"text",true).unwrap();
            assert_eq!(wait["data"],"");
            assert_eq!(wait["next_offset"],0);
            assert_eq!(wait["more"],false);
            assert_eq!(page(&mut log,0,32,"base64",true).unwrap()["next_offset"],2);
            assert_eq!(page(&mut log,0,32,"text",false).unwrap()["data"],"�");
            log.write_all(&bytes[2..]).unwrap();
            assert_eq!(page(&mut log,0,32,"text",true).unwrap()["data"],ch);
        }
    }

    #[test]
    fn short_command_counts_full_streams_and_accepts_long_script() {
        let body=if cfg!(windows) {
            "[Console]::Out.Write(('a' * 100000)); [Console]::Error.Write(('b' * 100000)); exit 7"
        }else{
            "i=0; while [ $i -lt 1000 ]; do printf '%0100d' 0; printf '%0100d' 0 >&2; i=$((i+1)); done; exit 7"
        };
        // A long but valid script used to exceed the Windows command line
        // limit when the whole script was passed as UTF-16 Base64.
        let script=format!("{}{}", " ".repeat(24000), body);
        let value=execute(&json!({"op":"run","command":script,"timeout_seconds":30,"output_limit":4}),None).unwrap();
        assert_eq!(value["exit_code"],7);
        for stream in ["stdout","stderr"] {
            assert_eq!(value[stream].as_str().unwrap().len(),4);
            assert_eq!(value[format!("{stream}_bytes").as_str()],100000);
            assert_eq!(value[format!("{stream}_truncated").as_str()],true);
        }
    }

    /// PowerShell serializes its errors as CLIXML when it was started with an
    /// encoded command. Agents then pay for markup instead of the message.
    #[cfg(windows)]
    #[test]
    fn powershell_reports_errors_as_text() {
        let value=execute(&json!({"op":"run","command":"Write-Error 'plain 文本' -ErrorAction Continue; exit 3","timeout_seconds":30}),None).unwrap();
        assert_eq!(value["exit_code"],3);
        let stderr=value["stderr"].as_str().unwrap();
        assert!(stderr.contains("plain 文本") && !stderr.contains("CLIXML"),"{stderr}");
    }
}
