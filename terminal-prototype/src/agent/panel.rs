//! Desktop-only projections. Keep raw CLI envelopes, credentials and reasoning local.
use super::worker;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs, io::{Read, Seek, SeekFrom}, path::Path};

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
            let files:Vec<_> = if repo {
                git(&["ls-files","--cached","--others","--exclude-standard","-z","--","."])?
                    .split_terminator('\0').take(1500).map(str::to_owned).collect()
            } else {
                fs::read_dir(path)?.flatten().filter(|f|f.file_type().is_ok_and(|t|t.is_file()))
                    .take(500).filter_map(|f|f.file_name().into_string().ok()).collect()
            };
            Ok(json!({"files":files}))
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
            let status=git(&["status","--porcelain=v1","--ignore-submodules","--","."])?;
            let trees=git(&["worktree","list","--porcelain","-z"]).unwrap_or_default();
            let roots:Vec<_>=trees.split('\0').filter_map(|s|s.strip_prefix("worktree ")).take(50).collect();
            Ok(json!({"git":true,"branch":branch,"status":status,"worktrees":roots}))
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
                    Some("agentMessage")=>{
                        if let Some(text)=item["text"].as_str(){ partial=text.to_owned(); }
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
    Ok(json!({"partial":partial.chars().take(24000).collect::<String>(),"tools":tools,"context":context}))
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
    let diff=view("diff");
    let text=diff["diff"].as_str().unwrap();
    assert!(text.contains("-original") && text.contains("+changed"));
    assert_eq!(worker::git(path,&["diff","--cached","--name-only"]).unwrap(),"");
    assert!(workspace(&json!({"workspace":path,"view":"commit"})).is_err());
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
