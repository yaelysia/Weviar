use super::super::mesh;
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::{Read, Write},path::Path};

pub(super) const MAGIC: &[u8; 4] = b"WVM1";
pub(super) const PROOF_LIMIT: usize = 8 * 1024 * 1024;
pub(super) const HEADER_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Action { Admit, Sync, Ssh, Depart }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Hello {
    pub action: Action,
    pub domain: String,
    pub from: String,
    pub member: String,
    pub incarnation: String,
    pub to: String,
    pub target_incarnation: String,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub target_member: Option<String>,
    pub nonce: String,
    pub digest: String,
    pub ticket: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Challenge {
    pub nonce: String,
    pub digest: String,
    pub signature: String,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub ended: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub projects: Option<ProjectOffer>,
    pub proof: Option<Value>,
    pub signature: String,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub departing: Option<mesh::Profile>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ProjectOffer {
    pub digest: String,
    pub signature: String,
}

pub(super) fn project_offer(hello: &Hello, challenge: &str, digest: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("wevia-project-offer-v1", hello, challenge, digest))?)
}

#[derive(Serialize, Deserialize)]
pub(super) struct SignedReply {
    pub reply: Reply,
    pub signature:String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Reply {
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub projects: Option<String>,
    pub proof: Option<Value>,
    pub applied: bool,
}

pub(super) fn nonce() -> Result<String> {
    let mut bytes = [0;32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(bytes.iter().map(|b|format!("{b:02x}")).collect())
}

pub(super) fn hex(v: &str, n: usize) -> bool {
    v.len() == n && v.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn digest(proof: &impl Serialize) -> Result<String> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, proof)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// A concurrent re-enrollment may rotate the key between reading the
/// descriptor and signing. Never answer for an older enrollment with a new key.
pub(super) fn sign_for(state:&Path, local:&mesh::Profile, message:&[u8]) -> Result<String> {
    let signature=mesh::sign(state,message)?;
    mesh::verify(&local.member,message,&signature).context("本机入域身份已变化。")?;
    Ok(signature)
}

pub(super) fn transcript(role: &str, h: &Hello, n: &str, hash: &str, proof_hash: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("wevia-member-stream-v1",role,h,n,hash,proof_hash))?)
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

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Ticket {
    pub profile: mesh::Profile,
    pub challenge: String,
}

pub(super) fn receipt(hello: &Hello, challenge:&str, reply:&Reply) -> Result<Vec<u8>> {
    let hash=reply.proof.as_ref().map(digest).transpose()?;
    if let Some(projects) = &reply.projects {
        return Ok(serde_json::to_vec(&("wevia-project-receipt-v1", hello, challenge, reply.applied, hash, projects))?);
    }
    Ok(serde_json::to_vec(&("wevia-member-receipt-v1",hello,challenge,reply.applied,hash))?)
}
