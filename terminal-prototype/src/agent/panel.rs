//! Desktop-only projections. Keep raw CLI envelopes, credentials and reasoning local.
use super::worker;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs, io::{BufRead, Read, Seek, SeekFrom}, path::Path};

pub(crate) fn workspace(params: &Value) -> Result<Value> {
    let path = Path::new(params["workspace"].as_str().context("缺少工作目录")?);
    ensure!(path.is_absolute() && path.is_dir(), "工作目录不可用");
    let git = |args:&[&str]| {
        let mut flags=vec!["-c","core.fsmonitor=false","-c","color.ui=false","-c","core.quotePath=false"];
        flags.extend_from_slice(args);
        worker::git(path, &flags)
    };
    let repo = git(&["rev-parse","--is-inside-work-tree"]).is_ok_and(|v|v=="true");
    match params["view"].as_str() {
        Some("files") => {
            let query = params["query"].as_str().unwrap_or_default().to_lowercase();
            let offset = params["offset"].as_u64().unwrap_or_default();
            let mut skip = offset;
            let mut files = Vec::new();
            let mut bytes = 0;
            let mut more = false;
            let mut select = |name: String| {
                if !query.is_empty() && !name.to_lowercase().contains(&query) { return true; }
                if skip > 0 { skip -= 1; return true; }
                bytes += name.len();
                if files.len() == 80 || (!files.is_empty() && bytes > 128 * 1024) {
                    more = true;
                    return false;
                }
                files.push(name);
                true
            };
            if repo {
                let records = worker::git_output(path,&["ls-files","--cached","--others","--exclude-standard","-z","--","."])?;
                for record in records.split(0) {
                    if !select(String::from_utf8(record?)?) { break; }
                }
            } else {
                for entry in fs::read_dir(path)? {
                    let entry = entry?;
                    if entry.file_type()?.is_file() && !select(entry.file_name().into_string()
                        .map_err(|_| anyhow::anyhow!("文件路径不是 UTF-8"))?) { break; }
                }
            }
            let next = more.then_some(offset.saturating_add(files.len() as u64));
            Ok(json!({"files":files,"next":next,"limited":more,"paged":true}))
        }
        Some("diff") => {
            ensure!(repo,"当前目录不在 Git 工作树中");
            let mut args=vec!["diff","--no-ext-diff","--no-textconv","--ignore-submodules","--no-color"];
            if git(&["rev-parse","--verify","HEAD"]).is_ok() {args.push("HEAD");}
            args.extend(["--","."]);
            let diff=git(&args)?;
            Ok(json!({"diff":diff,"limited":diff.len()>=65000}))
        }
        Some("summary") => {
            if !repo {return Ok(json!({"git":false}));}
            let branch=git(&["branch","--show-current"])?;
            let mut records = worker::git_output(path,&["status","--porcelain=v1","-z","--ignore-submodules","--","."])?.split(0);
            let mut entries = Vec::new();
            let mut bytes = 0;
            let mut limited = false;
            while let Some(record) = records.next() {
                let record = String::from_utf8(record?)?;
                ensure!(record.len() >= 4, "无效的 Git 文件状态");
                // -z lists the destination first, followed by the old name for renames/copies.
                if record.as_bytes()[..2].iter().any(|b| matches!(*b, b'R' | b'C')) {
                    records.next().context("缺少文件原名")??;
                }
                bytes += record.len();
                if bytes > 128 * 1024 { limited = true; break; }
                entries.push(record);
            }
            let status = entries.join("\n");
            let trees=git(&["worktree","list","--porcelain","-z"]).unwrap_or_default();
            let roots:Vec<_>=trees.split('\0').filter_map(|s|s.strip_prefix("worktree ")).take(50).collect();
            Ok(json!({"git":true,"branch":branch,"status":status,"entries":entries,"limited":limited,"worktrees":roots}))
        }
        _ => anyhow::bail!("未知工作区视图"),
    }
}

fn clip(value:&Value, max:usize) -> String {
    value.as_str().unwrap_or_default().chars().take(max).collect()
}

pub(super) fn progress(dir:&Path, thread:&str) -> Result<Value> {
    let mut file=match fs::File::open(dir.join("events.jsonl")) {
        Ok(file)=>file,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(json!({})),
        Err(e)=>return Err(e.into()),
    };
    let start=file.metadata()?.len().saturating_sub(512*1024);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes=Vec::new();
    file.take(512*1024).read_to_end(&mut bytes)?;
    let mut partial=String::new();
    let mut tools=Vec::new();
    let mut context=Value::Null;
    let mut item_id=None;
    for line in bytes.split(|b|*b==b'\n').skip(usize::from(start>0)) {
        let Ok(event)=serde_json::from_slice::<Value>(line) else { continue };
        let p=&event["params"];
        if p["threadId"]!=thread || event.get("id").is_some() {continue;}
        let item=&p["item"];
        match event["method"].as_str() {
            Some("turn/started") => { partial.clear(); item_id=None; }
            Some("item/agentMessage/delta") => {
                if item_id.as_ref()!=Some(&p["itemId"]) { partial.clear();item_id=Some(p["itemId"].clone()); }
                partial.push_str(p["delta"].as_str().unwrap_or_default());
            }
            Some("thread/tokenUsage/updated") => {
                let usage=&p["tokenUsage"];
                context=json!({"totalTokens":usage["last"]["inputTokens"].as_u64(),
                    "maxTokens":usage["modelContextWindow"].as_u64()});
            }
            Some("item/started"|"item/completed") => {
                let name=match item["type"].as_str(){
                    Some("commandExecution")=>"命令",
                    Some("fileChange")=>"文件变更",
                    Some("mcpToolCall")=>"MCP",
                    Some("webSearch")=>"搜索",
                    Some("userMessage")=>{
                        // A steer starts a new input in the same turn. The previous
                        // assistant message belongs before this input, never after it.
                        partial.clear();
                        item_id=None;
                        continue
                    }
                    Some("agentMessage")=>{
                        item_id=Some(item["id"].clone());
                        partial=super::live::display_text(item);
                        continue
                    }
                    _=>continue,
                };
                let id=clip(&item["id"],128);
                let hint=match name {
                    "命令"=>clip(&item["command"],512),
                    "文件变更"=>clip(&item["changes"][0]["path"],512),
                    "MCP"=>clip(&item["tool"],128),
                    _=>String::new(),
                };
                tools.retain(|v:&Value|v["id"]!=id);
                tools.push(json!({"id":id,"name":name,"detail":hint,"status":clip(&item["status"],40)}));
                if tools.len()>24 {tools.remove(0);}
            }
            _=>{}
        }
    }
    let partial_id=item_id.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty() && s.len()<=128);
    Ok(json!({"partial":partial.chars().take(24000).collect::<String>(),"partial_id":partial_id,"tools":tools,"context":context}))
}

#[test]
fn panel_progress_workspace_reads_real_git_without_staging_changes(){
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path();
    worker::git(path,&["init","-q"]).unwrap();
    let file=path.join("demo.txt");
    fs::write(&file,"original\n").unwrap();
    worker::git(path,&["add","demo.txt"]).unwrap();
    worker::git(path,&["-c","user.name=Fixture","-c","user.email=test@example.invalid","-c","commit.gpgsign=false",
        "commit","-qm","initial"]).unwrap();
    fs::write(&file,"changed\n").unwrap();
    let view=|name:&str|workspace(&json!({"workspace":path,"view":name})).unwrap();
    assert_eq!(view("files")["files"],json!(["demo.txt"]));
    assert_eq!(view("summary")["git"],true);
    assert_eq!(view("summary")["entries"],json!([" M demo.txt"]));
    let diff=view("diff");
    let text=diff["diff"].as_str().unwrap();
    assert!(text.contains("-original") && text.contains("+changed"));
    assert_eq!(worker::git(path,&["diff","--cached","--name-only"]).unwrap(),"");
    assert!(workspace(&json!({"workspace":path,"view":"commit"})).is_err());
}

#[test]
fn same_turn_input_closes_the_previous_stream_before_the_next_answer() {
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("events.jsonl");
    let before=r#"{"method":"item/started","params":{"threadId":"one","item":{"type":"agentMessage","id":"a","text":"question"}}}
{"method":"item/started","params":{"threadId":"one","item":{"type":"userMessage","id":"b"}}}
"#;
    fs::write(&path,before).unwrap();
    assert_eq!(progress(dir.path(),"one").unwrap()["partial"],"");
    fs::write(&path,format!("{before}{}\n",json!({"method":"item/agentMessage/delta","params":{"threadId":"one","itemId":"c","delta":"answer"}}))).unwrap();
    let view=progress(dir.path(),"one").unwrap();
    assert_eq!(view["partial_id"],"c");
    assert_eq!(view["partial"],"answer");
}

#[test]
fn panel_progress_omits_other_threads_and_private_events() {
    let dir=tempfile::tempdir().unwrap();
    fs::write(dir.path().join("events.jsonl"),r#"{"method":"item/agentMessage/delta","params":{"threadId":"other","delta":"private"}}
{"method":"item/reasoning/textDelta","params":{"threadId":"one","delta":"private"}}
{"method":"item/agentMessage/delta","params":{"threadId":"one","delta":"hello"}}
{"method":"item/completed","params":{"threadId":"one","item":{"type":"commandExecution","aggregatedOutput":"private","command":"echo"}}}
{"method":"item/started""#).unwrap();
    let view=progress(dir.path(),"one").unwrap();
    assert_eq!(view["partial"],"hello");
    assert_eq!(view["tools"][0]["detail"],"echo");
    assert!(!view.to_string().contains("private"));
}

#[test]
fn workspace_pages_whole_paths_and_keeps_rename_destinations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    worker::git(path,&["init","-q"]).unwrap();
    fs::write(path.join("old name"),"before").unwrap();
    worker::git(path, &["add","old name"]).unwrap();
    worker::git(path, &["-c","user.name=Fixture","-c","user.email=test@example.invalid","-c","commit.gpgsign=false",
        "commit","-qm","initial"]).unwrap();
    worker::git(path, &["mv","old name","new name"]).unwrap();
    let summary = workspace(&json!({"workspace":path,"view":"summary"})).unwrap();
    assert_eq!(summary["entries"], json!(["R  new name"]));
    let name = |i| format!("{i:04}-{}.txt","test".repeat(22));
    for i in 0..800 { fs::write(path.join(name(i)), "").unwrap(); }
    let page = |query:&str, offset:u64| workspace(&json!({"workspace":path,"view":"files","query":query,"offset":offset})).unwrap();
    assert_eq!(page("0000-",0)["files"],json!([name(0)]));
    assert_eq!(page("0799-",0)["files"],json!([name(799)]));
    assert_eq!(page(".txt",0)["next"],80);
    assert_eq!(page(".txt",80)["files"][0], name(80));
}
