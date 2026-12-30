//! Execution-account-owned Codex tasks. Reuses the existing native Worker,
//! question/answer records and persistent terminal process service. The
//! controlling node holds only a reference; there is no streaming SSH owner.
use weviar_core::identity::hex_id;
use super::{store,tasks,worker,transport::ChildGroup};
use crate::{codex_provider as provider,node,terminal_agent,terminal_client as terminal};
use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};
use std::{fs,fs::{File,OpenOptions},io::{self,Read,Seek,SeekFrom},path::{Path,PathBuf},
    collections::{BTreeSet, HashMap, HashSet}, process::Stdio, sync::{Arc, Mutex, OnceLock}, time::{Duration,SystemTime}};

fn id(s:&str)->bool {s.strip_prefix("codex_").is_some_and(|v|hex_id(v,24))}
fn text<'a>(v:&'a Value,k:&str)->Result<&'a str> {
    v[k].as_str().filter(|s|!s.trim().is_empty()&&!s.contains('\0')).with_context(||format!("参数 {k} 无效"))
}
fn integer(v:&Value,k:&str,default:u64,min:u64,max:u64)->Result<u64> {
    let n=v.get(k).map(|x|x.as_u64().context("整数参数无效")).transpose()?.unwrap_or(default);
    ensure!((min..=max).contains(&n),"参数 {k} 超出范围");
    Ok(n)
}
fn root()->Result<PathBuf> {
    terminal_agent::store("codex-tasks")
}
fn folder(base:&Path,key:&str)->Result<PathBuf> {
    ensure!(id(key),"Codex 任务 ID 无效");
    let dir=base.join(key);
    ensure!(fs::symlink_metadata(&dir).is_ok_and(|m|m.is_dir()),"找不到 Codex 任务");
    #[cfg(unix)] terminal::check_directory(&dir)?;
    Ok(dir)
}
fn record(dir:&Path)->Result<Value> {
    record_value(dir, read_status(dir)?)
}
#[cfg(test)]
thread_local! { static STATUS_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
fn read_status(dir:&Path)->io::Result<Value> {
    #[cfg(test)] STATUS_READS.with(|count| count.set(count.get()+1));
    store::read(&dir.join("status.json"))
}
fn record_value(dir:&Path, v:Value)->Result<Value> {
    recover_record(dir, v, running)
}
fn owned_record(dir:&Path, v:&Value)->Result<()> {
    ensure!(v["owner_managed"]==true && v["id"].as_str()==dir.file_name().and_then(|x|x.to_str()),
        "找不到执行账户持有的 Codex 任务");
    Ok(())
}
fn recover_record(dir:&Path, v:Value, query:impl Fn(&str)->Result<bool>)->Result<Value> {
    owned_record(dir, &v)?;
    if v["status"] == "working" {
        // A stopped owner cannot consume a cancellation or finish its status.
        // Both the runner lease and an explicit negative service reply are
        // required; an unavailable/malformed reply remains unconfirmed.
        if let Ok(_lock) = store::lock(&dir.join("runner.lock"), false) {
            let mut current = read_status(dir)?;
            owned_record(dir, &current)?;
            if current["status"] == "working" && current["worker_key"].as_str()
                .filter(|key| !key.is_empty()).is_some_and(|key| matches!(query(key), Ok(false))) {
                current["status"] = "failed".into();
                current["stage"] = "结束".into();
                current["error"] = "Codex 工作进程已退出；请检查已有输出和原生会话".into();
                worker::store_status(dir, &mut current)?;
            }
            return Ok(current);
        }
        // The worker publishes its terminal status before releasing the lease.
        // A busy lease forbids recovery, but must not hide an already published
        // status behind the caller's older snapshot. This path is read-only.
        if let Ok(current) = read_status(dir) {
            owned_record(dir, &current)?;
            return Ok(current);
        }
    }
    Ok(v)
}
fn running(key:&str)->Result<bool> {
    let (_,bytes)=terminal::client(&terminal::home()?,"process-status",key)?;
    running_reply(&bytes)
}
fn running_reply(bytes:&[u8])->Result<bool> {
    serde_json::from_slice::<Value>(bytes)?["running"].as_bool().context("进程状态响应无效")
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
fn runner_locked(dir:&Path)->io::Result<bool> {
    // Readers can probe together. Only the submitter or actual worker takes
    // the exclusive lock. Drop this probe before querying the process service.
    let file=File::open(dir.join("runner.lock"))?;
    match file.try_lock_shared() {
        Ok(())=>Ok(false),
        Err(std::fs::TryLockError::WouldBlock)=>Ok(true),
        Err(std::fs::TryLockError::Error(e))=>Err(e),
    }
}
pub(crate) fn panel_task(key:&str)->Result<Value> {
    let base=root()?;
    let mut row=snapshot(&base,key)?;
    if let Some(thread)=row["codex_session_id"].as_str() {
        let dir = folder(&base,key)?;
        let view=super::panel::progress(&dir,thread).unwrap_or(Value::Null);
        if row["status"]=="working" && row["cancel_requested"]!=true && runner_locked(&dir)? {
            if let Ok(live) = super::live::state(&dir,thread) {
                row["live_input"] = live;
            }
        }
        row["progress"]=view;
    }
    Ok(row)
}
fn snapshot(base:&Path,key:&str)->Result<Value> {
    let dir=folder(base,key)?;
    let mut v=record(&dir)?;
    let mut phase=record_phase(&v);
    if v["status"]=="working" && !runner_locked(&dir)? {
        let alive=running(text(&v,"worker_key")?).unwrap_or(false);
        v=record(&dir)?;
        phase=record_phase(&v);
        if phase=="running" && !runner_locked(&dir)? {
            phase=if alive {"queued"}else{"unknown"};
        }
    }
    if v["status"] == "working" {
        if let Ok(offset) = store::read(&dir.join("progress-offset.json")) {
            if offset.is_u64() { v["progress_offset"] = offset; }
        }
    }
    if phase=="running" && v["stage"]=="已排队" {phase="queued";}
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
    if pending.iter().any(super::live::blocking) {phase="waiting_input";}
    v["phase"]=phase.into();
    v["pending"]=Value::Array(pending);
    v["cancel_requested"]=dir.join("cancel").is_file().into();
    v.as_object_mut().unwrap().remove("worker_key");
    if phase=="unknown" {v["message"]="当前无法确认执行状态；查询原任务，不要重新派单".into();}
    Ok(v)
}
const SUBMISSION_FIELDS: &[&str] = &["request_id","task","workspace","worktree","cwd","write","approvals_reviewer","model","reasoning_effort","session",
    "review","images","inline_images","output_schema","ephemeral","web_search","skip_git_repo_check","expect_head","project","prompt_suggestions"];

fn submission_fields(v:&Value)->Result<()> {
    let args=v.as_object().context("派单参数必须是对象")?;
    ensure!(args.keys().all(|k|SUBMISSION_FIELDS.contains(&k.as_str())),"未知 Codex 派单参数");
    if let Some(reviewer) = args.get("approvals_reviewer") {
        ensure!(v["write"] == true && matches!(reviewer.as_str(), Some("auto_review" | "user")),
            "审批方式只适用于工作区写入，支持 auto_review 或 user");
    }
    Ok(())
}

fn validate_images(v:&Value)->Result<()> {
    if let Some(images)=v.get("inline_images") {
        let items=images.as_array().context("无效图片")?;
        ensure!(items.len()<=8 && v.get("review").is_none(),"图片数量超过限制或与审查模式冲突");
        let mut total=0;
        for item in items {
            let url=item.as_str().context("无效图片")?;
            total+=url.split_once(";base64,").context("无效图片")?.1.len();
            ensure!(total<=3_000_000,"图片过大");
            crate::capabilities::validate_image_url(url)?;
        }
    }
    Ok(())
}

pub(crate) fn panel_input(v:&Value)->Result<Value> {
    let base = root()?;
    let dir = folder(&base, text(v,"id")?)?;
    let row = read_status(&dir)?;
    owned_record(&dir, &row)?;
    let request = text(v,"request_id")?;
    ensure!(hex_id(request,24),"无效的输入编号");
    let thread = text(v,"thread_id")?;
    ensure!(row["codex_session_id"]==thread, "会话已变化，请核对原任务");
    if v.get("mode").is_none() { return super::live::receipt(&dir, request, None); }
    if v.get("question_id").is_some() {
        ensure!(text(v,"mode")?=="answer" && text(v,"question_id")?.len()<=128, "无效的提问");
    } else {
        ensure!(matches!(text(v,"mode")?, "steer" | "queue"),"未知发送方式");
        ensure!(text(v,"message")?.len()<=128*1024,"补充消息过长");
        validate_images(v)?;
    }
    let digest = weviar_core::identity::hash(&serde_json::to_vec(v)?);
    let prior = super::live::receipt(&dir,request,Some(&digest))?;
    if prior["state"] != "unknown" { return Ok(prior); }
    ensure!(row["status"]=="working" && runner_locked(&dir)?,"任务已结束，请在原会话继续");
    if row["project_binding"].is_object() {
        let fresh = refreshed_project(&row["project_binding"])?;
        let original = store::read(&dir.join("request.json"))?;
        ensure!(worker::project_roots(&fresh)? == original["project_roots"],
            "项目目录已变化，请在当前任务结束后继续");
    }
    super::live::submit(&dir, v, &digest)
}

fn normalize(base:&Path,v:&Value)->Result<Value> {
    submission_fields(v)?;
    validate_images(v)?;
    for k in ["write","ephemeral","skip_git_repo_check","prompt_suggestions"] {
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
            ensure!((prior["status"]=="completed" || (prior["project_binding"].is_object() && matches!(prior["status"].as_str(),Some("cancelled"|"failed")))) && prior["codex_session_id"].is_string(),"原任务未完成或没有可恢复的原生会话");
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
            if let Some(binding) = thread_project(base, thread)? {
                if spec["workspace"].is_null() { spec["workspace"] = binding["path"].clone(); }
                if spec.get("skip_git_repo_check").is_none() { spec["skip_git_repo_check"] = true.into(); }
            }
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
    // Account-owned conversations stay visible in Codex. Legacy one-shot
    // workers retain their separate archival policy.
    spec["keep_thread"]=true.into();
    spec.as_object_mut().unwrap().remove("worktree");
    spec.as_object_mut().unwrap().remove("request_id");
    Ok(spec)
}
pub(super) fn thread_project(base:&Path, thread:&str)->Result<Option<Value>> {
    let path = base.join("threads").join(worker::uuid(thread)?).join("project.json");
    match store::read(&path) {
        Ok(binding) => Ok(Some(binding)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn refreshed_project(binding:&Value)->Result<Value> {
    let url = text(binding, "mcp_url")?;
    let base = url.strip_suffix("/mcp").context("原执行节点 MCP 地址无效")?;
    let reply = crate::capabilities::owner_component_post(base, "/mcp", "Accept", "application/json",
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"call_capability","arguments":{
            "id":"project.workspace.get","arguments":{"project_id":binding["id"],"execution_device":binding["execution_device"],
            "directory_id":binding["main_directory"]}}}}), Duration::from_secs(10)).map_err(anyhow::Error::msg)?;
    let result = &reply["result"];
    let context = &result["structuredContent"];
    ensure!(result["isError"] != true && context["directories"].is_array(), "{}",
        context["error"].as_str().unwrap_or("无法取得原项目的当前目录"));
    ensure!(context["project"]["id"] == binding["id"] && context["execution_device"] == binding["execution_device"]
        && context["execution_device"] == context["mcp_access_device"]
        && context["working_directory"] == binding["path"], "原执行节点或项目主目录已变化");
    for key in ["member", "incarnation"] {
        if let Some(expected) = binding.get(key) {
            ensure!(context["directories"].as_array().is_some_and(|ds| ds.iter().any(|d|
                d["id"] == binding["main_directory"] && &d[key] == expected)),
                "项目主目录所属的成员身份已变化");
        }
    }
    if let Some(expected) = binding["native_cwd"].as_str() {
        // Dispatch already resolved this directory. A symlink retargeted while
        // queued must not silently add a new root alongside the accepted cwd.
        ensure!(provider::canonical(Path::new(text(context,"working_directory")?))? == Path::new(expected),
            "原主目录的实际路径已变化，请从项目新建会话");
    }
    Ok(context.clone())
}

fn submit(base:&Path,v:&Value,program:Option<&Path>, project:Option<(&Value,u16)>)->Result<Value> {
    let mut binding = project.map(|(context, port)| json!({
        "id":context["project"]["id"], "main_directory":context["main_directory_id"],
        "execution_device":context["execution_device"], "path":context["working_directory"],
        "mcp_url":format!("http://127.0.0.1:{port}/mcp")
    }));
    if let (Some(b), Some((context,_))) = (binding.as_mut(), project) {
        let main = context["directories"].as_array().and_then(|ds| ds.iter().find(|d| d["id"] == context["main_directory_id"]));
        if let Some(main) = main {
            for key in ["member", "incarnation"] {
                if let Some(identity) = main[key].as_str() { b[key] = json!(identity); }
            }
        }
    }
    let receipt_value = match &binding {
        Some(binding) => json!({"arguments":v,"project_binding":binding}),
        None => v.clone(),
    };
    let key=text(v,"request_id")?;
    ensure!(hex_id(key,24),"request_id 必须为 24 位小写十六进制；重试同一提交时复用");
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
        ensure!(store::read(&receipt)?==receipt_value,"同一 request_id 已用于不同派单");
        if dir.join("status.json").is_file(){return snapshot(base,&task);}
    }
    let _lock=store::lock(&dir.join("runner.lock"),false)?;
    let mut spec=match validated {Some(spec)=>spec,None=>normalize(base,v)?};
    let previous = if let Some(task) = v["session"]["task_id"].as_str() {
        record(&folder(base, task)?)?.get("project_binding").filter(|v| v.is_object()).cloned()
    } else if let Some(thread) = spec["source_thread"].as_str() {
        thread_project(base, thread)?
    } else { None };
    if let Some(previous) = &previous {
        if let Some(cwd) = previous["native_cwd"].as_str() {
            ensure!(provider::canonical(Path::new(cwd))? == Path::new(text(&spec,"cwd")?),
                "原主目录的实际路径已变化，请从项目新建会话");
        }
    }
    if let Some((context,_)) = project {
        ensure!(spec["source_thread"].is_null() || previous.as_ref().is_some_and(|p|
            binding.as_ref().is_some_and(|current|
                ["id","execution_device","main_directory","path"].iter().all(|k| p[*k] == current[*k])
                && ["member","incarnation"].iter().all(|k| p.get(*k).is_none_or(|id| id == &current[*k])))),
            "请从原织域项目、执行节点和主目录继续此会话");
        spec["project_context"] = context.clone();
    } else if let Some(previous) = previous {
        // Direct MCP resume/fork (by Weviar task or native thread ID) follows
        // exactly the same execution account's association as the project UI.
        ensure!(provider::canonical(Path::new(text(&spec,"cwd")?))? == provider::canonical(Path::new(text(&previous,"path")?))?,
            "续接必须使用项目原主目录");
        binding = Some(previous);
    }
    if let Some(binding) = &mut binding {
        binding["native_cwd"] = spec["cwd"].clone();
        spec["project_binding"] = binding.clone();
        spec["project_mcp_url"] = binding["mcp_url"].clone();
    }
    let program=dunce::canonicalize(program.context("执行账户缺少 Workbench Worker")?)?;
    provider::codex()?;
    terminal::current(&terminal::home()?).context("执行账户的持久进程服务未就绪")?;
    let worker_key = weviar_core::identity::random_hex::<8>()?;
    let payload=terminal_agent::managed_payload(&dir,&program,&["codex-task",dir.to_str().context("任务路径编码无效")?,"managed"])?;
    store::save(&receipt,&receipt_value)?;
    store::save(&dir.join("request.json"),&spec)?;
    let mut initial=json!({"id":task,"name":"Codex","status":"working","stage":"已排队",
        "created_at":worker::timestamp(),"manager":"wevia","owner_managed":true,"worker_key":worker_key,
        "workspace":spec["workspace"],"worktree":spec["workspace"],"cwd":spec["cwd"],"project_binding":binding});
    worker::store_status(&dir, &mut initial)?;
    let sent=terminal::request(&terminal::home()?,"process-start",&worker_key,Some(payload.as_bytes()));
    let rejection = sent.as_ref().err().and_then(terminal::start_rejection);
    if let Some(reason) = rejection {
        initial["status"] = "failed".into();
        initial["stage"] = "结束".into();
        initial["error"] = format!("Codex 工作进程未启动：{reason}").into();
        worker::store_status(&dir, &mut initial)?;
    }
    drop(_lock);
    let mut result=snapshot(base,&task)?;
    if let Some(e)=sent.as_ref().err().filter(|_| rejection.is_none()) {
        result["submission_warning"]=format!("未确认启动：{e}；查询原任务，勿重新派单").into();
    }
    Ok(result)
}
/// An already-published operation stays queryable by its original request even
/// when the node restarts, its port changes, or the registration disappears.
pub(crate) fn project_receipt(project:&Value, arguments:&Value)->Result<Option<Value>> {
    project_receipt_at(&root()?, project, arguments)
}

fn project_receipt_at(base:&Path, project:&Value, arguments:&Value)->Result<Option<Value>> {
    let key = text(arguments,"request_id")?;
    ensure!(hex_id(key,24), "项目启动编号无效");
    let task = format!("codex_{key}");
    let dir = base.join(&task);
    if !dir.join("status.json").try_exists()? { return Ok(None); }
    let receipt = store::read(&folder(base,&task)?.join("submission.json"))?;
    let binding = &receipt["project_binding"];
    ensure!(binding.is_object() && binding["id"] == project["project_id"]
        && binding["main_directory"] == project["directory_id"]
        && ["working_directory","member","incarnation"].iter().all(|key|
            project.get(*key).is_none_or(|value| value == &binding[if *key=="working_directory" {"path"} else {*key}])),
        "同一 request_id 已用于不同派单");
    // Build the complete expected arguments from the saved directory. No live
    // project/path lookup is required to recover a published receipt. Transport
    // generations and the node's current loopback port are not submission intent.
    let expected = project_arguments(arguments, text(binding,"path")?)?;
    ensure!(receipt["arguments"] == expected, "同一 request_id 已用于不同派单");
    Ok(Some(snapshot(base, &task)?))
}

fn project_arguments(arguments:&Value, workspace:&str)->Result<Value> {
    submission_fields(arguments)?;
    ensure!(["workspace","worktree","cwd"].iter().all(|key| arguments.get(*key).is_none()),
        "织域项目派单使用所选主目录，不能另选 workspace、worktree 或 cwd");
    let mut args = arguments.clone();
    args["workspace"] = json!(workspace);
    Ok(args)
}

pub(crate) fn project_submit(arguments:&Value, context:&Value, port:u16, worker:&Path)->Result<Value> {
    let args = project_arguments(arguments, text(context,"working_directory")?)?;
    submit(&root()?, &args, Some(worker), Some((context,port)))
}

// Persistent summaries also serve one-shot SSH terminal-rpc processes. Only
// status.json participates in this stamp: publishing the summary changes its
// directory metadata. Directory ownership is checked on every enumeration.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct StatusStamp {
    status: node::MetadataStamp,
    #[cfg(windows)]
    identity: (u64, String, i64),
}
fn status_stamp(dir: &Path) -> Option<StatusStamp> {
    let directory = fs::symlink_metadata(dir).ok()?;
    let file_meta = fs::symlink_metadata(dir.join("status.json")).ok()?;
    if !directory.is_dir() || !file_meta.is_file() { return None; }
    directory.modified().ok()?;
    let status = node::metadata_stamp(&file_meta)?;
    #[cfg(windows)]
    let identity = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
        if directory.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || file_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return None; }
        // Windows path metadata alone does not reliably distinguish an
        // atomic replacement with the same size and timestamps.
        let file = OpenOptions::new().read(true).access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(dir.join("status.json")).ok()?;
        let stamp = node::snapshot_stamp(&file)?;
        if stamp.1 != status { return None; }
        (stamp.0.0, format!("{:032x}",stamp.0.1),stamp.2)
    };
    Some(StatusStamp { status, #[cfg(windows)] identity })
}
fn compact_record(mut value:Value)->Value {
    value["phase"]=record_phase(&value).into();
    let fields=value.as_object_mut().unwrap();
    fields.remove("result");
    fields.remove("worker_key");
    value
}
fn publish_summary(dir:&Path, stamp:&StatusStamp, record:&Value)->io::Result<()> {
    if !matches!(record["status"].as_str(),Some("completed"|"cancelled"|"failed")) {
        return Ok(());
    }
    store::save(&dir.join("list-summary.json"),&json!({"version":1,"status_stamp":stamp,"record":record}))
}
pub(super) fn refresh_list_summary(dir:&Path)->io::Result<()> {
    let before=status_stamp(dir).ok_or_else(||io::Error::other("任务状态戳不可用"))?;
    let value=read_status(dir)?;
    owned_record(dir,&value).map_err(io::Error::other)?;
    if status_stamp(dir).as_ref()!=Some(&before) {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    publish_summary(dir,&before,&compact_record(value))
}
fn list_record(dir:&Path)->Result<Value> {
    let before=status_stamp(dir);
    if let (Some(stamp),Ok(mut cached))=(&before,store::read(&dir.join("list-summary.json"))) {
        let saved=cached.get_mut("status_stamp").and_then(|s|serde_json::from_value::<StatusStamp>(s.take()).ok());
        let row=&cached["record"];
        let terminal=matches!(row["status"].as_str(),Some("completed"|"cancelled"|"failed"));
        let phase=matches!(row["phase"].as_str(),Some("complete"|"cancelled"|"error"));
        if cached["version"]==1 && saved.as_ref()==Some(stamp) && terminal && phase && owned_record(dir,row).is_ok()
            && row.get("result").is_none() && row.get("worker_key").is_none()
            && status_stamp(dir).as_ref()==Some(stamp) {
            return Ok(cached["record"].take());
        }
    }
    let row=compact_record(record(dir)?);
    // The status is authoritative even if the cache cannot be published. A
    // replacement during the read must not receive an old row under a new ID.
    if let Some(stamp)=before.filter(|stamp|status_stamp(dir).as_ref()==Some(stamp)) {
        let _=publish_summary(dir,&stamp,&row);
    }
    Ok(row)
}

struct IndexedSession {
    stamp: StatusStamp,
    summary: Arc<Value>,
}
struct SessionIndex {
    base: PathBuf,
    entries: HashMap<String, IndexedSession>,
    age: BTreeSet<(SystemTime, String)>,
    limit: usize,
    #[cfg(test)]
    reads: usize,
}
impl Default for SessionIndex {
    fn default() -> Self {
        Self {base:PathBuf::new(),entries:HashMap::new(),
            age:BTreeSet::new(),limit:4096,
            #[cfg(test)] reads:0}
    }
}
impl SessionIndex {
    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            self.age.remove(&(entry.stamp.status.modified, key.to_owned()));
        }
    }

    fn insert(&mut self, key: &str, entry: IndexedSession) {
        self.remove(key);
        if self.limit == 0 { return; }
        let age = (entry.stamp.status.modified, key.to_owned());
        if self.entries.len() >= self.limit {
            let Some(oldest) = self.age.first().cloned() else { return; };
            if age <= oldest { return; }
            self.remove(&oldest.1);
        }
        self.age.insert(age);
        self.entries.insert(key.to_owned(), entry);
    }

    fn enumerate(&mut self, base: &Path) -> Result<Vec<String>> {
        // Directory timestamps may have coarse resolution even on local
        // filesystems. A cheap name-only enumeration is necessary to discover
        // new tasks and deletions immediately, including older workers.
        let mut keys = Vec::new();
        for entry in fs::read_dir(base)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() { continue; }
            let name = entry.file_name();
            if let Some(key) = name.to_str().filter(|s| id(s)) { keys.push(key.to_owned()); }
        }
        keys.sort_unstable();
        let present: HashSet<_> = keys.iter().map(String::as_str).collect();
        let removed: Vec<_> = self.entries.keys().filter(|k| !present.contains(k.as_str())).cloned().collect();
        for key in removed { self.remove(&key); }
        Ok(keys)
    }

    // One bounded index serves both views. Enumerate every time so new jobs,
    // replacement files and removed directories take effect immediately.
    fn visit(&mut self, base: &Path, mut visit: impl FnMut(&Arc<Value>)) -> Result<()> {
        if self.base != base {
            let limit = self.limit;
            *self = Self {base:base.to_owned(),limit,..Self::default()};
        }
        for key in self.enumerate(base)? {
            let Ok(dir) = folder(base,&key) else { self.remove(&key); continue };
            let stamp = status_stamp(&dir);
            if let Some(entry) = self.entries.get(&key).filter(|e| Some(&e.stamp)==stamp.as_ref()) {
                visit(&entry.summary);
                continue;
            }
            self.remove(&key);
            #[cfg(test)] { self.reads += 1; }
            let Ok(summary) = list_record(&dir).map(Arc::new) else { continue };
            visit(&summary);
            // Never cache a live task or publish a replacement under the old stamp.
            if matches!(summary["status"].as_str(),Some("completed"|"cancelled"|"failed")) {
                if let Some(stamp) = stamp.filter(|s| status_stamp(&dir).as_ref()==Some(s)) {
                    self.insert(&key, IndexedSession {stamp,summary});
                }
            }
        }
        Ok(())
    }

    fn sessions(&mut self, base: &Path, project: &str) -> Result<Value> {
        let mut rows=Vec::new();
        self.visit(base,|record| {
            let binding=&record["project_binding"];
            if binding["id"]==project && record["codex_session_id"].is_string() &&
                matches!(record["status"].as_str(),Some("completed"|"cancelled"|"failed")) {
                rows.push(json!({"id":record["id"],"native_session_id":record["codex_session_id"],
                    "main_directory":binding["main_directory"],"path":binding["path"],
                    "label":record["codex_session_id"],"phase":record["phase"],"updated_at":record["updated_at"]}));
            }
        })?;
        rows.sort_by(|a,b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()).then_with(|| a["id"].as_str().cmp(&b["id"].as_str())));
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row["native_session_id"].as_str().unwrap_or_default().to_owned()));
        Ok(json!({"sessions":rows}))
    }
}

fn summary_index() -> &'static Mutex<SessionIndex> {
    static INDEX: OnceLock<Mutex<SessionIndex>> = OnceLock::new();
    INDEX.get_or_init(Default::default)
}

pub(crate) fn project_sessions(project:&str)->Result<Value> {
    let base = root()?;
    summary_index().lock().unwrap_or_else(|e|e.into_inner()).sessions(&base, project)
}

fn list(base:&Path,v:&Value)->Result<Value> {
    let cursor=integer(v,"cursor",0,0,9_007_199_254_740_991)?;
    let limit=integer(v,"limit",50,1,100)? as usize;
    let mut rows=Vec::new();
    summary_index().lock().unwrap_or_else(|e|e.into_inner()).visit(base,|row|rows.push(row.clone()))?;
    let active=|v:&Value| matches!(v["phase"].as_str(),Some("queued"|"running"|"waiting_input"|"unknown"));
    rows.sort_by(|a,b|active(b).cmp(&active(a)).then_with(||b["created_at"].as_str().cmp(&a["created_at"].as_str())).then_with(||a["id"].as_str().cmp(&b["id"].as_str())));
    let (mut result, page) = node::offset_page(rows, cursor, limit);
    // Sort shared summaries. Only the selected rows need owned, mutable JSON.
    let mut jobs: Vec<_> = page.map(Arc::unwrap_or_clone).collect();
    for row in &mut jobs {
        if row["status"]=="working" {
            // Resolve live workers and questions only for the requested page.
            *row=snapshot(base,text(row,"id")?)?;
            row.as_object_mut().unwrap().remove("result");
            row.as_object_mut().unwrap().remove("pending");
        } else {
            row["cancel_requested"]=base.join(text(row,"id")?).join("cancel").is_file().into();
        }
    }
    result["jobs"] = Value::Array(jobs);
    Ok(result)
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
        Ok(mut f)=>terminal_agent::page(&mut f,offset,limit,format,status["status"]=="working")?,
        Err(e) if e.kind()==io::ErrorKind::NotFound=>{
            ensure!(offset==0,"输出位置超出已有内容");
            json!({"data":"","encoding":if format=="base64"{"base64"}else{"utf-8-lossy"},"offset":0,"next_offset":0,"bytes":0,"size":0,"more":false})
        },
        Err(e)=>return Err(e.into()),
    };
    result["status"]=status["status"].clone();result["phase"]=status["phase"].clone();Ok(result)
}
/// The model and effort a new Codex session starts with. A selected profile can
/// override both, so its presence means the answer is unknown.
fn configured(text:&str)->(Option<String>,Option<String>) {
    let mut found=(None,None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {break;}
        let Some((key,value))=line.split_once('=') else {continue;};
        let value=value.trim();
        let Some(quote)=value.chars().next().filter(|c|matches!(c,'"'|'\'')) else {continue;};
        let Some((value,_))=value[1..].split_once(quote) else {continue;};
        match key.trim() {
            "profile"=>return (None,None),
            "model"=>found.0=Some(value.to_owned()),
            "model_reasoning_effort"=>found.1=Some(value.to_owned()),
            _=>{}
        }
    }
    found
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
            let (model,effort)=configured(&fs::read_to_string(super::probe::home().join("config.toml")).unwrap_or_default());
            return Ok(json!({"source":source,"models":serde_json::from_str::<Value>(&projected)?,"model":model,"effort":effort}));
        }
    }
    bail!("无法取得执行账户的 Codex 模型目录")
}
pub fn execute(v:&Value,program:Option<&Path>)->Result<Value> {
    let op=text(v,"op")?;
    if op=="codex-models" {return models(v);}
    if matches!(op,"codex-sessions"|"codex-history") {
        return super::native::read(v, op=="codex-history");
    }
    let base=root()?;
    match op {
        "codex-submit"=>{
            let mut args=v.clone();
            args.as_object_mut().context("派单参数无效")?.remove("op");
            submit(&base,&args,program,None)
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

#[cfg(test)]
mod project_tests {
    use super::*;

    fn fixture(base:&Path, n:usize, status:&str)->PathBuf {
        let key=format!("codex_{n:024x}");
        let dir=base.join(&key);
        node::private_directory(&dir).unwrap();
        store::save(&dir.join("status.json"),&json!({"id":key,"status":status,"owner_managed":true,
            "worker_key":"worker","created_at":format!("2026-01-{n:02}"),"result":{"content":"x".repeat(512*1024)}})).unwrap();
        dir
    }

    #[test]
    fn configured_model_is_reported_only_when_it_is_certain() {
        let text="# comment\nmodel = \"gpt-example\" # note\nmodel_reasoning_effort='high'\napproval_policy = \"never\"\n[profiles.fast]\nmodel = \"other\"\n";
        assert_eq!(configured(text),(Some("gpt-example".into()),Some("high".into())));
        assert_eq!(configured("model_provider = \"x\"\n[a]\nmodel=\"other\""),(None,None));
        assert_eq!(configured("model = \"gpt-example\"\nprofile = \"fast\""),(None,None));
        assert_eq!(configured("model = \"broken"),(None,None));
    }

    #[test]
    fn stopped_generic_workers_recover_only_after_both_checks() {
        let base=tempfile::tempdir().unwrap();
        let dir=fixture(base.path(),1,"working");
        let original=store::read(&dir.join("status.json")).unwrap();
        let lock=store::lock(&dir.join("runner.lock"),false).unwrap();
        assert_eq!(recover_record(&dir,original.clone(),|_|panic!("locked worker must not be queried")).unwrap()["status"],"working");
        // A real worker publishes status before its summary and lease release.
        // A terminal status after the initial read must win even with a busy lease.
        let mut completed=original.clone();completed["status"]=json!("completed");
        store::save(&dir.join("status.json"),&completed).unwrap();
        assert_eq!(recover_record(&dir,original.clone(),|_|panic!("terminal task must not be queried")).unwrap()["status"],"completed");
        completed["owner_managed"]=false.into();
        store::save(&dir.join("status.json"),&completed).unwrap();
        assert!(recover_record(&dir,original.clone(),|_|panic!("locked worker must not be queried")).is_err());
        fs::write(dir.join("status.json"),b"broken").unwrap();
        assert_eq!(recover_record(&dir,original,|_|panic!("locked worker must not be queried")).unwrap()["status"],"working");
        drop(lock);
        // Separate leases keep the availability cases independent of concurrent
        // process-spawning tests that can briefly inherit another test's lock.
        for (n,reply,expected) in [(2,Some(true),"working"),(3,None,"working"),(4,Some(false),"failed")] {
            let dir=fixture(base.path(),n,"working");
            let original=store::read(&dir.join("status.json")).unwrap();
            assert_eq!(recover_record(&dir,original,|_|reply.context("service unavailable")).unwrap()["status"],expected);
            assert_eq!(store::read(&dir.join("status.json")).unwrap()["status"],expected);
        }
        for bytes in [b"{}".as_slice(),b"{\"running\":null}",b"{\"running\":0}",b"broken"] {
            assert!(running_reply(bytes).is_err());
        }
        assert!(!running_reply(b"{\"running\":false}").unwrap());
    }

    #[test]
    fn list_summary_child_process() {
        let Some(base)=std::env::var_os("WEVIA_TEST_LIST_SUMMARY") else {return;};
        let base=PathBuf::from(base);
        STATUS_READS.with(|count|count.set(0));
        let value=list(&base,&json!({"limit":2})).unwrap();
        store::save(&base.join("child-result.json"),&json!({"reads":STATUS_READS.with(|count|count.get()),"value":value})).unwrap();
    }

    #[test]
    fn list_summaries_survive_short_lived_readers_without_loading_results() {
        let base=tempfile::tempdir().unwrap();
        for n in 1..=3 {fixture(base.path(),n,"completed");}
        let child=|| {
            let output=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","agent::owned::project_tests::list_summary_child_process","--nocapture"])
                .env("WEVIA_TEST_LIST_SUMMARY",base.path()).output().unwrap();
            assert!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
            store::read(&base.path().join("child-result.json")).unwrap()
        };
        let first=child();
        assert_eq!(first["reads"],3);
        assert_eq!(first["value"]["total"],3);
        assert_eq!(first["value"]["next_cursor"],2);
        assert!(first["value"]["jobs"][0].get("result").is_none());
        assert!(first["value"]["jobs"][0].get("worker_key").is_none());
        let second=child();
        assert_eq!(second["reads"],0,"a fresh process must reuse persistent summaries");
        assert_eq!(second["value"],first["value"]);
    }

    #[test]
    fn active_jobs_do_not_publish_throwaway_summaries() {
        let base=tempfile::tempdir().unwrap();
        let dir=fixture(base.path(),1,"working");
        refresh_list_summary(&dir).unwrap();
        for _ in 0..2 {
            assert_eq!(list_record(&dir).unwrap()["status"],"working");
            assert!(!dir.join("list-summary.json").exists());
        }
    }

    #[test]
    fn summary_repair_observes_replacements_and_preserves_get_contract() {
        let base=tempfile::tempdir().unwrap();
        let dir=fixture(base.path(),1,"completed");
        list_record(&dir).unwrap();
        STATUS_READS.with(|count|count.set(0));
        // A receipt changes the directory, not the authoritative status.
        fs::write(dir.join("cancel"),b"").unwrap();
        assert!(list(base.path(),&json!({})).unwrap()["jobs"][0]["cancel_requested"].as_bool().unwrap());
        assert_eq!(STATUS_READS.with(|count|count.get()),0);
        let mut changed=store::read(&dir.join("status.json")).unwrap();
        let modified=fs::metadata(dir.join("status.json")).unwrap().modified().unwrap();
        changed["status"]=json!("cancelled");
        store::save(&dir.join("status.json"),&changed).unwrap();
        OpenOptions::new().write(true).open(dir.join("status.json")).unwrap().set_modified(modified).unwrap();
        assert_eq!(list_record(&dir).unwrap()["phase"],"cancelled");
        assert_eq!(STATUS_READS.with(|count|count.get()),1);
        fs::write(dir.join("list-summary.json"),b"{broken").unwrap();
        assert_eq!(list_record(&dir).unwrap()["phase"],"cancelled");
        let key=dir.file_name().unwrap().to_str().unwrap();
        assert_eq!(snapshot(base.path(),key).unwrap()["result"],changed["result"]);
        // Cache publication failure cannot roll back authoritative completion.
        fs::remove_file(dir.join("list-summary.json")).unwrap();
        fs::create_dir(dir.join("list-summary.json")).unwrap();
        changed["status"]=json!("completed");changed["result"]["isError"]=json!(true);
        worker::store_status(&dir,&mut changed).unwrap();
        assert_eq!(list_record(&dir).unwrap()["phase"],"error");
        assert_eq!(snapshot(base.path(),key).unwrap()["result"],changed["result"]);
    }

    #[test]
    fn task_and_project_views_share_only_unchanged_terminal_summaries() {
        let root=tempfile::tempdir().unwrap();
        let dir=fixture(root.path(),1,"completed");
        let mut index=SessionIndex::default();
        index.sessions(root.path(),"project").unwrap();
        let mut seen=Vec::new();
        index.visit(root.path(),|v|seen.push(v["phase"].clone())).unwrap();
        assert_eq!(index.reads,1);
        assert_eq!(seen,[json!("complete")]);
        let mut updated=store::read(&dir.join("status.json")).unwrap();
        updated["status"]="failed".into();
        store::save(&dir.join("status.json"),&updated).unwrap();
        index.visit(root.path(),|v|seen.push(v["phase"].clone())).unwrap();
        assert_eq!(index.reads,2);
        assert_eq!(seen[1],"error");
    }

    #[test]
    fn project_session_index_observes_atomic_updates_deletion_and_other_projects() {
        let base = tempfile::tempdir().unwrap();
        let key = format!("codex_{}", "b".repeat(24));
        let dir = base.path().join(&key);
        node::private_directory(&dir).unwrap();
        let mut status = json!({"id":key,"status":"completed","owner_managed":true,
            "codex_session_id":"native","updated_at":"2026-01-01","project_binding":{"id":"p","main_directory":"d","path":"/one"}});
        let path = dir.join("status.json");
        store::save(&path, &status).unwrap();
        let mut index = SessionIndex::default();
        assert_eq!(index.sessions(base.path(),"p").unwrap()["sessions"][0]["path"], "/one");
        assert!(index.entries.contains_key(&key));
        assert_eq!(index.reads, 1);
        assert_eq!(index.sessions(base.path(),"q").unwrap()["sessions"], json!([]));
        assert_eq!(index.reads, 1, "unchanged history must not be parsed again");
        status["project_binding"]["id"] = json!("q");
        status["project_binding"]["path"] = json!("/two");
        store::save(&path, &status).unwrap();
        assert_eq!(index.sessions(base.path(),"p").unwrap()["sessions"], json!([]));
        assert_eq!(index.sessions(base.path(),"q").unwrap()["sessions"][0]["path"], "/two");
        status["status"] = json!("working");
        status["codex_session_id"] = Value::Null;
        store::save(&path, &status).unwrap();
        assert_eq!(index.sessions(base.path(),"q").unwrap()["sessions"], json!([]));
        assert!(!index.entries.contains_key(&key));
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(index.sessions(base.path(),"q").unwrap()["sessions"], json!([]));
    }

    #[test]
    fn project_session_index_keeps_new_records_and_lists_evicted_history() {
        let base = tempfile::tempdir().unwrap();
        let mut index = SessionIndex {limit:2,..SessionIndex::default()};
        let keys: Vec<_> = (1..=3).map(|n| format!("codex_{n:024x}")).collect();
        for (i,key) in keys.iter().enumerate() {
            let dir = base.path().join(key);
            node::private_directory(&dir).unwrap();
            let path = dir.join("status.json");
            store::save(&path,&json!({"id":key,"status":"completed","owner_managed":true,
                "codex_session_id":key,"updated_at":format!("2026-01-0{}",i+1),
                "project_binding":{"id":"p","main_directory":"d","path":"/one"}})).unwrap();
            OpenOptions::new().write(true).open(&path).unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100+i as u64)).unwrap();
            let rows = index.sessions(base.path(),"p").unwrap();
            assert_eq!(rows["sessions"].as_array().unwrap().len(), i+1);
        }
        assert_eq!(index.entries.len(), 2);
        assert!(!index.entries.contains_key(&keys[0]));
        assert!(index.entries.contains_key(&keys[2]));
        assert_eq!(index.sessions(base.path(),"p").unwrap()["sessions"].as_array().unwrap().len(), 3);
        let reads = index.reads;
        index.sessions(base.path(),"p").unwrap();
        assert_eq!(index.reads - reads, 1, "only evicted history needs parsing");
    }

    #[test]
    fn replay_completed_launch_after_project_or_workspace_disappears() {
        let base = tempfile::tempdir().unwrap();
        let key = "a".repeat(24);
        let task = format!("codex_{key}");
        let dir = base.path().join(&task);
        node::private_directory(&dir).unwrap();
        let binding = json!({"id":"p","main_directory":"d","path":"/registered","member":"member","incarnation":"first",
            "mcp_url":"http://127.0.0.1:1/mcp"});
        let arguments = json!({"request_id":key,"task":"inspect","write":false,"model":"fixture","reasoning_effort":"high",
            "images":["sample.png"],"output_schema":{"type":"object"},"web_search":"disabled",
            "skip_git_repo_check":true,"expect_head":"abcdef0","project":"annotation"});
        store::save(&dir.join("submission.json"), &json!({"project_binding":binding,
            "arguments":project_arguments(&arguments,"/registered").unwrap()})).unwrap();
        store::save(&dir.join("status.json"), &json!({"id":task,"status":"completed","owner_managed":true})).unwrap();
        let project = json!({"project_id":"p","directory_id":"d","working_directory":"/registered",
            "member":"member","incarnation":"first"});
        assert_eq!(project_receipt_at(base.path(),&project,&arguments).unwrap().unwrap()["id"],task);
        for (key,value) in [
            ("task",json!("different")),("write",json!(true)),("model",json!("other")),
            ("reasoning_effort",json!("low")),("review",json!({"target":"uncommitted"})),
            ("images",json!([])),("output_schema",json!({"type":"string"})),("ephemeral",json!(true)),
            ("web_search",json!("live")),("skip_git_repo_check",json!(false)),("expect_head",json!("1234567")),
            ("project",json!("other")),("session",json!({"action":"resume","task_id":"previous"})),
        ] {
            let mut changed=arguments.clone();changed[key]=value;
            assert!(project_receipt_at(base.path(),&project,&changed).is_err(),"changed {key}");
        }
        for key in ["project_id","directory_id","working_directory","member","incarnation"] {
            let mut changed=project.clone();changed[key]=json!("another");
            assert!(project_receipt_at(base.path(),&changed,&arguments).is_err(),"changed {key}");
        }
        // A generic legacy task with the same request ID cannot become a
        // project-bound task just because its task text happens to match.
        store::save(&dir.join("submission.json"),&arguments).unwrap();
        assert!(project_receipt_at(base.path(),&project,&arguments).is_err());
    }

    #[test]
    fn project_submission_keeps_options_and_uses_only_the_main_directory() {
        let base=tempfile::tempdir().unwrap();
        let workspace=tempfile::tempdir().unwrap();
        let main=workspace.path().to_str().unwrap();
        let options=json!({"request_id":"a".repeat(24),"task":"inspect","model":"fixture","reasoning_effort":"high",
            "skip_git_repo_check":true,"output_schema":{"type":"object"},"web_search":"cached"});
        let args=project_arguments(&options,main).unwrap();
        let spec=normalize(base.path(),&args).unwrap();
        assert_ne!(spec["write"],true,"ordinary MCP remains read-only by default");
        assert_eq!(spec["model"],"fixture");
        assert_eq!(spec["reasoning_effort"],"high");
        assert_eq!(spec["cwd"],json!(provider::canonical(workspace.path()).unwrap()));
        assert_eq!(spec["output_schema"],options["output_schema"]);
        for key in ["workspace","worktree","cwd","unexpected"] {
            let mut changed=options.clone();changed[key]=json!(main);
            assert!(project_arguments(&changed,main).is_err(),"{key}");
        }
        let mut ui=options.clone();ui["write"]=json!(true);
        assert_eq!(normalize(base.path(),&project_arguments(&ui,main).unwrap()).unwrap()["write"],true);
        let mut review=json!({"request_id":"b".repeat(24),"review":{"target":"base","ref":"main"},"skip_git_repo_check":true});
        assert!(normalize(base.path(),&project_arguments(&review,main).unwrap()).is_ok());
        review["write"]=json!(true);
        assert!(normalize(base.path(),&project_arguments(&review,main).unwrap()).is_err());
    }

    #[test]
    fn answered_question_leaves_waiting_input_immediately() {
        let base = tempfile::tempdir().unwrap();
        let key = "codex_000000000000000000000001";
        let dir = base.path().join(key);
        node::private_directory(&dir).unwrap();
        let question_id = "a".repeat(32);
        store::save(
            &dir.join("questions.json"),
            &json!([{"id":question_id,"questions":[{"id":"q1","question":"选哪个",
                "options":[{"label":"A"}],"isOther":false}],"blocking":true}]),
        )
        .unwrap();
        store::save(
            &dir.join("status.json"),
            &json!({"id":key,"status":"working","owner_managed":true,"worker_key":"worker",
                "stage":"运行中","name":"测试任务"}),
        )
        .unwrap();
        let _lock = store::lock(&dir.join("runner.lock"), true).unwrap();
        let questions=dir.join("questions.json");
        let mut rows=store::read(&questions).unwrap();
        rows[0]["blocking"]=false.into();
        store::save(&questions,&rows).unwrap();
        let optional=snapshot(base.path(),key).unwrap();
        assert_eq!(optional["phase"],"running");
        assert_eq!(optional["pending"][0]["id"],question_id);
        rows[0]["blocking"]=true.into();
        store::save(&questions,&rows).unwrap();
        assert_eq!(snapshot(base.path(), key).unwrap()["phase"], "waiting_input");
        tasks::owner_answer(base.path(), key, &json!(question_id), &json!({"q1":"A"})).unwrap();
        let after = snapshot(base.path(), key).unwrap();
        assert_eq!(after["phase"], "running", "{after}");
        assert!(after["pending"].as_array().is_some_and(Vec::is_empty), "{after}");
    }
}
