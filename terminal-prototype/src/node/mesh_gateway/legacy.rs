//! An upgraded sender may have the only v1 endpoint record. An SSH key with a
//! manual comment on the receiver identifies no endpoint until its owner proves
//! possession. A proof opens only this stream to the original OpenSSH server.
use super::{client::Flight, wire, Gateway, Node, Stream};
use crate::node::{json_file, manage, mesh, private_directory, transport, write_json};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, net::TcpStream, path::Path, process::Command, sync::atomic::Ordering};

pub(super) const MAGIC: [u8; 4] = *b"WVL1";
const NAMESPACE: &str = "weviar-legacy-migration";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request { from: String, to: String, key: String, relay: bool }

fn payload(request: &Request, nonce: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(NAMESPACE, request, nonce))?)
}

fn exchange(state: &Path, from: &str, to: &str, relay: bool) -> Result<Flight> {
    ensure!(wire::hex(from,64) && wire::hex(to,64) && from != to, "原连接设备无效。");
    let candidates = json_file(&state.join("mesh-legacy-candidates.json"))?;
    ensure!(candidates.as_array().is_some_and(|ids|ids.iter().any(|id|id == to))
        && json_file(&state.join("nodes.json"))?.as_array().is_some_and(|rows|rows.iter().any(|r|r["endpoint"]==to)),
        "设备不在升级前的连接中。");
    if mesh::has_history(state)? {
        let local = mesh::current_profile(state)?.context("本机尚未入域。")?;
        ensure!(local.endpoint == from && mesh::active(state)?.iter().any(|p|p.same_enrollment(&local))
            && !mesh::known(state,to)?, "原连接已结束迁入。");
    }
    let key = transport::invitation_key(fs::read_to_string(state.join("ssh_ed25519.pub"))?.trim())?;
    let request = Request {from:from.into(), to:to.into(), key, relay};
    let mut flight = Flight::connect(state,to)?;
    let out = flight.input.as_mut().context("旧连接已关闭。")?;
    out.write_all(&MAGIC)?;
    wire::write(out,&request,2048)?;
    let nonce: String = wire::read(&mut flight.output,128)?;
    ensure!(wire::hex(&nonce,64), "迁入挑战无效。");
    let signature = manage::command_output(Command::new(transport::ssh_program("ssh-keygen"))
        .args(["-Y","sign","-n",NAMESPACE,"-f"]).arg(state.join("ssh_ed25519")),
        5, Some(&payload(&request,&nonce)?), 4096)?;
    wire::write(out,&String::from_utf8(signature)?,8192)?;
    ensure!(wire::read::<bool>(&mut flight.output,16)?, "原连接未被接受。");
    Ok(flight)
}

pub(crate) fn prepare_legacy(state: &Path, from: &str, to: &str) -> Result<()> {
    drop(exchange(state,from,to,false)?);
    let dir = state.join("mesh");
    private_directory(&dir)?;
    write_json(&dir.join(format!("legacy-route-{to}")), &serde_json::json!(from))
}

pub fn legacy_proxy(state: &Path, from: &str, to: &str) -> Result<()> {
    exchange(state,from,to,true)?.copy_legacy()
}

impl Gateway {
    pub(super) fn serve_legacy_candidate(&self, node: &Node, mut socket: TcpStream) -> Result<()> {
        let request: Request = wire::read(&mut socket,2048)?;
        ensure!(wire::hex(&request.from,64) && node.local()?["endpoint"] == request.to
            && node.permits_legacy_key(&request.from,&request.key)? && node.mesh_ssh_port().is_some(),
            "无待迁入的旧 SSH 连接。");
        let nonce = wire::nonce()?;
        wire::write(&mut socket,&nonce,128)?;
        let signature: String = wire::read(&mut socket,8192)?;
        let temp = tempfile::tempdir_in(self.state.join("mesh"))?;
        let allowed = temp.path().join("allowed");
        let signed = temp.path().join("signature");
        fs::write(&allowed,format!("device {}\n", request.key))?;
        fs::write(&signed,signature)?;
        manage::command_output(Command::new(transport::ssh_program("ssh-keygen"))
            .args(["-Y","verify","-I","device","-n",NAMESPACE,"-f"]).arg(&allowed).arg("-s").arg(&signed),
            5, Some(&payload(&request,&nonce)?),4096)?;
        if !request.relay {return wire::write(&mut socket,&true,16);}
        let port = node.mesh_ssh_port().context("SSH 接入已暂停。")?;
        let sshd = super::connect_ssh(port)?;
        let id = self.next.fetch_add(1,Ordering::Relaxed);
        {
            let mut streams = self.streams.lock().unwrap();
            ensure!(!self.closed.load(Ordering::Acquire) && node.mesh_ssh_port()==Some(port) &&
                node.permits_legacy_key(&request.from,&request.key)?, "旧 SSH 连接已失效。");
            streams.insert(id,Stream{endpoint:String::new(),member:String::new(),incarnation:String::new(),
                socket:socket.try_clone()?,sshd:Some(sshd.try_clone()?),member_relay:false, native:false});
        }
        node.verified_legacy_stream(&request.from,&request.key);
        let result = wire::write(&mut socket,&true,16).and_then(|_|super::bridge(socket,sshd));
        self.streams.lock().unwrap().remove(&id);
        result
    }
}
