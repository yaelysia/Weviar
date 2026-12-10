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
