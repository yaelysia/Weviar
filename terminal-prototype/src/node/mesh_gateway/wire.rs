//! Desktop blocking I/O around the shared, byte-compatible WVM1 protocol.
use super::super::mesh;
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{io::{Read, Write},path::Path};
pub(super) use weviar_core::membership::{Action, Hello, Challenge, Request, ProjectOffer,
    SignedReply, Reply, Ticket, MAGIC, PROOF_LIMIT, HEADER_LIMIT, JOIN_LIFETIME_SECS,
    nonce, hex, digest, project_offer, transcript, receipt};

/// A concurrent re-enrollment may rotate the key between reading the
/// descriptor and signing. Never answer for an older enrollment with a new key.
pub(super) fn sign_for(state:&Path, local:&mesh::Profile, message:&[u8]) -> Result<String> {
    let signature=mesh::sign(state,message)?;
    mesh::verify(&local.member,message,&signature).context("本机入域身份已变化。")?;
    Ok(signature)
}

pub(super) fn read<T: DeserializeOwned>(s: &mut impl Read, limit: usize) -> Result<T> {
    let mut length = [0u8;4];
    s.read_exact(&mut length).context("织域连接已关闭。")?;
    let len = u32::from_be_bytes(length) as usize;
    ensure!(len != 0 && len <= limit, "织域消息长度无效。");
    let mut bytes = vec![0;len];
    s.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn write<T: Serialize>(s: &mut impl Write, message: &T, limit: usize) -> Result<()> {
    let data = serde_json::to_vec(message)?;
    ensure!(data.len() <= limit, "织域消息超出上限。");
    s.write_all(&(data.len() as u32).to_be_bytes())?;
    s.write_all(&data)?;
    s.flush()?;
    Ok(())
}
