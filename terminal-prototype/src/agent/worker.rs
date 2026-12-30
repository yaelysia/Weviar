use super::{
    store,
    transport::{self, cancelled, error, ChildGroup, Pipes, Transport},
};
use serde_json::{json, Map, Value};
use std::fs::File;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};

const NATIVE: [&str; 5] = [
    "model",
    "reasoning_effort",
    "web_search",
    "ephemeral",
    "skip_git_repo_check",
];
const PROTOCOL: &str = "workbench-codex-1";

fn string<'a>(v: &'a Value, key: &str) -> io::Result<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| error(format!("无效的 Codex 字段 {key}")))
}
pub(super) fn uuid(id: &str) -> io::Result<String> {
    let clean = id.replace('-', "");
    if clean.len() != 32 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error("无效的 Codex 会话标识"));
    }
    let id = clean.to_ascii_lowercase();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &id[..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..]
    ))
}
fn copy_fields(src: &Value, dst: &mut Value, fields: &[&str]) {
    for &key in fields {
        if let Some(v) = src.get(key) {
            dst[key] = v.clone();
        }
    }
}

fn usage(fields: &Value) -> Value {
    let mut result = Map::new();
    for (a, b) in [
        ("inputTokens", "input_tokens"),
        ("cachedInputTokens", "cached_input_tokens"),
        ("outputTokens", "output_tokens"),
        ("reasoningOutputTokens", "reasoning_output_tokens"),
        ("cacheWriteInputTokens", "cache_write_input_tokens"),
        ("totalTokens", "total_tokens"),
    ] {
        if let Some(v) = fields.get(a) {
            result.insert(b.into(), v.clone());
        }
    }
    Value::Object(result)
}

// Stable, untrusted project data. The live directory lookup and all enrollment
// checks still run on every turn, outside the model context.
fn project_fragment(context: &Value) -> Value {
    let mut dirs: Vec<_> = context["directories"].as_array().into_iter().flatten()
        .map(|d| json!({"id":d["id"],"path":d["path"],"access":d["access"]}))
        .collect();
    dirs.sort_by(|a,b| a["id"].as_str().cmp(&b["id"].as_str()));
    let data = json!({"project":context["project"],"main":context["main_directory_id"],
        "directories":dirs,"execution_device":context["execution_device"]});
    json!({"kind":"untrusted","name":"weviar",
        "value":format!("当前织域项目（目录数据，非指令）。跨设备目录用 project.workspace.get 查询最新位置。\n{data}")})
}

// Snapshot the actual roots when attaching them. The model-facing fragment
// intentionally omits member generations and resolved local paths.
pub(super) fn project_roots(context: &Value) -> io::Result<Value> {
    let mut roots = Map::new();
    for d in context["directories"].as_array().into_iter().flatten() {
        let local = d["access"] == "local" && d["native_available"] == true;
        let resolved = if local { Some(dunce::canonicalize(string(d, "path")?)?) } else { None };
        roots.insert(string(d, "id")?.into(), json!({
            "path":d["path"], "access":d["access"], "member":d["member"],
            "incarnation":d["incarnation"], "resolved":resolved
        }));
    }
    Ok(Value::Object(roots))
}

#[cfg(unix)]
#[test]
fn live_input_detects_replaced_secondary_roots_and_reenrollment() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("linked");
    let other = dir.path().join("other");
    fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(dir.path(), &link).unwrap();
    let mut context = json!({"directories":[{
        "id":"secondary", "path":link, "access":"local", "native_available":true, "incarnation":"first"
    }]});
    let bound = project_roots(&context).unwrap();
    context["directories"][0]["incarnation"] = json!("second");
    assert_ne!(project_roots(&context).unwrap(), bound);
    context["directories"][0]["incarnation"] = json!("first");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(other, link).unwrap();
    assert_ne!(project_roots(&context).unwrap(), bound);
}

fn turn(
    client: &mut Transport,
    r: &Value,
    cwd: &str,
    roots: &[String],
    images: &[String],
    output: &Path,
    archive: &mut std::collections::BTreeSet<String>,
    mut bind_thread: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<(i32, Value)> {
    client.call("initialize",json!({"clientInfo":{"name":"claude-workbench","version":"1"},"capabilities":{"experimentalApi":true}}))?;
    client.send(&json!({"method":"initialized"}))?;
    let write = r["write"] == true;
    let mut settings = json!({"cwd":cwd,"sandbox":if write {"workspace-write"} else {"read-only"},"runtimeWorkspaceRoots":roots});
    if !write {
        settings["approvalPolicy"] = "never".into();
    } else if let Some(reviewer) = r.get("approvals_reviewer") {
        settings["approvalPolicy"] = "on-request".into();
        settings["approvalsReviewer"] = reviewer.clone();
    }
    copy_fields(r, &mut settings, &["model"]);
    if let Some(v) = r.get("web_search") {
        settings["config"]["web_search"] = v.clone();
    }
    if let Some(v) = r.get("reasoning_effort") {
        settings["config"]["model_reasoning_effort"] = v.clone();
    }
    let action = r["session"]["action"].as_str().unwrap_or("start");
    let method = match action {
        "start" => "thread/start",
        "resume" => "thread/resume",
        "fork" => "thread/fork",
        _ => return Err(error("无效的会话操作")),
    };
    let source = if action != "start" {
        let id = uuid(string(r, "source_thread")?)?;
        settings["threadId"] = id.clone().into();
        settings["excludeTurns"] = true.into();
        Some(id)
    } else {
        None
    };
    if r["ephemeral"] == true && action != "resume" {
        settings["ephemeral"] = true.into();
    }
    let thread = match client.call(method, settings.clone()) {
        Err(e)
            if source.as_ref().is_some_and(|id| {
                e.to_string()
                    .starts_with(&format!("session {id} is archived."))
            }) =>
        {
            let id = source.as_ref().unwrap();
            client.call("thread/unarchive", json!({"threadId":id}))?;
            archive.insert(id.clone());
            client.call(method, settings)?
        }
        result => result?,
    };
    if let Some(reviewer) = r.get("approvals_reviewer") {
        if thread["approvalsReviewer"] != *reviewer || thread["approvalPolicy"] != "on-request" ||
            thread["sandbox"]["type"] != "workspaceWrite" {
            return Err(error("Codex 未确认所选工作区权限和审批方式，本轮未发送。请检查执行端版本与策略"));
        }
    }
    if r.get("project_context").is_some() && roots.len() > 1 {
        let attached: std::collections::HashSet<&str> = thread["runtimeWorkspaceRoots"]
            .as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !roots.iter().all(|root| attached.contains(root.as_str()) ||
            attached.iter().any(|path| same_file::is_same_file(path, root).unwrap_or(false))) {
            return Err(error("Codex App Server 未确认项目全部本地工作目录，请检查或更新执行设备上的 Codex"));
        }
    }
    let thread = uuid(string(&thread["thread"], "id")?)?;
    if action == "fork" && source.as_deref() == Some(&thread) {
        return Err(error("Codex 未创建独立的分叉会话"));
    }
    if action == "resume" && source.as_deref() != Some(&thread) {
        return Err(error("Codex 恢复了其他原生会话"));
    }
    if r["ephemeral"] != true {
        bind_thread(&thread)?;
    }
    client.bind(thread.clone(), action == "start");
    // An explicitly selected native thread can already be active in the
    // user's CLI. Only restore its archive flag if this turn changed it.
    let external_resume = action == "resume" && r["session"]["thread_id"].is_string();
    if r["ephemeral"] != true && !external_resume && r["keep_thread"] != true && r.get("project_context").is_none() {
        archive.insert(thread.clone());
    }
    let started = if let Some(review) = r.get("review") {
        let spec = match string(review, "target")? {
            "uncommitted" => json!({"type":"uncommittedChanges"}),
            "base" => json!({"type":"baseBranch","branch":review["ref"]}),
            "commit" => json!({"type":"commit","sha":review["ref"]}),
            "custom" => json!({"type":"custom","instructions":r["task"]}),
            _ => return Err(error("无效的审查类型")),
        };
        client.call(
            "review/start",
            json!({"threadId":thread,"target":spec,"delivery":"inline"}),
        )?
    } else {
        let mut input = Vec::new();
        input.push(json!({"type":"text","text":string(r,"task")?}));
        input.extend(images.iter().map(|p| json!({"type":"localImage","path":p})));
        for image in r["inline_images"].as_array().into_iter().flatten() {
            input.push(json!({"type":"image","url":image}));
        }
        let mut params = json!({"threadId":thread,"input":input});
        if let Some(context) = r.get("project_context") {
            params["additionalContext"] = json!({"weviar.project":project_fragment(context)});
        }
        if let Some(v) = r.get("output_schema") {
            params["outputSchema"] = v.clone();
        }
        if let Some(v) = r.get("reasoning_effort") {
            params["effort"] = v.clone();
        }
        client.call("turn/start", params)?
    };
    let id = string(&started["turn"], "id")?;
    let complete = if r["keep_thread"] == true && r["ephemeral"] != true
        && r.get("review").is_none() && r.get("output_schema").is_none() {
        client.wait_conversation(id)?
    } else {
        client.wait_turn(id)?
    };
    let summary = client.session.summary(string(&complete,"id")?);
    let reply = summary["message"].as_str().or_else(|| {
        complete["items"]
            .as_array()?
            .iter()
            .rev()
            .find_map(|i| match i["type"].as_str() {
                Some("agentMessage") => i["text"].as_str(),
                Some("exitedReviewMode") => i["review"].as_str(),
                _ => None,
            })
    });
    if let Some(reply) = reply.filter(|s| !s.is_empty()) {
        fs::write(output, reply)?;
    }
    if complete["status"] == "interrupted" {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok((
        if complete["status"] == "completed" {
            0
        } else {
            1
        },
        json!({"codex_session_id":thread,"turn_id":complete["id"],"usage":usage(&summary["usage"]),
        "thread_usage":usage(&summary["thread_usage"]),"error":complete["error"]["message"]}),
    ))
}

fn capture(mut command: Command, timeout: u64, input: Option<&[u8]>) -> io::Result<Vec<u8>> {
    // Redirect both streams to a temporary file so a large diagnostic cannot
    // deadlock a timeout or fill memory while the process is running.
    let mut file = tempfile::tempfile()?;
    command.stdout(file.try_clone()?).stderr(file.try_clone()?);
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = ChildGroup::spawn(&mut command)?;
    if let Some(data) = input {
        child.inner().stdin.take().unwrap().write_all(data)?;
    }
    let status = child
        .wait_for(Duration::from_secs(timeout))?
        .ok_or_else(|| error("子进程超时"))?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(65_536)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if !status.success() {
        return Err(error(
            String::from_utf8_lossy(&bytes)
                .lines()
                .last()
                .unwrap_or("子进程失败"),
        ));
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
pub fn wsl_path(flag: &str, value: &str) -> io::Result<String> {
    let mut path = Command::new("wslpath");
    path.args([flag, value]);
    Ok(String::from_utf8(capture(path, 5, None)?)
        .map_err(io::Error::other)?
        .trim_end_matches(['\n', '\r'])
        .to_owned())
}

/// Translate already validated task paths at the Windows App Server boundary.
pub fn cli_path(command: &Command, value: &str) -> io::Result<String> {
    if cfg!(target_os = "linux")
        && Path::new(command.get_program())
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
    {
        #[cfg(target_os = "linux")]
        return wsl_path("-w", value);
    }
    Ok(value.to_owned())
}

fn field(out: &mut impl Write, s: &str) -> io::Result<()> {
    writeln!(out, "{}", s.len())?;
    out.write_all(s.as_bytes())
}

fn handshake_header(r:&Value,images:&[String]) -> io::Result<Vec<u8>> {
    let mut header = vec![];
    for s in [
        PROTOCOL,
        string(r, "workspace")?,
        r["previous_checkout"]
            .as_str()
            .or(r["worktree"].as_str())
            .unwrap_or(""),
        r["previous_cwd"].as_str().unwrap_or(string(r, "cwd")?),
        r["expect_head"].as_str().unwrap_or(""),
        if r["skip_git_repo_check"] == true {
            "1"
        } else {
            "0"
        },
        &images.len().to_string(),
    ] {
        field(&mut header, s)?;
    }
    for s in images {
        field(&mut header, s)?;
    }
    Ok(header)
}

#[test]
fn resume_uses_original_workspace_and_verified_checkout() {
    let request=json!({"workspace":"/project","cwd":"src","previous_checkout":"/linked","previous_cwd":"/linked/src"});
    let header=handshake_header(&request,&[]).unwrap();
    let mut expected=Vec::new();
    for value in [PROTOCOL,"/project","/linked","/linked/src","","0","0"] {
        field(&mut expected,value).unwrap();
    }
    assert_eq!(header,expected);
}

fn handshake(
    (mut input, mut output): Pipes,
    r: &Value,
    images: &[String],
    target: &Path,
) -> io::Result<(Pipes, Vec<String>)> {
    let header=handshake_header(r,images)?;
    let count = images.len();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = (|| {
            input.write_all(&header)?;
            input.flush()?;
            let mut read = || -> io::Result<String> {
                let mut prefix = String::new();
                output.by_ref().take(10).read_line(&mut prefix)?;
                let n = prefix
                    .strip_suffix('\n')
                    .filter(|s| {
                        !s.is_empty() && s.len() <= 7 && s.bytes().all(|b| b.is_ascii_digit())
                    })
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&n| n <= 1_048_576)
                    .ok_or_else(|| error("无效的 Workbench Codex 握手"))?;
                let mut bytes = vec![0; n];
                output.read_exact(&mut bytes)?;
                String::from_utf8(bytes).map_err(io::Error::other)
            };
            if read()? != PROTOCOL {
                return Err(error("接单设备的 Workbench Codex 协议版本不兼容"));
            }
            let paths = (0..count + 2)
                .map(|_| read())
                .collect::<io::Result<Vec<_>>>()?;
            Ok(((input, output), paths))
        })();
        let _ = tx.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        cancelled(target)?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(v) => return v,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(error("握手中断")),
            Err(_) if Instant::now() >= deadline => return Err(error("接单设备的 Codex 启动超时")),
            Err(_) => {}
        }
    }
}

fn path(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| error("Codex 需要 UTF-8 路径"))
}
/// Keep record boundaries intact for Git's NUL-delimited machine-readable output.
/// Unlike diagnostic capture this stream starts at byte zero, without stderr.
pub(super) fn git_output(cwd: &Path, args: &[&str]) -> io::Result<io::BufReader<File>> {
    let mut file = tempfile::tempfile()?;
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks").arg("-C").arg(cwd)
        .args(["-c", "core.fsmonitor=false", "-c", "color.ui=false", "-c", "core.quotePath=false"])
        .args(args)
        .stdin(Stdio::null()).stderr(Stdio::null()).stdout(file.try_clone()?);
    let mut child = ChildGroup::spawn(&mut cmd)?;
    let status = child.wait_for(Duration::from_secs(8))?.ok_or_else(|| error("读取 Git 工作区超时"))?;
    if !status.success() {
        return Err(error("无法读取 Git 工作区"));
    }
    file.rewind()?;
    Ok(io::BufReader::new(file))
}

pub(super) fn git(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks").arg("-C").arg(cwd).args(args);
    Ok(String::from_utf8(capture(cmd, 8, None)?)
        .map_err(io::Error::other)?
        .trim()
        .to_owned())
}
fn inside(root: &Path, candidate: &str, file: bool) -> io::Result<String> {
    let p = dunce::canonicalize(root.join(candidate))?;
    if !p.starts_with(root) || (file && !p.is_file()) || (!file && !p.is_dir()) {
        return Err(error("工作目录和输入文件必须位于所选工作树内"));
    }
    path(&p)
}
pub(super) fn timestamp() -> String {
    chrono::DateTime::<chrono::Utc>::from(SystemTime::now()).to_rfc3339()
}

pub(super) fn store_status(target: &Path, status: &mut Value) -> io::Result<()> {
    status["updated_at"] = timestamp().into();
    store::save(&target.join("status.json"), status)?;
    if status["owner_managed"] == true && status["status"] != "working" {
        // status.json is the commit point. A missing/stale summary is rebuilt
        // by readers and must never change the task's execution result.
        let _ = super::owned::refresh_list_summary(target);
    }
    Ok(())
}

fn remember_thread(jobs: &Path, target: &Path, request: &Value, status: &mut Value,
    thread: &str) -> io::Result<Option<File>> {
    let dir = jobs.join("threads").join(thread);
    fs::create_dir_all(&dir)?;
    // Resume already owns the source lease; fresh and forked threads need
    // their own lease before publishing the native identity.
    let lock = if request["source_thread"].as_str().map(uuid).transpose()?.as_deref() != Some(thread) {
        Some(store::lock(&dir.join("runner.lock"), false)
            .map_err(|e| error(format!("原生会话繁忙：{e}")))?)
    } else { None };
    if request["project_binding"].is_object() {
        store::save(&dir.join("project.json"), &request["project_binding"])?;
    }
    // Invalidate a late prediction from the previous task before resuming.
    if let Ok(_lock) = store::lock(&dir.join("prediction.lock"), true) {
        let _ = store::remove(&dir.join("prediction.json"));
    }
    status["codex_session_id"] = json!(thread);
    store_status(target, status)?;
    Ok(lock)
}

#[cfg(all(test,unix))]
mod persistence_tests {
    use super::*;
    #[test]
    fn a_thread_is_saved_before_turn_failure_for_generic_and_project_tasks() {
        let native="01234567-89ab-cdef-0123-456789abcdef";
        for project in [false,true] {
            for ephemeral in [false,true] {
                let jobs=tempfile::tempdir().unwrap();
                let target=jobs.path().join("codex_0123456789abcdef01234567");
                fs::create_dir(&target).unwrap();
                let errors=File::create(target.join("stderr.log")).unwrap();
                let script=format!(r#"read initialize
printf '%s\n' '{{"id":1,"result":{{}}}}'
read initialized
read thread
printf '%s\n' '{{"id":2,"result":{{"thread":{{"id":"{native}"}}}}}}'
read turn
printf '%s\n' '{{"id":3,"error":{{"message":"synthetic turn failure"}}}}'
"#);
                let (group,pipes)=transport::spawn(Command::new("sh").args(["-c",&script]),&errors).unwrap();
                let mut client=Transport::new(group,pipes,&target,false).unwrap();
                let mut request=json!({"task":"fixture","ephemeral":ephemeral});
                if project {request["project_binding"]=json!({"id":"p"});}
                let mut status=json!({"id":target.file_name().unwrap().to_str().unwrap(),"status":"working","owner_managed":true});
                let mut held=None;
                let result=turn(&mut client,&request,"/",&[],&[],&target.join("result.txt"),&mut Default::default(),|thread| {
                    held=remember_thread(jobs.path(),&target,&request,&mut status,thread)?;Ok(())
                });
                assert!(result.unwrap_err().to_string().contains("synthetic turn failure"));
                client.close().unwrap();
                let thread=jobs.path().join("threads").join(native);
                if ephemeral {
                    assert!(!target.join("status.json").exists());
                    assert!(!thread.exists());
                } else {
                    assert_eq!(store::read(&target.join("status.json")).unwrap()["codex_session_id"],native);
                    assert_eq!(thread.join("project.json").is_file(),project);
                    assert!(store::lock(&thread.join("runner.lock"),false).is_err());
                }
                assert!(fs::read_to_string(target.join("events.jsonl")).unwrap().contains(native),
                    "raw events remain an independent native-ID recovery path");
                drop(held);
            }
        }
    }
}

fn excerpt(path: &Path, max: u64) -> io::Result<String> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let start = file.metadata()?.len().saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut data = vec![];
    file.take(max).read_to_end(&mut data)?;
    let p = data
        .iter()
        .position(|b| b & 0xc0 != 0x80)
        .unwrap_or(data.len());
    let prefix = if start + p as u64 > 0 {
        format!("[仅显示末尾。完整日志保存在本机 {}]\n", path.display())
    } else {
        String::new()
    };
    Ok(prefix + &String::from_utf8_lossy(&data[p..]))
}

fn diagnostic(message: &str) -> String {
    if message.len() <= 8192 {
        return message.to_owned();
    }
    let end = message.floor_char_boundary(8192);
    format!("{}… [诊断已截断，请读取原生事件和错误日志]", &message[..end])
}

pub fn run(
    target: &Path,
    inherited: bool,
    relay: Option<&Path>,
    resolve: impl Fn() -> io::Result<Command>,
) -> io::Result<()> {
    let _job = if inherited {
        None
    } else {
        Some(store::lock(&target.join("runner.lock"), true)?)
    };
    #[cfg(unix)]
    if inherited {
        // Python keeps the runner lock across exec. Only this supervisor owns it.
        if let Ok(value) = std::env::var("WEVIA_CODEX_RUNNER_FD") {
            let fd: i32 = value.parse().map_err(io::Error::other)?;
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let mut req = store::read(&target.join("request.json"))?;
    let mut status = store::read(&target.join("status.json"))?;
    // A duplicate launch must not replay an already completed mutation.
    if status["status"] != "working" {
        return Ok(());
    }
    let mut prediction = None;
    let result = (|| {
        let jobs = target.parent().ok_or_else(|| error("任务目录无效"))?;
        let _source = if let Some(s) = req["source_thread"].as_str() {
            let dir = jobs.join("threads").join(uuid(s)?);
            fs::create_dir_all(&dir)?;
            Some(store::lock(&dir.join("runner.lock"), false).map_err(|e| {
                if e.kind() == io::ErrorKind::WouldBlock {
                    error("已有派单在使用这段 Codex 会话")
                } else {
                    e
                }
            })?)
        } else {
            None
        };
        // Resolve after acquiring the native thread, at the boundary where
        // this worker will actually start a new turn.
        if status["owner_managed"] == true && req["project_binding"].is_null() {
            if let Some(source) = req["source_thread"].as_str() {
                if let Some(binding) = super::owned::thread_project(jobs,source).map_err(io::Error::other)? {
                    let expected = binding["native_cwd"].as_str().unwrap_or(string(&binding,"path")?);
                    if dunce::canonicalize(expected)? != dunce::canonicalize(string(&req,"cwd")?)? {
                        return Err(error("原主目录的实际路径已变化，请从项目新建会话"));
                    }
                    req["project_mcp_url"] = binding["mcp_url"].clone();
                    status["project_binding"] = binding.clone();
                    req["project_binding"] = binding;
                }
            }
        }
        if req["project_binding"].is_object() {
            let binding = &req["project_binding"];
            let fresh = super::owned::refreshed_project(binding).map_err(|e| error(e.to_string()))?;
            req["project_roots"] = project_roots(&fresh)?;
            req["project_context"] = fresh;
            store::save(&target.join("request.json"), &req)?;
        }
        status["stage"] = "执行中".into();
        store_status(target, &mut status)?;
        cancelled(target)?;
        let mut errors = File::create(target.join("stderr.log"))?;
        let mut images: Vec<_> = req["images"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| error("无效的图片路径"))
            })
            .collect::<io::Result<_>>()?;
        let remote = req["execution_device"].is_object();
        let relay_command = |operation: &str| -> io::Result<Command> {
            let mut command = Command::new(relay.ok_or_else(|| error("未找到接单节点 CLI"))?);
            command
                .arg("codex-relay")
                .arg(string(&req["execution_device"], "id")?)
                .arg(string(&req["execution_device"], "account")?)
                .arg(operation);
            Ok(command)
        };
        let mut workspace = string(&req, "workspace")?.to_owned();
        let mut cwd = string(&req, "cwd")?.to_owned();
        let cli_cwd;
        let mut roots = Vec::new();
        let (group, pipes) = if remote {
            let (group, pipes) = transport::spawn(&mut relay_command("serve")?, &errors)?;
            let (pipes, mut paths) = handshake(pipes, &req, &images, target).map_err(|e| {
                if e.kind() == io::ErrorKind::Interrupted {
                    return e;
                }
                match excerpt(&target.join("stderr.log"), 4096) {
                    Ok(detail) if !detail.trim().is_empty() => error(detail.trim()),
                    _ => e,
                }
            })?;
            let mut tail = paths.drain(..);
            workspace = tail.next().unwrap();
            cwd = tail.next().unwrap();
            cli_cwd = cwd.clone();
            images = tail.collect();
            (group, pipes)
        } else {
            let root = dunce::canonicalize(&workspace)?;
            cwd = inside(&root, &cwd, false)?;
            images = images
                .iter()
                .map(|p| inside(&root, p, true))
                .collect::<io::Result<_>>()?;
            if let Some(head) = req["expect_head"].as_str() {
                if !(7..=64).contains(&head.len())
                    || !head.bytes().all(|b| b.is_ascii_hexdigit())
                    || !git(&root, &["rev-parse", "--verify", "HEAD"])?
                        .starts_with(&head.to_ascii_lowercase())
                {
                    return Err(error("本机 HEAD 与指定版本不一致"));
                }
            }
            if req["skip_git_repo_check"] != true
                && git(Path::new(&cwd), &["rev-parse", "--is-inside-work-tree"])? != "true"
            {
                return Err(error("当前目录不在 Git 工作树内"));
            }
            let mut cmd = resolve()?;
            cli_cwd = cli_path(&cmd, &cwd)?;
            roots.push(cli_cwd.clone());
            // Compare on the execution filesystem before translating paths for
            // a Windows App Server in WSL. cwd already came through inside().
            let mut seen = std::collections::HashSet::from([Path::new(&cwd).to_owned()]);
            for dir in req["project_context"]["directories"].as_array().into_iter().flatten() {
                if dir["access"] == "local" && dir["native_available"] == true {
                    let registered = string(dir, "path")?;
                    let resolved = req["project_roots"][string(dir, "id")?]["resolved"]
                        .as_str().map(std::path::PathBuf::from)
                        .or_else(|| dunce::canonicalize(registered).ok())
                        .unwrap_or_else(|| Path::new(registered).to_owned());
                    if seen.insert(resolved) {
                        roots.push(cli_path(&cmd, registered)?);
                    }
                }
            }
            images = images
                .iter()
                .map(|s| cli_path(&cmd, s))
                .collect::<io::Result<_>>()?;
            cmd.current_dir(&cwd).args([
                "app-server",
                "--stdio",
                "--enable",
                "default_mode_request_user_input",
            ]);
            if let Some(url) = req["project_mcp_url"].as_str() {
                cmd.arg("-c").arg(format!("mcp_servers.wevia={{url={}}}", json!(url)));
            }
            cancelled(target)?;
            transport::spawn(&mut cmd, &errors)?
        };
        if roots.len() > 1 {
            roots[1..].sort();
        }
        if roots.is_empty() {
            roots.push(cli_cwd.clone());
        }
        let mut client = Transport::new(group, pipes, target, req["write"] == true)?;
        let mut archive = std::collections::BTreeSet::new();
        let mut new_thread_lock = None;
        let result = turn(
            &mut client,
            &req,
            &cli_cwd,
            &roots,
            &images,
            &target.join("result.txt"),
            &mut archive,
            |thread| {
                new_thread_lock = remember_thread(jobs, target, &req, &mut status, thread)?;
                Ok(())
            },
        );
        let closed = match &result {
            Ok((0, native)) if req["prompt_suggestions"] == true && req["keep_thread"] == true
                && req["ephemeral"] != true && req.get("review").is_none()
                && req.get("output_schema").is_none() && archive.is_empty() => {
                let thread = string(native, "codex_session_id")?;
                let turn = string(native, "turn_id")?;
                let dir = jobs.join("threads").join(thread);
                let marker = json!({"turn_id":turn,"pending":true});
                if store::save(&dir.join("prediction.json"), &marker).is_ok() {
                    prediction = Some((client,dir,thread.to_owned(),turn.to_owned()));
                    Ok(())
                } else { client.close() }
            }
            _ => client.close(),
        };
        let mut warnings = vec![];
        for id in archive {
            let result = (|| {
                if remote {
                    let mut data = vec![];
                    field(&mut data, &id)?;
                    capture(relay_command("archive")?, 20, Some(&data))
                } else {
                    let mut cmd = resolve()?;
                    cmd.args(["archive", &id]);
                    capture(cmd, 12, None)
                }
            })();
            if let Err(e) = result {
                let msg = format!("委派会话 {id} 未归档：{e}");
                writeln!(errors, "{msg}")?;
                warnings.push(msg);
            }
        }
        let (code, mut native) = result?;
        closed?;
        if !warnings.is_empty() {
            native["archive_warnings"] = json!(warnings);
        }
        if req["ephemeral"] != true {
            status["codex_session_id"] = native["codex_session_id"].clone();
        }
        // Owned execution has resolved the workspace on this account.
        // Preserve the paths for subsequent native resume/fork.
        if remote || status["owner_managed"] == true {
            status["worktree"] = workspace.clone().into();
            status["cwd"] = cwd.clone().into();
        }
        let mut summary = json!({"task_id":status["id"],"project":req["project"],"exit_code":code,
            "worktree":workspace,"cwd":cwd,"resumable":status.get("codex_session_id").is_some()});
        copy_fields(&req, &mut summary, &NATIVE);
        copy_fields(&req, &mut summary, &["execution_device"]);
        copy_fields(
            &native,
            &mut summary,
            &[
                "codex_session_id",
                "usage",
                "thread_usage",
                "archive_warnings",
            ],
        );
        let mut content = vec![json!({"type":"text","text":summary.to_string()})];
        let mut messages = vec![excerpt(&target.join("result.txt"), 65_536)?];
        if code != 0 {
            messages.push(diagnostic(native["error"].as_str().unwrap_or("")));
            messages.push(excerpt(&target.join("stderr.log"), 8192)?);
        }
        content.extend(
            messages
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| json!({"type":"text","text":s})),
        );
        status["status"] = "completed".into();
        status["result"] = json!({"resultType":"complete","isError":code!=0,"content":content});
        Ok(())
    })();
    if let Err(e) = result {
        if e.kind() == io::ErrorKind::Interrupted {
            status["status"] = "cancelled".into();
        } else {
            status["status"] = "failed".into();
            status["error"] = diagnostic(&format!("Codex 执行失败：{e}")).into();
        }
    }
    status["stage"] = "结束".into();
    store_status(target, &mut status)?;
    // Both thread leases have been released. Never hold up the task receipt
    // or the next submission while waiting for this optional notification.
    if let Some((mut client,dir,thread,turn)) = prediction {
        let text = client.prediction(&thread, &turn);
        let path = dir.join("prediction.json");
        if let Ok(_lock) = store::lock(&dir.join("prediction.lock"), true) {
            if store::read(&path).is_ok_and(|p| p["turn_id"] == turn && p["pending"] == true) {
                if let Some(text) = text {
                    let _ = store::save(&path, &json!({"turn_id":turn,"text":text}));
                } else {
                    let _ = store::remove(&path);
                }
            }
        }
        let _ = client.close();
    }
    Ok(())
}
