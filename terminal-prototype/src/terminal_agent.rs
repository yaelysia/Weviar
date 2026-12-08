//! Account-local structured execution. Short commands use the existing
//! process-group helper; durable commands are workers of the existing
//! workbench-terminal service, not children of an MCP/SSH connection.
use crate::{agent::transport::ChildGroup, node, terminal_client as terminal};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_OUTPUT: u64 = 65536;
const MAX_REQUEST: u64 = 128 * 1024;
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
fn shell(v: &Value) -> Result<Command> {
    let script = string(v,"command")?;
    ensure!(!script.trim().is_empty() && script.len() <= 32768 && !script.contains('\0'), "命令为空或过长");
    let kind = v.get("shell").map(|s|s.as_str().context("Shell 类型无效")).transpose()?.unwrap_or("native");
    let kind = if kind=="native" { if cfg!(windows) {"powershell"}else{"sh"} } else {kind};
    let mut cmd = match kind {
        "sh" if !cfg!(windows) => {
            let mut cmd=Command::new("/bin/sh");
            cmd.args(["-c",script]);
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
            let code=format!("$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $global:LASTEXITCODE=0; & {{\n{script}\n}}; if (-not $?) {{ if ($LASTEXITCODE -ne 0) {{exit $LASTEXITCODE}}; exit 1 }}; exit $LASTEXITCODE");
            let bytes:Vec<_>=code.encode_utf16().flat_map(u16::to_le_bytes).collect();
            cmd.args(["-NoLogo","-NoProfile","-NonInteractive","-EncodedCommand",&STANDARD.encode(bytes)]);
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
    let mut child=ChildGroup::spawn(cmd.stdin(Stdio::null()).stdout(out.try_clone()?).stderr(err.try_clone()?))?;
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
pub(crate) fn page(file:&mut File, offset:u64, limit:u64, format:&str)->Result<Value> {
    let size=file.metadata()?.len();
    ensure!(offset<=size,"输出位置超出已有内容");
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes=Vec::new();
    file.take(limit.min(size-offset)).read_to_end(&mut bytes)?;
    let next=offset+bytes.len() as u64;
    let data=match format {
        "text"=>String::from_utf8_lossy(&bytes).into_owned(),
        "base64"=>STANDARD.encode(&bytes),
        _=>bail!("输出格式无效"),
    };
    Ok(json!({"data":data,"encoding":if format=="base64"{"base64"}else{"utf-8-lossy"},
        "offset":offset,"next_offset":next,"bytes":bytes.len(),"size":size,"more":next<size}))
}
pub(crate) fn capture_short(cmd:&mut Command, timeout:u64, limit:u64)->Result<Value> {
    let mut stdout=tempfile::tempfile()?;
    let mut stderr=tempfile::tempfile()?;
    let mut status=run(cmd,&stdout,&stderr,Some(Duration::from_secs(timeout)),||false)?;
    let out=page(&mut stdout,0,limit,"text")?;
    let err=page(&mut stderr,0,limit,"text")?;
    status["stdout"]=out["data"].clone();
    status["stderr"]=err["data"].clone();
    status["stdout_bytes"]=out["size"].clone();
    status["stderr_bytes"]=err["size"].clone();
    status["stdout_truncated"]=out["more"].clone();
    status["stderr_truncated"]=err["more"].clone();
    status["encoding"]="utf-8-lossy".into();
    Ok(status)
}
fn root()->Result<PathBuf> {
    let home=terminal::home()?;
    node::private_directory(&home)?;
    #[cfg(unix)]
    terminal::check_directory(&home)?;
    let root=home.join("command-jobs");
    node::private_directory(&root)?;
    #[cfg(unix)]
    terminal::check_directory(&root)?;
    Ok(dunce::canonicalize(root)?)
}
fn job_dir(id:&str)->Result<PathBuf> {
    ensure!(hex(id,32),"后台任务 ID 无效");
    Ok(root()?.join(id))
}
fn active(v:&Value)->bool {
    matches!(v["phase"].as_str(),Some("queued"|"running"))
}
fn status_at(dir:&Path)->Result<Value> {
    let mut v=node::json_file(&dir.join("status.json")).context("找不到后台命令任务")?;
    if active(&v) && !held(&dir.join("submission.lock"))? && !held(&dir.join("runner.lock"))? {
        // The detached service is also the authority during worker startup.
        // A lost service/worker is not evidence of a successful or failed command.
        let alive=terminal::client(&terminal::home()?,"process-status",string(&v,"worker_key")?)
            .ok().and_then(|(_,b)|serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|r|r["running"]==true);
        v=node::json_file(&dir.join("status.json"))?;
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
// Existing process-start protocol: exact account environment and no new
// supervisor. Both command workers and Codex use this payload builder.
pub(crate) fn managed_payload(dir:&Path,worker:&Path,args:&[&str])->Result<String> {
    let mut fields=vec![dir.to_str().context("任务目录无法表示")?.to_owned(),
        dir.join("worker.log").to_str().context("日志目录无法表示")?.to_owned(),
        worker.to_str().context("组件路径无法表示")?.to_owned()];
    let environment:Vec<_>=env::vars_os().filter_map(|(k,v)|Some((k.into_string().ok()?,v.into_string().ok()?))).collect();
    ensure!(environment.len()<=512,"执行环境变量过多");
    fields.push(environment.len().to_string());
    for (k,v) in environment {fields.push(k);fields.push(v);}
    fields.extend(args.iter().map(|s|s.to_string()));
    let payload=fields.join("\0");
    ensure!(payload.len()<=terminal::MAX_FRAME,"后台执行环境过大");
    Ok(payload)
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
    node::write_json(&record,&json!({"id":id,"phase":"queued","created":now(),"worker_key":worker_key}))?;
    let submitted=terminal::request(&terminal::home()?,"process-start",&worker_key,Some(payload.as_bytes()));
    drop(_submission);
    let mut result=status_at(&dir)?;
    if let Err(e)=submitted {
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
fn list(v:&Value)->Result<Value> {
    let mut rows=Vec::new();
    for entry in fs::read_dir(root()?)? {
        let entry=entry?;
        if !entry.file_type()?.is_dir() || !hex(&entry.file_name().to_string_lossy(),32) {continue;}
        if !entry.path().join("status.json").is_file(){continue;}
        rows.push(status_at(&entry.path())?);
    }
    rows.sort_by(|a,b|b["created"].as_f64().partial_cmp(&a["created"].as_f64()).unwrap_or(std::cmp::Ordering::Equal).then_with(||a["id"].as_str().cmp(&b["id"].as_str())));
    let total=rows.len();
    let offset=number(v,"cursor",0,0,9_007_199_254_740_991)?.min(total as u64) as usize;
    let limit=number(v,"limit",50,1,100)? as usize;
    Ok(json!({"jobs":rows.into_iter().skip(offset).take(limit).collect::<Vec<_>>(),"total":total,
        "next_cursor":(offset+limit<total).then_some(offset+limit)}))
}
fn output(v:&Value)->Result<Value> {
    let dir=job_dir(string(v,"id")?)?;
    let status=status_at(&dir)?;
    let stream=string(v,"stream")?;
    ensure!(matches!(stream,"stdout"|"stderr"),"请选择 stdout 或 stderr");
    let offset=number(v,"offset",0,0,9_007_199_254_740_991)?;
    let limit=number(v,"limit",MAX_OUTPUT,1,MAX_OUTPUT)?;
    let format=v.get("format").map(|v|v.as_str().context("输出格式无效")).transpose()?.unwrap_or("text");
    let path=dir.join(format!("{stream}.log"));
    let mut result=match File::open(path) {
        Ok(mut file)=>page(&mut file,offset,limit,format)?,
        Err(e) if e.kind()==io::ErrorKind::NotFound && offset==0=>json!({"data":"","encoding":if format=="base64"{"base64"}else{"utf-8-lossy"},"offset":0,"next_offset":0,"bytes":0,"size":0,"more":false}),
        Err(e)=>return Err(e.into()),
    };
    result["phase"]=status["phase"].clone();
    Ok(result)
}
fn terminal_op(v:&Value,op:&str)->Result<Value> {
    let directory=terminal::home()?;
    let id=if matches!(op,"list"|"agent-new") {""}else{string(v,"session_id")?};
    ensure!(id.is_empty() || hex(id,16),"终端会话 ID 无效");
    let payload=match op {
        "agent-new"=>{
            cwd(v)?;
            Some(serde_json::to_vec(&json!({"cwd":v["cwd"],"rows":number(v,"rows",30,1,300)?,"cols":number(v,"cols",100,1,500)?}))?)
        }
        "agent-write"=>{
            let data=string(v,"input")?.as_bytes();
            ensure!(!data.is_empty() && data.len()<=8192,"终端输入必须为 1—8192 字节");
            Some(data.to_vec())
        }
        "agent-resize"=>Some(serde_json::to_vec(&json!({"rows":number(v,"rows",0,1,300)?,"cols":number(v,"cols",0,1,500)?}))?),
        _=>None,
    };
    let (_,body)=terminal::request(&directory,op,id,payload.as_deref())
        .context("终端服务操作失败；若正在使用旧版持久服务，请保留已有会话并在空闲时更新终端服务")?;
    if op=="close" {return Ok(json!({"accepted":true}));}
    let data:Value=serde_json::from_slice(&body)?;
    Ok(match op {"list"=>json!({"sessions":data}),"agent-new"=>json!({"session":data}),_=>data})
}
pub fn execute(v:&Value,worker_path:Option<&Path>)->Result<Value> {
    let op=string(v,"op")?;
    if op.starts_with("codex-") {return crate::agent::owned::execute(v,worker_path);}
    match op {
        "run"=>capture_short(&mut shell(v)?,number(v,"timeout_seconds",15,1,30)?,number(v,"output_limit",32768,1,MAX_OUTPUT)?),
        "session-list"=>terminal_op(v,"list"),
        "session-create"=>terminal_op(v,"agent-new"),
        "session-read"=>terminal_op(v,"agent-read"),
        "session-write"=>terminal_op(v,"agent-write"),
        "session-resize"=>terminal_op(v,"agent-resize"),
        "session-close"=>terminal_op(v,"close"),
        "background-start"=>start(v,worker_path),
        "background-list"=>list(v),
        "background-get"=>status_at(&job_dir(string(v,"id")?)?),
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
    let request:Value=serde_json::from_slice(&STANDARD.decode(std::str::from_utf8(&data)?.trim())?)?;
    let exe=env::current_exe()?;
    let reply=match execute(&request,Some(&exe)) {
        Ok(value)=>json!({"value":value}),
        Err(e)=>json!({"error":e.to_string()}),
    };
    println!("{}",STANDARD.encode(serde_json::to_vec(&reply)?));
    Ok(())
}
