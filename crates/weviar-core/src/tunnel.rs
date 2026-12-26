//! Framing only. Native business bytes are protected by standard end-to-end TLS.
//! The member relay signs the existing WVR1 route; an address is never an ACL.
use crate::identity::{hex_id, MemberRef};
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const NATIVE_MAGIC: [u8; 4] = *b"WVN1";
pub const RELAY_MAGIC: [u8; 4] = *b"WVR1";
pub const HEADER_LIMIT: usize = 16 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeTunnel {
    pub version: u8,
    pub source: MemberRef,
    pub target: MemberRef,
}

impl NativeTunnel {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "原生通道版本不受支持。");
        self.source.validate()?;
        self.target.validate()?;
        ensure!(self.source.endpoint != self.target.endpoint, "原生通道目标不能是来源自身。");
        Ok(())
    }
}

/// Field order and transcript are frozen to the existing desktop WVR1 format.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayRoute {
    pub source: MemberRef,
    pub relay: MemberRef,
    pub destination: MemberRef,
    pub nonce: String,
}

impl RelayRoute {
    pub fn validate(&self) -> Result<()> {
        self.source.validate()?;
        self.relay.validate()?;
        self.destination.validate()?;
        ensure!(hex_id(&self.nonce, 64)
            && self.source.endpoint != self.destination.endpoint
            && self.relay.endpoint != self.source.endpoint
            && self.relay.endpoint != self.destination.endpoint, "中转路径无效。");
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
pub struct RelayChallenge {
    pub nonce: String,
    pub signature: String,
}

pub fn relay_transcript(role: &str, route: &RelayRoute, nonce: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("wevia-ssh-relay-v1", role, route, nonce))?)
}

pub async fn write_frame<T: Serialize, W: AsyncWrite + Unpin>(io: &mut W, value: &T, limit: usize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(!data.is_empty() && data.len() <= limit && data.len() <= u32::MAX as usize,
        "原生通道消息超出上限。");
    io.write_u32(data.len() as u32).await?;
    io.write_all(&data).await?;
    io.flush().await?;
    Ok(())
}

pub async fn read_frame<T: DeserializeOwned, R: AsyncRead + Unpin>(io: &mut R, limit: usize) -> Result<T> {
    let len = io.read_u32().await? as usize;
    ensure!(len > 0 && len <= limit, "原生通道消息长度无效。");
    let mut bytes = vec![0; len];
    io.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub async fn write_native<W: AsyncWrite + Unpin>(io: &mut W, header: &NativeTunnel) -> Result<()> {
    header.validate()?;
    io.write_all(&NATIVE_MAGIC).await?;
    write_frame(io, header, HEADER_LIMIT).await
}

pub async fn read_native<R: AsyncRead + Unpin>(io: &mut R) -> Result<NativeTunnel> {
    let mut magic = [0; 4];
    io.read_exact(&mut magic).await?;
    ensure!(magic == NATIVE_MAGIC, "不是原生织域通道。");
    let header: NativeTunnel = read_frame(io, HEADER_LIMIT).await?;
    header.validate()?;
    Ok(header)
}

/// Race usable paths, including relay and target handshakes. The caller
/// submits its business operation only once, after a path has won.
pub async fn open_path<T>(
    primary: impl std::future::Future<Output=Result<T>>,
    alternatives: &[MemberRef],
    dial: impl AsyncFn(&MemberRef) -> Result<T>,
) -> Result<(T,Option<MemberRef>)> {
    use std::time::Duration;
    use tokio::time::{sleep,timeout};
    if alternatives.is_empty() { return Ok((primary.await?,None)); }
    tokio::pin!(primary);
    let mut failure = None;
    tokio::select! {
        biased;
        result = &mut primary => match result {
            Ok(stream) => return Ok((stream,None)),
            Err(error) => failure = Some(error),
        },
        _ = sleep(Duration::from_secs(3)) => {}
    }
    for relay in alternatives.iter().take(2) {
        let alternate = timeout(Duration::from_secs(8),dial(relay));
        tokio::pin!(alternate);
        let result = tokio::select! {
            biased;
            result = &mut primary, if failure.is_none() => match result {
                Ok(stream) => return Ok((stream,None)),
                Err(error) => { failure = Some(error); alternate.await }
            },
            result = &mut alternate => result,
        };
        if let Ok(Ok(stream)) = result { return Ok((stream,Some(relay.clone()))); }
    }
    match failure {
        Some(error) => Err(error.context("目标及备用成员均未能建立连接")),
        None => Ok((primary.await?,None)),
    }
}

/// Only currently enrolled desktops can forward WVR1. Never let a fixed pair
/// of unreachable members monopolise every retry.
pub fn relay_candidates(profiles:&[crate::identity::Profile], local:&MemberRef, target:&MemberRef,
    rotation:usize) -> Vec<MemberRef> {
    let mut peers:Vec<_> = profiles.iter().filter(|p| p.ssh_access.is_some()
        && p.native_access.is_some() && p.endpoint != local.endpoint && p.endpoint != target.endpoint)
        .map(MemberRef::from).collect();
    let count = peers.len();
    if count > 1 { peers.rotate_left(rotation % count); }
    peers.truncate(2);
    peers
}

pub async fn authenticate_relay<S:AsyncRead+AsyncWrite+Unpin>(
    stream:&mut S, source:&MemberRef, relay:&MemberRef, destination:&MemberRef,
    sign:impl FnOnce(&[u8])->Result<String>,
) -> Result<()> {
    let route = RelayRoute { source:source.clone(), relay:relay.clone(), destination:destination.clone(),
        nonce:crate::membership::nonce()? };
    route.validate()?;
    stream.write_all(&RELAY_MAGIC).await?;
    write_frame(stream,&route,HEADER_LIMIT).await?;
    let challenge:RelayChallenge = read_frame(stream,HEADER_LIMIT).await?;
    ensure!(hex_id(&challenge.nonce,64),"中转挑战无效。");
    crate::identity::verify(&relay.member,&relay_transcript("relay",&route,&challenge.nonce)?,&challenge.signature)?;
    let transcript = relay_transcript("source",&route,&challenge.nonce)?;
    let signature = sign(&transcript)?;
    crate::identity::verify(&source.member,&transcript,&signature)?;
    write_frame(stream,&signature,HEADER_LIMIT).await?;
    ensure!(read_frame::<bool,_>(stream,16).await?,"成员未受理原生中转。");
    Ok(())
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use crate::identity::SigningIdentity;
    use std::time::Duration;

    fn member(id:u8,key:&SigningIdentity)->MemberRef {
        MemberRef { endpoint:format!("{id:02x}").repeat(32),
            incarnation:format!("{id:02x}").repeat(16),member:key.member() }
    }

    #[tokio::test(start_paused=true)]
    async fn fast_primary_avoids_extra_dials_and_slow_primary_can_still_win() {
        let relay=member(1,&SigningIdentity::generate().unwrap());
        let peers=std::slice::from_ref(&relay);
        let primary=async { Ok(1) };
        assert_eq!(open_path(primary,peers,async |_|panic!("unexpected dial")).await.unwrap(),(1,None));
        let primary=async { tokio::time::sleep(Duration::from_secs(4)).await; Ok(2) };
        let result=open_path(primary,peers,async |_| {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(3)
        }).await.unwrap();
        assert_eq!(result,(2,None));
        let primary = async { tokio::time::sleep(Duration::from_secs(4)).await; Ok(5) };
        let result = open_path(primary,peers,async |_|anyhow::bail!("relay refused target")).await.unwrap();
        assert_eq!(result,(5,None));
        let start=tokio::time::Instant::now();
        let result=open_path(std::future::pending(),peers,async |_|Ok(4)).await.unwrap();
        assert_eq!(result,(4,Some(relay)));
        assert_eq!(start.elapsed(),Duration::from_secs(3));
    }

    #[tokio::test(start_paused=true)]
    async fn failed_target_and_stalled_first_member_do_not_consume_the_whole_budget() {
        let key=SigningIdentity::generate().unwrap();
        let peers=[member(1,&key),member(2,&key)];
        let start=tokio::time::Instant::now();
        let (stream,via)=open_path(async {anyhow::bail!("unavailable")},&peers,async |peer|{
            if peer==&peers[0] { std::future::pending::<()>().await; }
            Ok(7)
        }).await.unwrap();
        assert_eq!((stream,via),(7,Some(peers[1].clone())));
        assert_eq!(start.elapsed(),Duration::from_secs(8));
    }

    #[tokio::test]
    async fn relay_validates_both_members_before_native_bytes() -> Result<()> {
        let a=SigningIdentity::generate()?;
        let b=SigningIdentity::generate()?;
        let destination=member(3,&SigningIdentity::generate()?);
        for bad in [false,true] {
            let (mut client, mut server)=tokio::io::duplex(4096);
            let peer=async {
                let mut magic=[0;4];
                server.read_exact(&mut magic).await?;
                assert_eq!(magic,RELAY_MAGIC);
                let route:RelayRoute=read_frame(&mut server,HEADER_LIMIT).await?;
                assert_eq!(route.destination,destination);
                let nonce=crate::membership::nonce()?;
                let key=if bad {&a} else {&b};
                let signature=key.sign(&relay_transcript("relay",&route,&nonce)?);
                write_frame(&mut server,&RelayChallenge{nonce:nonce.clone(),signature},HEADER_LIMIT).await?;
                if !bad {
                    let signature:String=read_frame(&mut server,HEADER_LIMIT).await?;
                    crate::identity::verify(&a.member(),&relay_transcript("source",&route,&nonce)?,&signature)?;
                    write_frame(&mut server,&true,16).await?;
                }
                Ok::<_,anyhow::Error>(())
            };
            let source=member(1,&a);
            let relay=member(2,&b);
            let call=authenticate_relay(&mut client,&source,&relay,&destination,|msg|{
                assert!(!bad);
                Ok(a.sign(msg))
            });
            let (result,checked)=tokio::join!(call,peer);
            checked?;
            assert_eq!(result.is_err(),bad);
        }
        Ok(())
    }
}
