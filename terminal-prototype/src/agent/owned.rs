//! Execution-account-owned Codex tasks. Reuses the existing native Worker,
//! question/answer records and persistent terminal process service. The
//! controlling node holds only a reference; there is no streaming SSH owner.
use super::{store,tasks,worker,transport::ChildGroup};
use crate::{codex_provider as provider,node,terminal_agent,terminal_client as terminal};
use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};
use std::{fs,fs::{File,OpenOptions},io::{self,Read,Seek,SeekFrom},path::{Path,PathBuf},
    process::Stdio,time::{Duration,SystemTime}};

fn hex(s:&str,n:usize)->bool {
    s.len()==n && s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
fn id(s:&str)->bool {s.strip_prefix("codex_").is_some_and(|v|hex(v,24))}
fn text<'a>(v:&'a Value,k:&str)->Result<&'a str> {
    v[k].as_str().filter(|s|!s.trim().is_empty()&&!s.contains('\0')).with_context(||format!("参数 {k} 无效"))
}
fn integer(v:&Value,k:&str,default:u64,min:u64,max:u64)->Result<u64> {
    let n=v.get(k).map(|x|x.as_u64().context("整数参数无效")).transpose()?.unwrap_or(default);
    ensure!((min..=max).contains(&n),"参数 {k} 超出范围");
    Ok(n)
}
fn root()->Result<PathBuf> {
    let home=terminal::home()?;
    node::private_directory(&home)?;
    #[cfg(unix)] terminal::check_directory(&home)?;
    let root=home.join("codex-tasks");
    node::private_directory(&root)?;
    #[cfg(unix)] terminal::check_directory(&root)?;
    Ok(dunce::canonicalize(root)?)
}
fn folder(base:&Path,key:&str)->Result<PathBuf> {
    ensure!(id(key),"Codex 任务 ID 无效");
    let dir=base.join(key);
    ensure!(fs::symlink_metadata(&dir).is_ok_and(|m|m.is_dir()),"找不到 Codex 任务");
    #[cfg(unix)] terminal::check_directory(&dir)?;
    Ok(dir)
}
fn record(dir:&Path)->Result<Value> {
    let v=store::read(&dir.join("status.json"))?;
    ensure!(v["owner_managed"]==true && v["id"].as_str()==dir.file_name().and_then(|x|x.to_str()),
        "找不到执行账户持有的 Codex 任务");
    Ok(v)
}
fn now()->String {
    let t:chrono::DateTime<chrono::Utc>=SystemTime::now().into();
    t.to_rfc3339()
}
fn running(key:&str)->Result<bool> {
    let (_,bytes)=terminal::client(&terminal::home()?,"process-status",key)?;
    Ok(serde_json::from_slice::<Value>(&bytes)?["running"]==true)
}
fn record_phase(v:&Value)->&'static str {
    match v["status"].as_str() {
        Some("working")=>"running",
        Some("completed") if v["result"]["isError"]==true=>"error",
        Some("completed")=>"complete",
        Some("cancelled")=>"cancelled",
        Some("failed")=>"error",
        _=>"unknown",
    }
}
fn snapshot(base:&Path,key:&str)->Result<Value> {
    let dir=folder(base,key)?;
    let mut v=record(&dir)?;
    let mut phase=record_phase(&v);
    if v["status"]=="working" {
        // Acquire the original runner lock only to distinguish a quiet live
        // worker from a missing one. The submitter also holds it until the
        // persistent service acknowledges the start. Never invent completion.
        match store::lock(&dir.join("runner.lock"),false) {
            Ok(_lock)=>{
                v=record(&dir)?;
                if v["status"]!="working" {drop(_lock);return snapshot(base,key);}
                phase=match running(text(&v,"worker_key")?) {
                    Ok(true)=>"queued",
                    _=>"unknown",
                };
            }
            Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
                if v["stage"]=="已排队" {phase="queued";}
            }
            Err(e)=>return Err(e.into()),
        }
    }
    let mut pending=if v["status"]=="working" && phase!="unknown" {tasks::owner_pending(base,key)?}else{vec![]};
    let mut detail_budget=256*1024;
    for question in &mut pending {
        if question.get("approval").is_some() {
            // The worker retains the actual decision mapping. A file-change
            // approval can include an entire diff, also present in events.jsonl.
            question["approval"]=true.into();
            let size=serde_json::to_vec(&question["details"])?.len();
            if size>detail_budget {
                question["details"]=json!({"truncated":true,"bytes":size,"stream":"events",
                    "native_request_id":question["native_id"],
                    "message":"审批详情过大，请分页读取 events 核对原始请求与改动后再回答"});
            } else {
                detail_budget-=size;
            }
        }
    }
    if !pending.is_empty() {phase="waiting_input";}
    v["phase"]=phase.into();
    v["pending"]=json!(pending);
    v["cancel_requested"]=dir.join("cancel").is_file().into();
    v.as_object_mut().unwrap().remove("worker_key");
    if phase=="unknown" {v["message"]="当前无法确认执行状态；查询原任务，不要重新派单".into();}
    Ok(v)
}
fn normalize(base:&Path,v:&Value)->Result<Value> {
    let fields=["request_id","task","workspace","worktree","cwd","write","model","reasoning_effort","session",
        "review","images","output_schema","ephemeral","web_search","skip_git_repo_check","expect_head","project"];
    let args=v.as_object().context("派单参数必须是对象")?;
    ensure!(args.keys().all(|k|fields.contains(&k.as_str())),"未知 Codex 派单参数");
    for k in ["write","ephemeral","skip_git_repo_check"] {
        ensure!(v.get(k).is_none_or(Value::is_boolean),"参数 {k} 必须是布尔值");
    }
    for k in ["task","workspace","worktree","cwd","model","reasoning_effort","expect_head","project","web_search"] {
        if v.get(k).is_some(){text(v,k)?;}
    }
    if let Some(head)=v["expect_head"].as_str() {
        ensure!((7..=64).contains(&head.len()) && head.bytes().all(|b|b.is_ascii_hexdigit()),"expect_head 必须是十六进制提交前缀");
    }
    if let Some(mode)=v["web_search"].as_str(){ensure!(matches!(mode,"disabled"|"cached"|"live"),"无效的搜索模式");}
    ensure!(v.get("output_schema").is_none_or(Value::is_object),"output_schema 必须是对象");
    let images:Vec<&str>=if let Some(items)=v.get("images") {
        let items=items.as_array().context("images 必须是数组")?;
        ensure!(items.len()<=64,"图片数量过多");
        items.iter().map(|x|x.as_str().filter(|s|!s.trim().is_empty()&&!s.contains('\0')).context("图片路径无效")).collect::<Result<_>>()?
    }else{vec![]};
    let mut spec=v.clone();
    let mut previous=None;
    if let Some(session)=v.get("session") {
        ensure!(session.as_object().is_some_and(|x|x.len()==2),"无效的续接参数");
        let action=text(session,"action")?;
        ensure!(matches!(action,"resume"|"fork"),"仅支持 resume 或 fork");
        ensure!(action!="resume"||v["ephemeral"]!=true,"原生续接不能设置 ephemeral");
        if session.get("task_id").is_some() {
            let dir=folder(base,text(session,"task_id")?)?;
            let prior=record(&dir)?;
            ensure!(prior["status"]=="completed" && prior["codex_session_id"].is_string(),"原任务未完成或没有可恢复的原生会话");
            let original=store::read(&dir.join("request.json"))?;
            spec["source_thread"]=prior["codex_session_id"].clone();
            for k in ["workspace","cwd"] {
                if let Some(s)=v[k].as_str() {
                    let expected=Path::new(original[k].as_str().context("原任务路径缺失")?);
                    let workspace=Path::new(text(&original,"workspace")?);
                    ensure!(provider::canonical(&workspace.join(s))?==provider::canonical(expected)?,"续接必须使用原任务工作树和目录");
                }
                spec[k]=original[k].clone();
            }
            ensure!(v.get("worktree").is_none(),"续接不能另选工作树");
            if v.get("skip_git_repo_check").is_none() && original["skip_git_repo_check"]==true {
                spec["skip_git_repo_check"]=true.into();
            }
            previous=Some(original);
        } else {
            // Native session identity is useful when continuing a historical
            // caller-owned task or an existing Codex CLI thread. It is resolved
            // only by this account's actual App Server, not by the caller.
            let thread=text(session,"thread_id")?;
            let clean=thread.replace('-',"");
            ensure!(clean.len()==32&&clean.bytes().all(|b|b.is_ascii_hexdigit()),"原生 Codex 会话 ID 无效");
            spec["source_thread"]=json!(thread);
            previous=Some(Value::Null);
        }
    }
    if let Some(review)=v.get("review") {
        ensure!(review.as_object().is_some_and(|m|m.keys().all(|k|matches!(k.as_str(),"target"|"ref"))),"审查参数无效");
        let mode=text(review,"target")?;
        ensure!(matches!(mode,"uncommitted"|"base"|"commit"|"custom") && previous.is_none() && v["write"]!=true && images.is_empty() && v.get("output_schema").is_none(),"原生审查须单独只读执行");
        if matches!(mode,"base"|"commit") {text(review,"ref")?;} else {ensure!(review.get("ref").is_none(),"审查类型不接受 ref");}
        if mode=="custom" {text(v,"task")?;}else{ensure!(v.get("task").is_none(),"固定目标审查不接受 task");}
    }else{text(v,"task")?;}
    let workspace=Path::new(text(&spec,"workspace")?);
    ensure!(workspace.is_absolute()&&workspace.is_dir(),"workspace 必须是执行设备的实际绝对目录");
    let workspace=provider::canonical(workspace)?;
    let root=provider::resolve_worktree(&workspace,v["worktree"].as_str().unwrap_or(""))?;
    let cwd_hint=spec["cwd"].as_str().unwrap_or(".");
    #[cfg(target_os="linux")]
    let translated=if cwd_hint.starts_with(r"\\") ||
        (cwd_hint.as_bytes().get(1)==Some(&b':') && matches!(cwd_hint.as_bytes().get(2),Some(b'/'|b'\\'))) {
        Some(worker::wsl_path("-u",cwd_hint)?)
    }else{None};
    #[cfg(target_os="linux")]
    let cwd_hint=translated.as_deref().unwrap_or(cwd_hint);
    let cwd=provider::inside(&root,cwd_hint,false)?;
    if spec["skip_git_repo_check"]!=true {
        ensure!(worker::git(&cwd,&["rev-parse","--is-inside-work-tree"])?=="true","当前目录不在 Git 工作树中");
    }
    if let Some(head)=spec["expect_head"].as_str() {
        ensure!(worker::git(&root,&["rev-parse","--verify","HEAD"])?.starts_with(&head.to_ascii_lowercase()),"执行节点 Git HEAD 不匹配");
    }
    let images=images.iter().map(|p|provider::inside(&root,p,true).map_err(anyhow::Error::from)).collect::<Result<Vec<_>>>()?;
    spec["workspace"]=json!(root);
    spec["cwd"]=json!(cwd);
    spec["images"]=json!(images);
    spec["project"]=v.get("project").cloned().unwrap_or(Value::Null);
    spec["native_questions"]=true.into();
    spec.as_object_mut().unwrap().remove("worktree");
    spec.as_object_mut().unwrap().remove("request_id");
    Ok(spec)
}
fn submit(base:&Path,v:&Value,program:Option<&Path>)->Result<Value> {
    let key=text(v,"request_id")?;
    ensure!(hex(key,24),"request_id 必须为 24 位小写十六进制；重试同一提交时复用");
    let task=format!("codex_{key}");
    let dir=base.join(&task);
    // Avoid leaving a directory and two lock files for every invalid request.
    // Existing receipts must remain readable even if their workspace moved.
    let validated=if dir.try_exists()? {None}else{Some(normalize(base,v)?)};
    node::private_directory(&dir)?;
    let dir=folder(base,&task)?;
    let _submission=store::lock(&dir.join("submission.lock"),false).context("原派单正在提交；请按 request_id 查询原任务")?;
    let receipt=dir.join("submission.json");
    if receipt.is_file() {
        ensure!(store::read(&receipt)?==*v,"同一 request_id 已用于不同派单");
        if dir.join("status.json").is_file(){return snapshot(base,&task);}
    }
    let _lock=store::lock(&dir.join("runner.lock"),false)?;
    let spec=match validated {Some(spec)=>spec,None=>normalize(base,v)?};
    let program=dunce::canonicalize(program.context("执行账户缺少 Workbench Worker")?)?;
    provider::codex()?;
    terminal::client(&terminal::home()?,"ping","").context("执行账户的持久进程服务不可用")?;
    let mut bytes=[0u8;8];
    getrandom::getrandom(&mut bytes).map_err(|e|anyhow::anyhow!("{e}"))?;
    let worker_key:String=bytes.iter().map(|b|format!("{b:02x}")).collect();
    let payload=terminal_agent::managed_payload(&dir,&program,&["codex-task",dir.to_str().context("任务路径编码无效")?,"managed"])?;
    store::save(&receipt,v)?;
    store::save(&dir.join("request.json"),&spec)?;
    store::save(&dir.join("status.json"),&json!({"id":task,"name":"Codex","status":"working","stage":"已排队",
        "created_at":now(),"updated_at":now(),"manager":"wevia","owner_managed":true,"worker_key":worker_key,
        "workspace":spec["workspace"],"worktree":spec["workspace"],"cwd":spec["cwd"]}))?;
    let sent=terminal::request(&terminal::home()?,"process-start",&worker_key,Some(payload.as_bytes()));
    drop(_lock);
    let mut result=snapshot(base,&task)?;
    if let Err(e)=sent {result["submission_warning"]=format!("未确认启动：{e}；查询原任务，勿重新派单").into();}
    Ok(result)
}
fn list(base:&Path,v:&Value)->Result<Value> {
    let cursor=integer(v,"cursor",0,0,9_007_199_254_740_991)?;
    let limit=integer(v,"limit",50,1,100)? as usize;
    let mut rows=Vec::new();
    for e in fs::read_dir(base)? {
        let e=e?;
        if !e.file_type()?.is_dir(){continue;}
        let key=e.file_name();
        if let Some(key)=key.to_str().filter(|s|id(s)) {
            if let Ok(mut row)=folder(base,key).and_then(|dir| record(&dir)) {
                row["phase"]=record_phase(&row).into();
                row.as_object_mut().unwrap().remove("result");
                row.as_object_mut().unwrap().remove("worker_key");
                row["cancel_requested"]=e.path().join("cancel").is_file().into();
                rows.push(row);
            }
        }
    }
    let active=|v:&Value| matches!(v["phase"].as_str(),Some("queued"|"running"|"waiting_input"|"unknown"));
    rows.sort_by(|a,b|active(b).cmp(&active(a)).then_with(||b["created_at"].as_str().cmp(&a["created_at"].as_str())).then_with(||a["id"].as_str().cmp(&b["id"].as_str())));
    let total=rows.len();
    let cursor=cursor.min(total as u64) as usize;
    let mut page:Vec<_>=rows.into_iter().skip(cursor).take(limit).collect();
    for row in &mut page {
        if row["status"]=="working" {
            // Resolve live workers and questions only for the requested page.
            *row=snapshot(base,text(row,"id")?)?;
            row.as_object_mut().unwrap().remove("result");
            row.as_object_mut().unwrap().remove("pending");
        }
    }
    Ok(json!({"jobs":page,"total":total,"next_cursor":(cursor+limit<total).then_some(cursor+limit)}))
}
fn output(base:&Path,v:&Value)->Result<Value> {
    let key=text(v,"id")?;
    let dir=folder(base,key)?;
    let status=snapshot(base,key)?;
    let stream=v["stream"].as_str().unwrap_or("result");
    let path=dir.join(match stream {"result"=>"result.txt","events"=>"events.jsonl","stderr"=>"stderr.log",_=>bail!("Codex 输出类型无效")});
    let offset=integer(v,"offset",0,0,9_007_199_254_740_991)?;
    let limit=integer(v,"limit",16000,1,65536)?;
    let format=v["format"].as_str().unwrap_or("text");
    ensure!(matches!(format,"text"|"base64"),"输出格式无效");
    let mut result=match File::open(path) {
        Ok(mut f)=>terminal_agent::page(&mut f,offset,limit,format)?,
        Err(e) if e.kind()==io::ErrorKind::NotFound=>{
            ensure!(offset==0,"输出位置超出已有内容");
            json!({"data":"","encoding":if format=="base64"{"base64"}else{"utf-8-lossy"},"offset":0,"next_offset":0,"bytes":0,"size":0,"more":false})
        },
        Err(e)=>return Err(e.into()),
    };
    result["status"]=status["status"].clone();result["phase"]=status["phase"].clone();Ok(result)
}
fn models(v:&Value)->Result<Value> {
    let dir=v["workspace"].as_str().map(Path::new);
    if let Some(dir)=dir {ensure!(dir.is_absolute()&&dir.is_dir(),"模型目录工作区无效");}
    for (args,source) in [(&["debug","models"][..],"cli_catalog"),(&["debug","models","--bundled"][..],"bundled_catalog")] {
        let mut cmd=provider::codex()?;
        if let Some(dir)=dir {cmd.current_dir(dir);}
        let mut file=tempfile::tempfile()?;
        let mut child=ChildGroup::spawn(cmd.args(args).stdin(Stdio::null()).stdout(file.try_clone()?).stderr(Stdio::null()))?;
        if child.wait_for(Duration::from_secs(12))?.is_some_and(|s|s.success()) {
            ensure!(file.metadata()?.len()<=8*1024*1024,"模型目录过大");
            file.seek(SeekFrom::Start(0))?;
            let mut data=Vec::new();file.read_to_end(&mut data)?;
            let projected=super::catalog::project(&data)?;
            return Ok(json!({"source":source,"models":serde_json::from_str::<Value>(&projected)?}));
        }
    }
    bail!("无法取得执行账户的 Codex 模型目录")
}
pub fn execute(v:&Value,program:Option<&Path>)->Result<Value> {
    let op=text(v,"op")?;
    if op=="codex-models" {return models(v);}
    let base=root()?;
    match op {
        "codex-submit"=>{
            let mut args=v.clone();
            args.as_object_mut().context("派单参数无效")?.remove("op");
            submit(&base,&args,program)
        }
        "codex-list"=>list(&base,v),
        "codex-get"=>snapshot(&base,text(v,"id")?),
        "codex-output"=>output(&base,v),
        "codex-respond"=>{
            ensure!(v.get("answers").is_some(),"必须显式回答或传 null 跳过");
            tasks::owner_answer(&base,text(v,"id")?,&v["request_id"],&v["answers"])?;
            Ok(json!({"accepted":true}))
        }
        "codex-cancel"=>{
            let dir=folder(&base,text(v,"id")?)?;
            let status=record(&dir)?;
            if status["status"]=="working" {
                OpenOptions::new().create(true).append(true).open(dir.join("cancel"))?;
            }
            Ok(json!({"accepted":true,"id":status["id"],"cancel_requested":dir.join("cancel").is_file()}))
        }
        _=>bail!("未知 Codex 所有者操作"),
    }
}
