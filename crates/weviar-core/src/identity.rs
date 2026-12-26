//! Platform-independent member identities and versioned public profiles.
//! The v1 wire layout is frozen: its exact serde bytes are part of ledger
//! checkpoint IDs and signatures. Platform key files and SSH setup stay outside.
use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{rand::{SecureRandom, SystemRandom}, signature::{self, Ed25519KeyPair, KeyPair}};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

pub const AUTH_CONTEXT: &[u8] = b"Weviar/member-session/v1\0";
pub const MIGRATION_CONTEXT: &[u8] = b"Weviar/legacy-domain-union/v1\0";
pub const CHECKPOINT_CONTEXT: &[u8] = b"Weviar/domain-checkpoint/v1\0";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberRef {
    pub endpoint: String,
    pub member: String,
    pub incarnation: String,
}

impl MemberRef {
    pub fn matches(&self, profile: &Profile) -> bool {
        self.endpoint == profile.endpoint && self.member == profile.member && self.incarnation == profile.incarnation
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(hex_id(&self.endpoint, 64) && hex_id(&self.member, 64)
            && hex_id(&self.incarnation, 32), "成员身份无效。");
        Ok(())
    }
}

impl From<&Profile> for MemberRef {
    fn from(p: &Profile) -> Self {
        Self { endpoint: p.endpoint.clone(), member: p.member.clone(), incarnation: p.incarnation.clone() }
    }
}

/// A persistent member CA, bound by the signed profile to one incarnation.
/// It is public material. The CA private key and short-lived leaves never enter
/// this descriptor. TLS validates the certificate's CA and signature semantics.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeAccess {
    pub protocol: u8,
    pub ca_der: String,
}

impl NativeAccess {
    pub fn validate(&self) -> Result<()> {
        self.ca_key_id().map(|_| ())
    }

    /// Local comparison only; never accept a caller-supplied key fingerprint.
    /// Renewing a CA certificate with the same signing key must not let a
    /// retired credential acquire a different member identity.
    pub fn ca_key_id(&self) -> Result<String> {
        ensure!(self.protocol == 1, "原生成员接入协议版本不受支持。");
        ensure!(!self.ca_der.is_empty() && self.ca_der.len() <= 16384, "原生成员 CA 证书大小无效。");
        let der = STANDARD.decode(&self.ca_der)?;
        ensure!(!der.is_empty() && STANDARD.encode(&der) == self.ca_der, "原生成员 CA 证书编码无效。");
        let (remaining, certificate) = x509_parser::parse_x509_certificate(&der)
            .map_err(|_| anyhow!("原生成员 CA 证书无效。"))?;
        ensure!(remaining.is_empty(), "原生成员 CA 证书包含多余数据。");
        Ok(hash(certificate.public_key().raw))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshAccess {
    pub user: String,
    pub public_key: String,
    pub host_keys: Vec<String>,
    pub control_port: u16,
}

impl SshAccess {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.control_port != 0, "成员控制端口无效。");
        ensure!(!self.user.is_empty() && self.user.len() <= 64
            && self.user.bytes().enumerate().all(|(i,b)| b.is_ascii_alphanumeric()
                || b == b'_' || i > 0 && matches!(b,b'-'|b'.')), "成员 SSH 账户无效。");
        ensure!(key_line(&self.public_key,true) && !self.host_keys.is_empty()
            && self.host_keys.len() <= 16 && self.host_keys.iter().all(|s| key_line(s,false)),
            "成员 SSH 公钥或主机密钥无效。");
        Ok(())
    }
}

/// Runtime view. Native-only members have no SSH account or fabricated key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Profile {
    pub endpoint: String,
    pub member: String,
    pub incarnation: String,
    pub name: String,
    pub ssh_access: Option<SshAccess>,
    pub native_access: Option<NativeAccess>,
}

impl Profile {
    pub fn native(identity: MemberRef, name: String, access: NativeAccess) -> Result<Self> {
        let profile = Self { endpoint: identity.endpoint, member: identity.member,
            incarnation: identity.incarnation, name, ssh_access: None, native_access: Some(access) };
        profile.validate()?;
        Ok(profile)
    }

    pub fn validate(&self) -> Result<()> {
        MemberRef::from(self).validate()?;
        ensure!(self.name.chars().count() <= 80 && !self.name.chars().any(char::is_control), "成员名称无效。");
        ensure!(self.ssh_access.is_some() || self.native_access.is_some(), "成员缺少接入能力。");
        if let Some(ssh) = &self.ssh_access { ssh.validate()?; }
        if let Some(native) = &self.native_access { native.validate()?; }
        Ok(())
    }

    pub fn same_enrollment(&self, other: &Self) -> bool {
        self.member == other.member && self.incarnation == other.incarnation && self.endpoint == other.endpoint
    }

    pub fn same_login(&self, other: &Self) -> bool {
        self.ssh_access.as_ref().zip(other.ssh_access.as_ref())
            .is_some_and(|(a,b)| a.public_key == b.public_key)
    }

    pub fn wire_version(&self) -> u8 { if self.native_access.is_some() { 2 } else { 1 } }

    pub fn ssh(&self) -> Result<&SshAccess> {
        self.ssh_access.as_ref().ok_or_else(|| anyhow!("该成员未开放 SSH 接入。"))
    }

    pub fn set_control_port(&mut self, port: u16) -> Result<()> {
        ensure!(port != 0, "成员控制端口无效。");
        self.ssh_access.as_mut().ok_or_else(|| anyhow!("原生成员没有 SSH 控制端口。"))?.control_port = port;
        Ok(())
    }

    /// A1 binds a CA once. Replacing its key requires a new enrollment; ordinary
    /// leaf renewal stays entirely inside TLS and does not change the ledger.
    pub fn bind_native(&mut self, access: &NativeAccess) -> Result<()> {
        access.validate()?;
        ensure!(self.native_access.as_ref().is_none_or(|old| old == access), "同一入域代次不能更换原生 CA。");
        self.native_access = Some(access.clone());
        Ok(())
    }
}

// Do not reorder, rename, flatten or add defaults to this type. In particular,
// an omitted default control_port is part of historical signature input.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyProfileV1 {
    pub endpoint: String,
    pub member: String,
    pub incarnation: String,
    pub ssh_user: String,
    #[serde(default = "default_control_port", skip_serializing_if = "is_default_port")]
    pub control_port: u16,
    pub public_key: String,
    pub host_keys: Vec<String>,
    pub name: String,
}

fn default_control_port() -> u16 { 18769 }
fn is_default_port(port: &u16) -> bool { *port == default_control_port() }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileV2 {
    version: u8,
    endpoint: String,
    member: String,
    incarnation: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_access: Option<SshAccess>,
    native_access: NativeAccess,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireProfile { V1(LegacyProfileV1), V2(ProfileV2) }

impl From<LegacyProfileV1> for Profile {
    fn from(p: LegacyProfileV1) -> Self {
        Self { endpoint: p.endpoint, member: p.member, incarnation: p.incarnation, name: p.name,
            ssh_access: Some(SshAccess { user: p.ssh_user, control_port: p.control_port,
                public_key: p.public_key, host_keys: p.host_keys }), native_access: None }
    }
}

impl Serialize for Profile {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if let Some(native) = &self.native_access {
            return ProfileV2 { version: 2, endpoint: self.endpoint.clone(), member: self.member.clone(),
                incarnation: self.incarnation.clone(), name: self.name.clone(), ssh_access: self.ssh_access.clone(),
                native_access: native.clone() }.serialize(serializer);
        }
        let ssh = self.ssh_access.as_ref().ok_or_else(|| serde::ser::Error::custom("成员缺少接入能力"))?;
        LegacyProfileV1 { endpoint: self.endpoint.clone(), member: self.member.clone(), incarnation: self.incarnation.clone(),
            ssh_user: ssh.user.clone(), control_port: ssh.control_port, public_key: ssh.public_key.clone(),
            host_keys: ssh.host_keys.clone(), name: self.name.clone() }.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Profile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        match WireProfile::deserialize(deserializer)? {
            WireProfile::V1(p) => Ok(p.into()),
            WireProfile::V2(p) if p.version == 2 => Ok(Self { endpoint: p.endpoint, member: p.member,
                incarnation: p.incarnation, name: p.name, ssh_access: p.ssh_access, native_access: Some(p.native_access) }),
            WireProfile::V2(_) => Err(serde::de::Error::custom("成员资料版本不受支持")),
        }
    }
}

/// Memory-only signing identity. Android persists the seed in its private
/// no-backup directory; desktop PKCS#8 files keep their existing lifecycle.
pub struct SigningIdentity { seed: [u8;32], key: Ed25519KeyPair }

impl SigningIdentity {
    pub fn generate() -> Result<Self> {
        let mut seed = [0;32];
        SystemRandom::new().fill(&mut seed).map_err(|_| anyhow!("无法生成成员签名身份。"))?;
        Self::from_seed(&seed)
    }
    pub fn from_seed(seed: &[u8]) -> Result<Self> {
        let seed: [u8;32] = seed.try_into().map_err(|_| anyhow!("成员签名种子长度无效。"))?;
        let key = Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| anyhow!("成员签名种子无效。"))?;
        Ok(Self { seed, key })
    }
    pub fn seed(&self) -> [u8;32] { self.seed }
    pub fn member(&self) -> String { hex(self.key.public_key().as_ref()) }
    pub fn sign(&self, data: &[u8]) -> String { self.sign_prefixed(AUTH_CONTEXT, data) }
    pub fn sign_checkpoint(&self, data: &[u8]) -> String { self.sign_prefixed(CHECKPOINT_CONTEXT, data) }
    fn sign_prefixed(&self, context: &[u8], data: &[u8]) -> String {
        STANDARD.encode(self.key.sign(&payload(context, data)).as_ref())
    }
}

pub fn verify(member: &str, data: &[u8], signature: &str) -> Result<()> {
    verify_prefixed(member, AUTH_CONTEXT, data, signature)
}

pub fn payload(context: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(context.len() + data.len());
    out.extend_from_slice(context);
    out.extend_from_slice(data);
    out
}

pub fn verify_prefixed(member: &str, context: &[u8], data: &[u8], sig: &str) -> Result<()> {
    ensure!(sig.len() == 88, "成员签名长度无效。");
    signature::UnparsedPublicKey::new(&signature::ED25519, member_bytes(member)?)
        .verify(&payload(context, data), &STANDARD.decode(sig)?)
        .map_err(|_| anyhow!("成员签名校验失败。"))
}

pub fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    push_hex(&mut text, bytes);
    text
}

#[inline]
pub fn push_hex(text: &mut String, bytes: &[u8]) {
    const DIGITS: &[u8] = b"0123456789abcdef";
    for &byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 15) as usize] as char);
    }
}

pub fn random_hex<const N: usize>() -> std::io::Result<String> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(hex(&bytes))
}

pub fn hex_id(s: &str, len: usize) -> bool {
    s.len() == len && lower_hex_digits(s)
}
pub fn lower_hex_digits(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn hash(bytes: &[u8]) -> String { hex(&Sha256::digest(bytes)) }

/// Hash the serialized bytes in the caller's field order without building a second copy.
pub fn json_hash(value: &impl Serialize) -> Result<String> {
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, value)?;
    Ok(hex(&digest.finalize()))
}

fn member_bytes(s: &str) -> Result<[u8;32]> {
    ensure!(hex_id(s,64), "成员公钥无效。");
    let mut out = [0;32];
    for (i,b) in out.iter_mut().enumerate() { *b = u8::from_str_radix(&s[i*2..i*2+2],16)?; }
    Ok(out)
}

fn ssh_field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, remaining) = input.split_at_checked(4)?;
    let size = u32::from_be_bytes(length.try_into().ok()?) as usize;
    let (field, rest) = remaining.split_at_checked(size)?;
    *input = rest;
    Some(field)
}

pub fn key_line(s: &str, login: bool) -> bool {
    if s.len() > 8192 { return false; }
    let Some((kind,data)) = s.split_once(' ') else { return false; };
    let Ok(raw) = STANDARD.decode(data) else { return false; };
    let mut fields = raw.as_slice();
    if ssh_field(&mut fields) != Some(kind.as_bytes()) { return false; }
    let valid = match kind {
        "ssh-ed25519" => ssh_field(&mut fields).is_some_and(|v| v.len() == 32),
        "ssh-rsa" if !login => {
            let positive = |v: &[u8]| match v { [0,b,..] => b & 0x80 != 0, [b,..] => *b != 0 && b & 0x80 == 0, [] => false };
            ssh_field(&mut fields).is_some_and(positive) && ssh_field(&mut fields).is_some_and(positive)
        }
        "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" if !login => {
            let curve = &kind["ecdsa-sha2-".len()..];
            let bytes = match curve { "nistp256" => 65, "nistp384" => 97, _ => 133 };
            ssh_field(&mut fields) == Some(curve.as_bytes()) && ssh_field(&mut fields).is_some_and(|v| v.len() == bytes && v.first() == Some(&4))
        }
        _ => false,
    };
    valid && fields.is_empty()
}
