//! Structured PTY operations use the same Session and display as interactive
//! attach. A snapshot does not replace the current viewer. Inputs are bounded
//! and queued without holding the session registry under PTY backpressure.
use super::{error, nonce, read_bounded_frame, shell, valid_id, Entry, Registry, Size, Session};
use serde_json::{json,Value};
use std::{io::{self,Write},net::TcpStream,path::Path,sync::{Arc,Mutex,mpsc},thread,time::Duration};

fn size(v:&Value)->io::Result<Size> {
    let rows=v["rows"].as_u64().filter(|n|(1..=300).contains(n)).ok_or_else(||error("Invalid rows"))?;
    let cols=v["cols"].as_u64().filter(|n|(1..=500).contains(n)).ok_or_else(||error("Invalid columns"))?;
    Ok(Size::new(rows as u16,cols as u16).unwrap())
}
fn object(stream:&mut TcpStream)->io::Result<Value> {
    serde_json::from_slice(&read_bounded_frame(stream,65536)?).map_err(io::Error::other)
}
pub(super) fn handle(op:&str,id:&str,stream:&mut TcpStream,entries:&Registry)->io::Result<String> {
    if op == "cc-open" {
        if !valid_id(id) { return Err(error("Invalid Claude session key")); }
        let args = object(stream)?;
        let cwd = Path::new(args["cwd"].as_str().unwrap_or(""));
        let program = Path::new(args["program"].as_str().unwrap_or(""));
        if !cwd.is_absolute() || !cwd.is_dir() || !program.is_absolute() || !program.is_file() {
            return Err(error("Invalid Claude executable or working directory"));
        }
        let mut registry = entries.lock().unwrap();
        for (key, entry) in registry.iter() {
            if entry.claude_key.as_deref() == Some(id) && entry.session.lock().unwrap().try_wait()?.is_none() {
                return Ok(json!({"id":key,"pid":entry.pid}).to_string());
            }
        }
        let mut cmd = portable_pty::CommandBuilder::new(program);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("CLAUDE_CODE_FORCE_SESSION_PERSISTENCE", "1");
        for arg in args["argv"].as_array().ok_or_else(||error("Missing Claude arguments"))? {
            cmd.arg(arg.as_str().ok_or_else(||error("Invalid Claude argument"))?);
        }
        let session = Session::start(cmd, size(&args)?).map_err(|err|error(&err.to_string()))?;
        let key = nonce::<8>()?;
        let pid = session.process_id().unwrap_or(0);
        registry.insert(key.clone(),Arc::new(Entry {
            session:Mutex::new(session),pid,claude_key:Some(id.to_owned()),wsl_distribution:None,
            viewer:Mutex::new(None),agent_input:Mutex::new(None),
        }));
        return Ok(json!({"id":key,"pid":pid}).to_string());
    }
    if matches!(op, "agent-new" | "agent-new-wsl") {
        let args=object(stream)?;
        let cwd = match args.get("cwd").filter(|value| !value.is_null()) {
            Some(value) => Some(value.as_str().map(Path::new).filter(|p| {
                (op=="agent-new-wsl" && p.to_str().is_some_and(|s| s.starts_with('/')))
                    || (p.is_absolute() && p.is_dir())
            })
                .ok_or_else(|| error("Invalid working directory"))?),
            None => None,
        };
        let size = size(&args)?;
        let distribution = if op == "agent-new-wsl" {
            Some(args["wsl_distribution"].as_str().ok_or_else(|| error("Missing WSL distribution"))?)
        } else { None };
        let command = if let Some(name) = distribution {
            let (program, args) = workbench_terminal_prototype::terminal_shell::wsl_launch(name, cwd)?;
            let mut command = portable_pty::CommandBuilder::new(program);
            command.args(args);
            command.env("TERM", "xterm-256color");
            command
        } else {
            let mut command = shell();
            let cwd = cwd.map(Path::to_owned).or_else(std::env::home_dir)
                .ok_or_else(|| error("Account home directory unavailable"))?;
            command.cwd(cwd);
            command
        };
        let session=Session::start(command,size).map_err(|e|error(&e.to_string()))?;
        let id=nonce::<8>()?;
        let pid=session.process_id().unwrap_or(0);
        entries.lock().unwrap().insert(id.clone(),Arc::new(Entry{
            session:Mutex::new(session),pid,claude_key:None,wsl_distribution:distribution.map(str::to_owned),viewer:Mutex::new(None),agent_input:Mutex::new(None),
        }));
        let mut receipt = json!({"id":id,"pid":pid,"attached":false});
        if let Some(name) = distribution { receipt["wsl_distribution"] = json!(name); }
        return Ok(receipt.to_string());
    }
    if !valid_id(id) {return Err(error("Invalid terminal session ID"));}
    let entry=entries.lock().unwrap().get(id).cloned();
    if entry.is_none() && matches!(op, "cc-screen" | "cc-stop") {
        // Read the second frame before closing, even if the PTY was reaped
        // while the dashboard was disconnected.
        if op == "cc-screen" {
            object(stream)?;
        }
        return Ok(json!({"ended":true}).to_string());
    }
    let entry=entry.ok_or_else(||error("Session already ended"))?;
    if op.starts_with("cc-") && entry.claude_key.is_none() {return Err(error("Not a Claude terminal"));}
    let result=match op {
        "cc-screen"=>{
            let args=object(stream)?;
            let mut attachment=entry.session.lock().unwrap().attach();
            let frame=attachment.next_frame(Duration::ZERO).ok_or_else(||error("No terminal frame"))?;
            let (rows,cols)=frame.screen.size();
            let screen=(args["revision"].as_u64()!=Some(frame.revision)).then(||frame.screen.state_formatted().to_string());
            json!({"revision":frame.revision,"screen":screen,
                   "rows":rows,"cols":cols,"ended":frame.output_closed})
        }
        "cc-stop"=>{
            // Let Claude flush the transcript and run SessionEnd. Do not kill a
            // process that still needs a native confirmation.
            let mut session=entry.session.lock().unwrap();
            session.write(b"\x03")?;
            thread::sleep(Duration::from_millis(180));
            if session.try_wait()?.is_none() { session.write(b"\x04")?; }
            let until=std::time::Instant::now()+Duration::from_millis(1800);
            while session.try_wait()?.is_none() && std::time::Instant::now()<until {
                thread::sleep(Duration::from_millis(60));
            }
            json!({"ended":session.try_wait()?.is_some()})
        }
        "agent-read"=>{
            let mut attachment=entry.session.lock().unwrap().attach();
            let frame=attachment.next_frame(Duration::ZERO).ok_or_else(||error("No terminal frame"))?;
            let (rows,cols)=frame.screen.size();
            let (row,col)=frame.screen.cursor_position();
            json!({"id":id,"revision":frame.revision,"text":frame.screen.contents(),"rows":rows,"cols":cols,
                "cursor":{"row":row,"col":col},"output_closed":frame.output_closed,"output_error":frame.output_error,
                "attached":entry.viewer.lock().unwrap().is_some()})
        }
        "agent-write" | "cc-write"=>{
            let data=read_bounded_frame(stream,8192)?;
            if data.is_empty(){return Err(error("Empty terminal input"));}
            let mut sender=entry.agent_input.lock().unwrap();
            if sender.is_none() {
                let writer=entry.session.lock().unwrap().input_writer();
                let (tx,rx)=mpsc::sync_channel::<Vec<u8>>(8);
                let weak=Arc::downgrade(&entry);
                thread::Builder::new().name("agent-terminal-input".into()).spawn(move||{
                    while let Ok(data)=rx.recv() {
                        if weak.strong_count()==0 {break;}
                        let Ok(mut out)=writer.lock() else {break;};
                        if out.write_all(&data).and_then(|_|out.flush()).is_err(){break;}
                    }
                })?;
                *sender=Some(tx);
            }
            let bytes=data.len();
            match sender.as_ref().unwrap().try_send(data) {
                Ok(())=>json!({"id":id,"accepted":true,"queued_bytes":bytes}),
                Err(mpsc::TrySendError::Full(_))=>return Err(error("Terminal input queue is full")),
                Err(mpsc::TrySendError::Disconnected(_))=>return Err(error("Terminal input is closed")),
            }
        }
        "agent-resize" | "cc-size"=>{
            let args=object(stream)?;
            entry.session.lock().unwrap().resize(size(&args)?).map_err(|e|error(&e.to_string()))?;
            json!({"id":id,"accepted":true,"rows":args["rows"],"cols":args["cols"]})
        }
        _=>return Err(error("Unknown terminal agent operation")),
    };
    Ok(result.to_string())
}
