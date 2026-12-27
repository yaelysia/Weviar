//! A pinned SSH carrier to the peer's loopback mesh gateway. The gateway
//! challenge, authorization check, and inner SSH connection are unchanged.
use super::{client::pump, mesh};
use crate::node::transport;
use anyhow::{ensure, Context, Result};
use std::{io::{self, BufRead, BufReader, Write}, net::{SocketAddrV4, TcpStream, Shutdown},
    path::Path, process::Command, time::Duration};

pub(crate) fn destination(raw:&str) -> Result<SocketAddrV4> {
    let dest:SocketAddrV4=raw.parse().context("请输入公网 IPv4 地址和 SSH 端口。")?;
    let [a,b,c,_]=dest.ip().octets();
    ensure!(dest.port()!=0 && a!=0 && a<224 && !dest.ip().is_private() &&
        !dest.ip().is_loopback() && !dest.ip().is_link_local() && !dest.ip().is_documentation() &&
        !(a==100 && (64..=127).contains(&b)) && !(a==198 && matches!(b,18|19)) &&
        !matches!((a,b,c),(192,0,0)|(192,88,99)), "需要可路由的公网 IPv4 地址和有效的 SSH 端口。");
    Ok(dest)
}

pub(crate) fn local_proxy(url:&str)->Result<SocketAddrV4>{
    let invalid=||anyhow::anyhow!("代理直达需要本机 HTTP 代理，例如 http://127.0.0.1:7890。");
    let (scheme,authority)=url.split_once("://").ok_or_else(invalid)?;
    ensure!(scheme.eq_ignore_ascii_case("http"),"代理直达仅支持回环 HTTP CONNECT 代理。");
    let (host,port)=authority.rsplit_once(':').ok_or_else(invalid)?;
    let host=if host.eq_ignore_ascii_case("localhost") {"127.0.0.1"}else{host};
    let proxy=SocketAddrV4::new(host.parse().map_err(|_|invalid())?,port.parse().map_err(|_|invalid())?);
    if !proxy.ip().is_loopback() || proxy.port()==0 {return Err(invalid());}
    Ok(proxy)
}

#[derive(Debug,Clone)]
pub(crate) struct PublicRoute {
    pub destination:SocketAddrV4,
    pub proxy:SocketAddrV4,
    pub gateway:u16,
    pub binding:String,
}

impl PublicRoute {
    pub(in crate::node) fn command(&self,state:&Path,id:&str,remaining:Duration)->Result<Command>{
        let active=mesh::active(state)?;
        let member=mesh::local_member(state)?;
        let local=active.iter().find(|p|p.member==member).context("本机已退出织域。")?;
        let target=active.iter().find(|p|p.endpoint==id).context("目标已退出织域。")?;
        ensure!(transport::ssh_binding(local,target)==self.binding,"代理直达的成员身份已变更。");
        let (alias,known)=transport::pinned_host(state,target)?;
        let identity=mesh::identity_path(state,&local.incarnation)?;
        let helper=std::env::current_exe()?;
        let helper=helper.to_str().context("无法表示本机程序路径。")?.replace('%',"%%");
        ensure!(!helper.contains(['\n','\r','"']),"程序路径无效。");
        let helper=if cfg!(windows){format!("\"{}\"",helper.replace('\\',"/"))}else{shell_words::quote(&helper).into_owned()};
        let known=known.to_str().context("无法表示主机密钥路径。")?;
        ensure!(!known.contains(['\n','\r','"']),"主机密钥路径无效。");
        let known=if cfg!(windows){known.replace('\\',"/")}else{known.to_owned()};
        let mut cmd=Command::new(transport::ssh_program("ssh"));
        // Win32-OpenSSH passes its own descriptor map to ProxyCommand.
        // A nested ssh must honor the fresh pipes attached by Flight.
        #[cfg(windows)]
        cmd.env_remove("C28FC6F98A2C44ABBBD89D6A3037D0D9_POSIX_FD_STATE");
        cmd.args(["-F","none","-T","-o","BatchMode=yes","-o","IdentitiesOnly=yes",
            "-o","IdentityAgent=none","-o","StrictHostKeyChecking=yes","-o","GlobalKnownHostsFile=none",
            "-o","UpdateHostKeys=no","-o","ServerAliveInterval=15","-o","ServerAliveCountMax=2"])
            .arg("-o").arg(format!("ConnectTimeout={}",remaining.as_secs().clamp(1,30)))
            .arg("-o").arg(format!("HostKeyAlias={alias}"))
            .arg("-o").arg(format!("UserKnownHostsFile=\"{}\"",known.replace('%',"%%")))
            .arg("-o").arg(format!("ProxyCommand={helper} __route-connect {} {}",self.proxy,self.destination))
            .arg("-i").arg(identity).arg("-l").arg(&target.ssh()?.user)
            .arg("-p").arg(self.destination.port().to_string())
            .arg("-W").arg(format!("127.0.0.1:{}",self.gateway)).arg(self.destination.ip().to_string());
        Ok(cmd)
    }
}

fn tunnel(proxy:SocketAddrV4, dest:SocketAddrV4)->Result<BufReader<TcpStream>>{
    let wait=Duration::from_secs(6);
    let mut socket=TcpStream::connect_timeout(&proxy.into(),wait)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(wait))?;
    socket.set_write_timeout(Some(wait))?;
    write!(socket,"CONNECT {dest} HTTP/1.1\r\nHost: {dest}\r\n\r\n")?;
    let mut reader=BufReader::new(socket);
    let mut header=Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        let chunk=reader.fill_buf()?;
        ensure!(!chunk.is_empty(),"代理未完成 CONNECT。");
        let len=chunk.iter().position(|b|*b==b'\n').map_or(chunk.len(),|i|i+1);
        ensure!(header.len()+len<=8192,"代理响应头过长。");
        header.extend_from_slice(&chunk[..len]);
        reader.consume(len);
    }
    let mut fields=[httparse::EMPTY_HEADER;64];
    let mut response=httparse::Response::new(&mut fields);
    ensure!(response.parse(&header)?.is_complete() && response.code==Some(200),"代理拒绝 CONNECT。");
    reader.get_ref().set_read_timeout(None)?;
    reader.get_ref().set_write_timeout(None)?;
    Ok(reader)
}

/// Internal OpenSSH ProxyCommand. Preserve any coalesced SSH banner.
pub fn http_connect(proxy:&str, destination_ip:&str)->Result<()> {
    let proxy=local_proxy(&format!("http://{proxy}"))?;
    let mut rx=tunnel(proxy,destination(destination_ip)?)?;
    let mut tx=rx.get_ref().try_clone()?;
    std::thread::spawn(move||{
        let _=pump(&mut io::stdin().lock(),&mut tx,None,None);
        // ssh owns the lifetime of this ProxyCommand. A proxy that never
        // closes its read side must not keep the helper alive after ssh exits.
        let _=tx.shutdown(Shutdown::Both);
    });
    Ok(pump(&mut rx,&mut io::stdout().lock(),None,None)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn only_public_addresses_via_local_proxy() {
        for value in ["127.0.0.1:22","10.0.0.1:22","169.254.169.254:80","100.64.0.1:22",
            "198.18.0.1:22","0.0.0.0:80","192.168.1.1:22","1.2.3.4:0","1.2.3.4:80\r\nExtra:1","-F config"] {
            assert!(destination(value).is_err(),"{value}");
        }
        assert!(local_proxy("http://localhost:7890").is_ok());
        for url in ["http://1.2.3.4:7890","http://user@127.0.0.1:7890","https://127.0.0.1:443"] {
            assert!(local_proxy(url).is_err());
        }
    }

    #[test]
    fn connect_requires_success_and_keeps_the_ssh_banner() -> Result<()> {
        for status in [200,403,407] {
            let server=std::net::TcpListener::bind("127.0.0.1:0")?;
            let proxy=SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST,server.local_addr()?.port());
            let t=std::thread::spawn(move||{
                let (mut socket,_)=server.accept().unwrap();
                let expected=b"CONNECT 1.2.3.4:443 HTTP/1.1\r\nHost: 1.2.3.4:443\r\n\r\n";
                let mut input=vec![0;expected.len()];
                socket.read_exact(&mut input).unwrap();
                assert_eq!(&input,expected);
                write!(socket,"HTTP/1.1 {status} Response\r\n\r\nSSH-2.0-test\r\n").unwrap();
            });
            let result=tunnel(proxy,destination("1.2.3.4:443")?);
            if status==200 {
                let mut banner=String::new();
                result?.read_line(&mut banner)?;
                assert_eq!(banner,"SSH-2.0-test\r\n");
            }else{assert!(result.is_err());}
            t.join().unwrap();
        }
        Ok(())
    }
}
