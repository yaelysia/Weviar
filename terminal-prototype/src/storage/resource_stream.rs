//! Loopback-only, grant-authenticated data stream carried by OpenSSH
//! direct-tcpip. In particular, Windows never sends a long-lived binary
//! protocol through sshd's exec stdin implementation.
use anyhow::{ensure,Context,Result};
use std::{io::{self,Read,Write},net::{Ipv4Addr,TcpListener,TcpStream,Shutdown},
    path::Path,process::{Command,Stdio},sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}},
    thread,time::Duration};

const SESSIONS:usize=64;

pub(super) struct Server{
    port:u16,
    stop:Arc<AtomicBool>,
    accept:Option<thread::JoinHandle<()>>,
}
impl Server{
    pub(super) fn start(state:&Path)->Result<Self>{
        let listener=TcpListener::bind((Ipv4Addr::LOCALHOST,0))?;
        let port=listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let stop=Arc::new(AtomicBool::new(false));
        let closed=Arc::clone(&stop);
        let state=state.to_owned();
        let accept=thread::Builder::new().name("storage-stream".into()).spawn(move||{
            let active=Arc::new(AtomicUsize::new(0));
            while !closed.load(Ordering::Acquire){
                match listener.accept(){
                    Ok((socket,_))=>{
                        if active.fetch_add(1,Ordering::AcqRel)>=SESSIONS{
                            active.fetch_sub(1,Ordering::AcqRel);
                            continue;
                        }
                        let active=Arc::clone(&active);
                        let closed=Arc::clone(&closed);
                        let state=state.clone();
                        thread::spawn(move||{
                            struct Slot(Arc<AtomicUsize>);
                            impl Drop for Slot{fn drop(&mut self){self.0.fetch_sub(1,Ordering::AcqRel);}}
                            let _slot=Slot(active);
                            let _=receive(&state,socket,&closed);
                        });
                    }
                    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>thread::sleep(Duration::from_millis(20)),
                    Err(_)=>break,
                }
            }
        })?;
        Ok(Self{port,stop,accept:Some(accept)})
    }
    pub(super) fn port(&self)->u16{self.port}
}
impl Drop for Server{
    fn drop(&mut self){
        self.stop.store(true,Ordering::Release);
        if let Some(accept)=self.accept.take(){let _=accept.join();}
    }
}

fn receive(state:&Path,mut socket:TcpStream,stop:&AtomicBool)->Result<()>{
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    // The random grant ID is sent only over authenticated management and
    // SSH. No state path, command, local port or file path is accepted here.
    let mut frame=[0u8;33];
    socket.read_exact(&mut frame)?;
    let id=std::str::from_utf8(&frame[..32])?;
    ensure!(super::dispatch_receipt::valid_id(id)&&matches!(frame[32],b'S'|b'A'),"资源数据会话凭证无效。");
    ensure!(!stop.load(Ordering::Acquire),"节点正在退出。");
    socket.set_read_timeout(None)?;
    socket.set_nodelay(true)?;
    // The grant is checked again under Table's lock before launching any
    // actual server process. A retired/released ID can never open a stream.
    let result=super::reservation::serve_socket(state,id,frame[32],socket.try_clone()?,stop);
    let _=socket.shutdown(Shutdown::Both);
    result
}

fn ssh_args(ssh:&[String],port:u16)->Result<Vec<String>>{
    ensure!(port!=0&&ssh.len()>=2,"受管数据连接参数无效。");
    let mut args=ssh.to_vec();
    let target=args.pop().context("缺少 SSH 目标。")?;
    args.extend(["-W".into(),format!("127.0.0.1:{port}"),target]);
    Ok(args)
}

pub(super) fn client(ssh:&[String],port:u16,id:&str,mode:u8)->Result<()>{
    ensure!(super::dispatch_receipt::valid_id(id)&&matches!(mode,b'S'|b'A'),"资源数据会话凭证无效。");
    let args=ssh_args(ssh,port)?;
    let (program,args)=args.split_first().context("缺少 SSH 程序。")?;
    let mut command=Command::new(program);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    let mut child=crate::agent::transport::ChildGroup::spawn(&mut command)?;
    let mut input=child.inner().stdin.take().context("SSH 数据连接缺少输入。")?;
    input.write_all(id.as_bytes())?;
    input.write_all(&[mode])?;
    input.flush()?;
    thread::spawn(move||{let _=io::copy(&mut io::stdin().lock(),&mut input);});
    loop{
        if let Some(status)=child.wait_for(Duration::from_secs(1))?{
            ensure!(status.success(),"受管 SSH 数据连接失败。");
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn stream_uses_ssh_direct_tcpip_not_remote_exec()->Result<()>{
        let ssh=["ssh","-F","pinned.conf","-T","peer"].map(str::to_owned);
        assert_eq!(ssh_args(&ssh,12345)?,["ssh","-F","pinned.conf","-T","-W","127.0.0.1:12345","peer"]);
        assert!(ssh_args(&ssh,0).is_err());
        Ok(())
    }
    #[test]
    fn listener_is_loopback_and_rejects_unregistered_grants()->Result<()>{
        let tmp=tempfile::tempdir()?;
        let server=Server::start(tmp.path())?;
        let mut socket=TcpStream::connect((Ipv4Addr::LOCALHOST,server.port()))?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        socket.write_all(format!("{}S","0".repeat(32)).as_bytes())?;
        assert_eq!(socket.read(&mut [0u8;1])?,0);
        assert!(!tmp.path().join("storage-reservations").join("0".repeat(32)).exists());
        Ok(())
    }
}
