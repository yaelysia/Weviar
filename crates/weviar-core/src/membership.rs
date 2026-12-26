//! The existing WVM1 membership protocol, shared by desktop and native nodes.
//! Its signed field order and contexts are deliberately unchanged.
use crate::{identity::{self, Profile}, ledger::{Change, Instance, Proof, ReserveCheck, View}};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const MAGIC: &[u8; 4] = b"WVM1";
pub const PROOF_LIMIT: usize = 8 * 1024 * 1024;
pub const HEADER_LIMIT: usize = 16 * 1024;
pub const JOIN_LIFETIME_SECS: u64 = 600;
pub const JOIN_PREFIX: &str = "wevia-join-v1.";

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action { Admit, Sync, Ssh, Depart }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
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
pub struct Challenge {
    pub nonce: String,
    pub digest: String,
    pub signature: String,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub ended: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub projects: Option<ProjectOffer>,
    pub proof: Option<Value>,
    pub signature: String,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub departing: Option<Profile>,
}

impl Request {
    /// Verify the WVM1 envelope before processing any proposed roster.
    /// Departures instead require a signed removal for the exact enrollment.
    pub fn verify_client(&self, hello: &Hello, challenge: &str, local_hash: &str,
        local_domain: impl FnOnce() -> Result<Option<String>>) -> Result<()> {
        if let Some(proof) = &self.proof {
            ensure!(proof["domain"] == hello.domain, "织域证明与握手不匹配。");
        } else {
            ensure!(local_domain()?.as_deref() == Some(&hello.domain), "缺少织域变更证明。");
        }
        let supplied = self.proof.as_ref().map(digest).transpose()?;
        ensure!(supplied.as_deref().unwrap_or(local_hash) == hello.digest, "织域名册摘要不匹配。");
        if hello.action != Action::Depart {
            ensure!(self.departing.is_none(), "无效的织域请求。");
            let message = transcript("client", hello, challenge, local_hash, &hello.digest)?;
            identity::verify(&hello.member, &message, &self.signature)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct ProjectOffer {
    pub digest: String,
    pub signature: String,
}

pub fn project_offer(hello: &Hello, challenge: &str, digest: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("wevia-project-offer-v1", hello, challenge, digest))?)
}

#[derive(Serialize, Deserialize)]
pub struct SignedReply {
    pub reply: Reply,
    pub signature: String,
    /// Windows refuses every login of the target account for up to this many
    /// minutes, or for an unknown time if 0. Only words an error message, so it
    /// is not part of the signed receipt. Older peers ignore it.
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub account_locked: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct Reply {
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub projects: Option<String>,
    pub proof: Option<Value>,
    pub applied: bool,
}

pub fn nonce() -> Result<String> {
    let mut bytes = [0;32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(identity::hex(&bytes))
}

pub fn hex(v: &str, n: usize) -> bool { identity::hex_id(v, n) }

pub fn digest(proof: &impl Serialize) -> Result<String> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, proof)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub fn transcript(role: &str, h: &Hello, n: &str, hash: &str, proof_hash: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("wevia-member-stream-v1",role,h,n,hash,proof_hash))?)
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub profile: Profile,
    pub challenge: String,
}

impl Ticket {
    pub fn encode(&self) -> Result<String> {
        self.profile.validate()?;
        ensure!(hex(&self.challenge,64), "申请码无效。");
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?);
        ensure!(encoded.len() <= HEADER_LIMIT, "申请码过长。");
        Ok(format!("{JOIN_PREFIX}{encoded}"))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let encoded = code.trim().strip_prefix(JOIN_PREFIX).context("申请码格式不正确。")?;
        ensure!(encoded.len() <= HEADER_LIMIT, "申请码过长。");
        let ticket: Self = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        ticket.profile.validate()?;
        ensure!(hex(&ticket.challenge,64), "申请码无效。");
        Ok(ticket)
    }
}

pub fn receipt(hello: &Hello, challenge: &str, reply: &Reply) -> Result<Vec<u8>> {
    let hash = reply.proof.as_ref().map(digest).transpose()?;
    if let Some(projects) = &reply.projects {
        return Ok(serde_json::to_vec(&("wevia-project-receipt-v1", hello, challenge, reply.applied, hash, projects))?);
    }
    Ok(serde_json::to_vec(&("wevia-member-receipt-v1",hello,challenge,reply.applied,hash))?)
}

/// Only the causal history of this removal may be sent to a retired member.
pub fn removal_proof(proof: &Proof, profile: &Profile, self_only: bool) -> Result<Option<Proof>> {
    removal_from_view(proof, &proof.verify()?, profile, self_only)
}

/// Extract a departure from an already verified local snapshot without
/// verifying every historical signature again. Never use this for admission.
pub fn removal_from_view(proof: &Proof, view: &View, profile: &Profile, self_only: bool) -> Result<Option<Proof>> {
    let instance = Instance::from(profile);
    if !view.removed.contains(&instance) { return Ok(None); }
    let Some((id, _)) = proof.entries.iter().find(|(_, e)|
        (!self_only || e.checkpoint.actor == instance)
            && matches!(&e.checkpoint.change, Change::Remove(key) if key == &instance))
        else { return Ok(None); };
    let mut pending = vec![id.as_str()];
    let mut entries = BTreeMap::new();
    while let Some(id) = pending.pop() {
        if entries.contains_key(id) { continue; }
        let entry = &proof.entries[id];
        pending.extend(entry.checkpoint.parents.iter().map(String::as_str));
        entries.insert(id.to_owned(), entry.clone());
    }
    let mut result = Proof { version: 1, domain: String::new(), entries };
    result.version = result.required_version();
    result.domain = result.canonical()?;
    Ok(Some(result))
}

pub fn verify_removal(proof: &Proof, profile: &Profile, self_only: bool) -> Result<bool> {
    verify_removal_for(proof, &[profile], self_only, ReserveCheck::OnCommit)
}

/// Check the signature chain and the sole tip once for both ends of a sync.
/// This does not replace validation of the merged ledger under the writer lock.
pub fn verify_removal_for(proof: &Proof, candidates: &[&Profile], self_only: bool, reserve: ReserveCheck) -> Result<bool> {
    let view = reserve.verify(proof)?;
    let mut heads = proof.heads().into_iter();
    let (Some(id), None) = (heads.next(), heads.next()) else { return Ok(false); };
    let event = &proof.entries[&id].checkpoint;
    let Change::Remove(key) = &event.change else { return Ok(false); };
    Ok((!self_only || event.actor == *key) && view.removed.contains(key)
        && view.members.get(key).is_some_and(|p| candidates.iter().any(|profile| p.same_enrollment(profile))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wvm1_signed_serialization_is_unchanged() {
        let hello = Hello { action:Action::Sync, domain:"domain".into(), from:"from".into(), member:"member".into(),
            incarnation:"incarnation".into(), to:"to".into(), target_incarnation:"target".into(),
            target_member:None, nonce:"nonce".into(), digest:"digest".into(), ticket:None };
        let original = r#"{"action":"sync","domain":"domain","from":"from","member":"member","incarnation":"incarnation","to":"to","target_incarnation":"target","nonce":"nonce","digest":"digest","ticket":null}"#;
        assert_eq!(serde_json::to_string(&hello).unwrap(), original);
        assert_eq!(String::from_utf8(transcript("server", &hello, "challenge", "hash", "").unwrap()).unwrap(),
            format!(r#"["wevia-member-stream-v1","server",{original},"challenge","hash",""]"#));
        let reply = Reply { projects:None, proof:None, applied:true };
        assert_eq!(String::from_utf8(receipt(&hello, "challenge", &reply).unwrap()).unwrap(),
            format!(r#"["wevia-member-receipt-v1",{original},"challenge",true,null]"#));
        let signed = r#"{"reply":{"proof":null,"applied":true},"signature":"sig"}"#;
        let parsed: SignedReply = serde_json::from_str(signed).unwrap();
        assert!(parsed.account_locked.is_none());
        assert_eq!(serde_json::to_string(&parsed).unwrap(), signed);
        assert_eq!(serde_json::to_string(&Request { projects:None, proof:None, signature:"sig".into(), departing:None }).unwrap(),
            r#"{"proof":null,"signature":"sig"}"#);
    }
}
