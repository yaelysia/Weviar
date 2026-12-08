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
    if op=="agent-new" {
        let args=object(stream)?;
        let mut command=shell();
        let cwd = match args.get("cwd").filter(|value| !value.is_null()) {
            Some(value) => value.as_str().map(Path::new).filter(|p| p.is_absolute() && p.is_dir())
                .ok_or_else(|| error("Invalid working directory"))?.to_owned(),
            None => std::env::home_dir().ok_or_else(|| error("Account home directory unavailable"))?,
        };
        command.cwd(cwd);
        let session=Session::start(command,size(&args)?).map_err(|e|error(&e.to_string()))?;
        let id=nonce::<8>()?;
        let pid=session.process_id().unwrap_or(0);
        entries.lock().unwrap().insert(id.clone(),Arc::new(Entry{
            session:Mutex::new(session),pid,viewer:Mutex::new(None),agent_input:Mutex::new(None),
        }));
        return Ok(json!({"id":id,"pid":pid,"attached":false}).to_string());
    }
    if !valid_id(id) {return Err(error("Invalid terminal session ID"));}
    let entry=entries.lock().unwrap().get(id).cloned().ok_or_else(||error("Session already ended"))?;
    let result=match op {
        "agent-read"=>{
            let mut attachment=entry.session.lock().unwrap().attach();
            let frame=attachment.next_frame(Duration::ZERO).ok_or_else(||error("No terminal frame"))?;
            let (rows,cols)=frame.screen.size();
            let (row,col)=frame.screen.cursor_position();
            json!({"id":id,"revision":frame.revision,"text":frame.screen.contents(),"rows":rows,"cols":cols,
                "cursor":{"row":row,"col":col},"output_closed":frame.output_closed,"output_error":frame.output_error,
                "attached":entry.viewer.lock().unwrap().is_some()})
        }
        "agent-write"=>{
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
        "agent-resize"=>{
            let args=object(stream)?;
            entry.session.lock().unwrap().resize(size(&args)?).map_err(|e|error(&e.to_string()))?;
            json!({"id":id,"accepted":true,"rows":args["rows"],"cols":args["cols"]})
        }
        _=>return Err(error("Unknown terminal agent operation")),
    };
    Ok(result.to_string())
}
