use super::{mesh, wire, Gateway, Node, ProjectStream, Stream};
use anyhow::{ensure, Context, Result};
use std::{net::TcpStream, sync::atomic::Ordering};
use weviar_core::{identity::MemberRef, tunnel::NativeTunnel};

impl Gateway {
    pub(super) fn serve_native(&self, node: &Node, mut socket: TcpStream) -> Result<()> {
        let header: NativeTunnel = wire::read(&mut socket, wire::HEADER_LIMIT)?;
        header.validate()?;
        let local = mesh::current_profile(&self.state)?.context("本机没有成员身份。")?;
        let active = mesh::active(&self.state)?;
        ensure!(header.target == MemberRef::from(&local)
            && active.iter().any(|p|p.same_enrollment(&local) && p.native_access.is_some())
            && active.iter().any(|p|MemberRef::from(p)==header.source && p.native_access.is_some()),
            "原生通道成员不在现役名册中。");
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut streams = self.streams.lock().unwrap();
            ensure!(!self.closed.load(Ordering::Acquire), "原生入口正在关闭。");
            // This pre-TLS label only binds routing and revocation. The native
            // service independently verifies certificate possession and checks
            // that its authenticated source equals this exact MemberRef.
            streams.insert(id, Stream { endpoint: header.source.endpoint.clone(),
                member: header.source.member.clone(), incarnation: header.source.incarnation.clone(),
                socket: socket.try_clone()?, sshd: None, member_relay: false, native: true });
        }
        let _stream = ProjectStream { gateway: self, id };
        node.serve_native(socket, header)
    }
}
