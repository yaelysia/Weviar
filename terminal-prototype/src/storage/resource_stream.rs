//! Loopback-only, grant-authenticated data stream carried by OpenSSH
//! direct-tcpip. In particular, Windows never sends a long-lived binary
//! protocol through sshd's exec stdin implementation.
use anyhow::{ensure,Context,Result};
use std::{io::{self,Read,Write},net::{Ipv4Addr,TcpListener,TcpStream,Shutdown},
    path::Path,process::{Command,Stdio},sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}},
    thread,time::Duration};

const SESSIONS:usize=64;
const AUTH_TIMEOUT:Duration=Duration::from_secs(10);
const CONTEXT:&[u8]=b"Weviar/storage-stream/v2\0";

fn auth_bytes(role:u8,id:&str,mode:u8,client:&[u8;32],server:&[u8;32])->Vec<u8>{
    let mut bytes=Vec::with_capacity(CONTEXT.len()+98);
    bytes.extend_from_slice(CONTEXT);
    bytes.push(role);bytes.extend_from_slice(id.as_bytes());bytes.push(mode);
    bytes.extend_from_slice(client);bytes.extend_from_slice(server);
    bytes
}
fn nonce(bytes:&[u8;32])->Result<()>{
    ensure!(std::str::from_utf8(bytes).is_ok_and(super::dispatch_receipt::valid_id),"数据会话挑战无效。");
    Ok(())
}

pub(super) struct Server{
    port:u16,
    stop:Arc<AtomicBool>,
    accept:Option<thread::JoinHandle<()>>,
}
impl Server{
    pub(super) fn start(state:&Path)->Result<Self>{
        let listener=TcpListener::bind((Ipv4Addr::LOCALHOST,0))?;
        let port=listener.local_addr()?.port();
        let stop=Arc::new(AtomicBool::new(false));
        let closed=Arc::clone(&stop);
        let state=state.to_owned();
        let accept=thread::Builder::new().name("storage-stream".into()).spawn(move||{
            let active=Arc::new(AtomicUsize::new(0));
            while !closed.load(Ordering::Acquire){
                match listener.accept(){
                    Ok((socket,_))=>{
                        // Drop wakes the blocking accept without admitting a
                        // new session after shutdown.
                        if closed.load(Ordering::Acquire) {break;}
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
                            if let Err(e)=receive(&state,socket,&closed){
                                // Never print the bearer grant, paths, or
                                // command line; retain enough diagnostics to
                                // distinguish admission from relay failures.
                                eprintln!("Storage data stream: {e:#}");
                            }
                        });
                    }
                    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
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
        // The listener is loopback-only. A local wakeup replaces periodic
        // polling; if the backlog is full, a queued connection already wakes it.
        let _ = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST,self.port).into(),Duration::from_secs(1));
        if let Some(accept)=self.accept.take(){let _=accept.join();}
    }
}

fn receive(state:&Path,mut socket:TcpStream,stop:&AtomicBool)->Result<()>{
    // Accepted sockets can inherit the listener's nonblocking mode on macOS.
    // Authentication and the stream pumps use blocking I/O with explicit deadlines.
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(AUTH_TIMEOUT))?;
    socket.set_write_timeout(Some(AUTH_TIMEOUT))?;
    socket.set_nodelay(true)?;
    // Grant IDs may be visible in process arguments. Require a fresh
    // proof of possession of the *specific* member's existing signing key
    // before starting a process as the node account.
    let mut frame=[0u8;65];
    socket.read_exact(&mut frame)?;
    let id=std::str::from_utf8(&frame[..32])?;
    let mode=frame[32];
    let client:[u8;32]=frame[33..].try_into().unwrap();
    ensure!(super::dispatch_receipt::valid_id(id)&&matches!(mode,b'S'|b'A'),"资源数据会话凭证无效。");
    nonce(&client)?;
    ensure!(!stop.load(Ordering::Acquire),"节点正在退出。");
    let (owner,executor)=super::reservation::Table::open(state)?.stream_members(state,id,mode)?;
    let server:[u8;32]=super::rclone::token()?.into_bytes().try_into().unwrap();
    let response=crate::node::mesh::sign(state,&auth_bytes(b'S',id,mode,&client,&server))?;
    socket.write_all(&server)?;
    socket.write_all(response.as_bytes())?;
    let mut signature=[0u8;88];
    socket.read_exact(&mut signature)?;
    crate::node::mesh::verify(&executor.member,&auth_bytes(b'C',id,mode,&client,&server),std::str::from_utf8(&signature)?)?;
    // Recheck after the I/O: the grant may have been cancelled or retired
    // during authentication. No data process has been started yet.
    let current=super::reservation::Table::open(state)?.stream_members(state,id,mode)?;
    ensure!(current==(owner,executor)&&!stop.load(Ordering::Acquire),"数据会话所属成员已变化。");
    socket.write_all(b"OK")?;
    socket.set_read_timeout(None)?;
    socket.set_write_timeout(None)?;
    // The grant is checked again under Table's lock before launching any
    // actual server process. A retired/released ID can never open a stream.
    let result=super::reservation::serve_socket(state,id,mode,socket.try_clone()?,stop);
    let _=socket.shutdown(Shutdown::Both);
    result
}

// Do not use line-buffered stdout without flushing short protocol frames,
// or depend on platform-specific io::copy fast paths for interactive pipes.
pub(super) fn pump(input:&mut impl Read,output:&mut impl Write)->io::Result<u64>{
    let mut total=0;
    let mut bytes=[0u8;32*1024];
    loop{
        let n=match input.read(&mut bytes){
            Ok(0)=>return Ok(total),
            Ok(n)=>n,
            Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
            Err(e)=>return Err(e),
        };
        output.write_all(&bytes[..n])?;
        output.flush()?;
        total+=n as u64;
    }
}

fn ssh_args(ssh:&[String],port:u16)->Result<Vec<String>>{
    ensure!(port!=0&&ssh.len()>=2,"受管数据连接参数无效。");
    let mut args=ssh.to_vec();
    let target=args.pop().context("缺少 SSH 目标。")?;
    args.extend(["-W".into(),format!("127.0.0.1:{port}"),target]);
    Ok(args)
}

fn authenticate(input:&mut impl Write,output:&mut impl Read,state:&Path,owner:&str,id:&str,mode:u8)->Result<()>{
    let client:[u8;32]=super::rclone::token()?.into_bytes().try_into().unwrap();
    input.write_all(id.as_bytes())?;
    input.write_all(&[mode])?;
    input.write_all(&client)?;
    input.flush()?;
    let mut server=[0u8;32];
    let mut signature=[0u8;88];
    output.read_exact(&mut server).context("未收到资源所属端挑战。")?;
    nonce(&server)?;
    output.read_exact(&mut signature)?;
    crate::node::mesh::verify(owner,&auth_bytes(b'S',id,mode,&client,&server),std::str::from_utf8(&signature)?)?;
    let signature=crate::node::mesh::sign(state,&auth_bytes(b'C',id,mode,&client,&server))?;
    input.write_all(signature.as_bytes())?;
    input.flush()?;
    let mut ack=[0u8;2];
    output.read_exact(&mut ack)?;
    ensure!(&ack==b"OK","资源所属端未确认成员身份。");
    Ok(())
}

pub(super) fn client(ssh:&[String],port:u16,id:&str,mode:u8,state:&Path,owner:&str)->Result<()>{
    ensure!(super::dispatch_receipt::valid_id(id)&&matches!(mode,b'S'|b'A'),"资源数据会话凭证无效。");
    let args=ssh_args(ssh,port)?;
    let (program,args)=args.split_first().context("缺少 SSH 程序。")?;
    let mut command=Command::new(program);
    // Do not pass Rclone's stdout/stderr handles to a grandchild. Rclone
    // may kill its external SSH adapter without waiting for descendants;
    // inherited output handles then keep its readers open indefinitely.
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child=crate::agent::transport::ChildGroup::spawn(&mut command)?;
    let mut input=child.inner().stdin.take().context("SSH 数据连接缺少输入。")?;
    let mut output=child.inner().stdout.take().context("SSH 数据连接缺少输出。")?;
    let mut errors=child.inner().stderr.take().context("SSH 数据连接缺少错误输出。")?;
    thread::spawn(move||{let _=pump(&mut errors,&mut io::stderr().lock());});
    // Keep a bounded authentication wait without a lifetime limit on the
    // actual transfer. The SSH process is killed by its group on timeout.
    let state=state.to_owned();let owner=owner.to_owned();let id=id.to_owned();
    let (send,recv)=std::sync::mpsc::sync_channel(1);
    thread::spawn(move||{
        let result=authenticate(&mut input,&mut output,&state,&owner,&id,mode);
        let _=send.send(result.map(|_|(input,output)));
    });
    let timeout = Duration::from_secs(crate::node::mesh_gateway::SSH_CONNECT_TIMEOUT_SECS) + AUTH_TIMEOUT;
    let (mut input,mut output)=recv.recv_timeout(timeout)
        .context("受管 SSH 数据会话认证超时。")??;
    let (tx,rx)=std::sync::mpsc::channel::<(bool,io::Result<()>)>();
    let incoming=tx.clone();
    thread::spawn(move||{
        let result=pump(&mut io::stdin().lock(),&mut input);
        drop(input); // SSH channel EOF, even on an input failure.
        // The receiver can finish before the caller closes its input.
        // Do not drop a pending final response because its input pipe closed.
        let result=match result{
            Err(e) if matches!(e.kind(),io::ErrorKind::BrokenPipe|io::ErrorKind::ConnectionReset)=>Ok(0),
            other=>other,
        };
        let _=incoming.send((false,result.map(|_|())));
    });
    // Keep the output pump in a separate thread so EOF on the input side
    // can also bound a stuck SSH channel, without imposing a file-size or
    // transfer-duration limit on a live bidirectional session.
    let outgoing=tx;
    thread::spawn(move||{
        let result=pump(&mut output,&mut io::stdout().lock());
        let _=outgoing.send((true,result.map(|_|())));
    });
    let mut drain=None;
    let mut output_done=false;
    loop{
        match rx.recv_timeout(Duration::from_millis(50)){
            Ok((output,result))=>{
                result?;
                output_done|=output;
                drain.get_or_insert(std::time::Instant::now()+Duration::from_secs(10));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)=>(),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)=>(),
        }
        if let Some(status)=child.wait_for(Duration::ZERO)?{
            // The SSH child may exit before the pump drains the last packet.
            // Only stdout EOF proves that its entire response was delivered.
            let deadline=std::time::Instant::now()+Duration::from_secs(10);
            while !output_done && std::time::Instant::now()<deadline{
                match rx.recv_timeout(Duration::from_millis(50)){
                    Ok((output,result))=>{result?;output_done|=output;}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)=>break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)=>(),
                }
            }
            ensure!(output_done,"SSH 数据输出未完整关闭。");
            ensure!(status.success(),"受管 SSH 数据连接失败。");
            return Ok(());
        }
        ensure!(!drain.is_some_and(|t|std::time::Instant::now()>=t),"受管 SSH 数据连接关闭超时。");
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn idle_listener_stops_without_polling() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let server = Server::start(temp.path())?;
        // The accept loop owns the listener and a strong reference to stop.
        // Its ephemeral port can be reused immediately by an unrelated test.
        let stopped = Arc::downgrade(&server.stop);
        let (done, exit) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(server);
            let _ = done.send(());
        });
        exit.recv_timeout(Duration::from_secs(3))?;
        assert!(stopped.upgrade().is_none(), "listener thread is still alive");
        Ok(())
    }

    #[test]
    fn stream_uses_ssh_direct_tcpip_not_remote_exec()->Result<()>{
        let ssh=["ssh","-F","pinned.conf","-T","peer"].map(str::to_owned);
        assert_eq!(ssh_args(&ssh,12345)?,["ssh","-F","pinned.conf","-T","-W","127.0.0.1:12345","peer"]);
        assert!(ssh_args(&ssh,0).is_err());
        Ok(())
    }
    #[test]
    fn signatures_bind_direction_grant_mode_and_fresh_nonces()->Result<()>{
        let a=tempfile::tempdir()?;let b=tempfile::tempdir()?;
        let member=crate::node::mesh::local_member(a.path())?;
        let other=crate::node::mesh::local_member(b.path())?;
        let id="a".repeat(32);
        let client=[b'b';32];let server=[b'c';32];
        let bytes=auth_bytes(b'C',&id,b'S',&client,&server);
        let sig=crate::node::mesh::sign(a.path(),&bytes)?;
        crate::node::mesh::verify(&member,&bytes,&sig)?;
        assert!(crate::node::mesh::verify(&other,&bytes,&sig).is_err());
        for changed in [auth_bytes(b'S',&id,b'S',&client,&server),
            auth_bytes(b'C',&id,b'A',&client,&server),
            auth_bytes(b'C',&"d".repeat(32),b'S',&client,&server),
            auth_bytes(b'C',&id,b'S',&client,&[b'e';32])]{
            assert!(crate::node::mesh::verify(&member,&changed,&sig).is_err());
        }
        Ok(())
    }
    #[test]
    fn listener_is_loopback_and_rejects_unregistered_grants()->Result<()>{
        let tmp=tempfile::tempdir()?;
        let server=Server::start(tmp.path())?;
        let mut socket=TcpStream::connect((Ipv4Addr::LOCALHOST,server.port()))?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        socket.write_all("0".repeat(32).as_bytes())?;
        thread::sleep(Duration::from_millis(60));
        socket.write_all(format!("S{}","a".repeat(32)).as_bytes())?;
        assert_eq!(socket.read(&mut [0u8;1])?,0);
        assert!(!tmp.path().join("storage-reservations").join("0".repeat(32)).exists());
        Ok(())
    }
}
