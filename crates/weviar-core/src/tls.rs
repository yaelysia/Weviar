//! Member-bound TLS over any authenticated transport byte stream.
//!
//! The ledger authenticates a member CA; rustls authenticates certificate chains
//! and possession of leaf keys. Certificate names and RPC fields never select a
//! member. This module does not persist private keys or open network listeners.
use crate::{identity::{MemberRef, NativeAccess}, ledger::View};
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose,
    IsCa, Issuer, KeyPair, KeyUsagePurpose};
use rustls::{client::Resumption, pki_types::{CertificateDer, PrivateKeyDer,
    PrivatePkcs8KeyDer, ServerName, UnixTime}, server::{danger::ClientCertVerifier,
    NoServerSessionStorage, WebPkiClientVerifier}, ClientConfig, RootCertStore,
    ServerConfig};
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, sync::{Arc, Mutex, RwLock}, time::{Duration, SystemTime}};
use tokio::{io::{AsyncRead, AsyncWrite}, sync::watch, time::{timeout, timeout_at, Instant}};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const TLS_NAME: &str = "weviar.native";
const ALPN: &[u8] = b"http/1.1";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Sensitive, app-private material. Deliberately has no Debug implementation.
/// Keep it in the node's private/no-backup state for this enrollment, not in the
/// public profile. A normal restart only renews the runtime leaf.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCredentials {
    version: u8,
    ca_der: String,
    ca_key_pem: String,
    // A credentials instance belongs to one persistent member CA. Clones share
    // only its in-memory leaf; serialization never exports this cache.
    #[serde(skip)]
    runtime: Arc<Mutex<Option<Arc<RuntimeIdentity>>>>,
}

impl NativeCredentials {
    pub fn generate() -> Result<Self> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.distinguished_name.push(DnType::CommonName, "Weviar native member CA");
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
        let now = SystemTime::now();
        params.not_before = (now - Duration::from_secs(300)).into();
        params.not_after = (now + Duration::from_secs(10 * 365 * 24 * 60 * 60)).into();
        let ca = params.self_signed(&key)?;
        Ok(Self { version: 1, ca_der: STANDARD.encode(ca.der()), ca_key_pem: key.serialize_pem(),
            runtime: Arc::default() })
    }

    pub fn native_access(&self) -> Result<NativeAccess> {
        ensure!(self.version == 1, "原生私有凭据版本不受支持。");
        let access = NativeAccess { protocol: 1, ca_der: self.ca_der.clone() };
        validate_native_access(&access)?;
        Ok(access)
    }

    fn runtime_identity(&self) -> Result<Arc<RuntimeIdentity>> {
        let access = self.native_access()?;
        let mut runtime = self.runtime.lock().map_err(|_|anyhow!("原生运行时凭据不可用。"))?;
        let now = SystemTime::now();
        if let Some(identity) = runtime.as_ref().filter(|identity|now < identity.renew_at) {
            return Ok(identity.clone());
        }
        ensure!(self.ca_key_pem.len() <= 16 * 1024, "原生 CA 私钥大小无效。");
        let ca_der = STANDARD.decode(access.ca_der)?;
        let issuer = Issuer::from_ca_cert_der(
            &CertificateDer::from(ca_der.clone()), KeyPair::from_pem(&self.ca_key_pem)?)?;
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![TLS_NAME.to_owned()])?;
        params.distinguished_name.push(DnType::CommonName, "Weviar native runtime");
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth];
        params.use_authority_key_identifier_extension = true;
        params.not_before = (now - Duration::from_secs(300)).into();
        params.not_after = (now + Duration::from_secs(7 * 24 * 60 * 60)).into();
        let leaf = params.signed_by(&key, &issuer)?;
        // This also detects a persisted CA certificate/private-key mismatch.
        client_verifier(std::iter::once(ca_der.as_slice()))?
            .verify_client_cert(leaf.der(), &[], UnixTime::now())?;
        let identity = Arc::new(RuntimeIdentity { chain: vec![leaf.der().clone()],
            key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(), ca_der: ca_der.into(),
            renew_at: now + Duration::from_secs(6 * 24 * 60 * 60) });
        *runtime = Some(identity.clone());
        Ok(identity)
    }
}

struct RuntimeIdentity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    ca_der: Arc<[u8]>,
    renew_at: SystemTime,
}

/// Admission/publication uses the same certificate policy before signing a
/// native descriptor. Identity's wire-only validation remains TLS-independent.
pub fn validate_native_access(access: &NativeAccess) -> Result<()> {
    access.validate()?;
    validate_ca(&STANDARD.decode(&access.ca_der)?)
}

fn validate_ca(der: &[u8]) -> Result<()> {
    ensure!(!der.is_empty() && der.len() <= 12 * 1024, "原生成员 CA 证书大小无效。");
    let (remaining, cert) = x509_parser::parse_x509_certificate(der)
        .map_err(|_| anyhow!("原生成员 CA 证书无效。"))?;
    ensure!(remaining.is_empty(), "CA 证书包含多余数据。");
    ensure!(cert.basic_constraints()?.is_some_and(|v| v.value.ca), "原生成员证书必须是 CA。");
    ensure!(cert.key_usage()?.is_some_and(|v| v.value.key_cert_sign()), "原生成员 CA 不允许签发证书。");
    ensure!(cert.validity().is_valid(), "原生成员 CA 不在有效期内。");
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(der.to_vec()))?;
    Ok(())
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn client_verifier<'a>(certs: impl Iterator<Item = &'a [u8]>)
    -> Result<Arc<dyn ClientCertVerifier>>
{
    let mut roots = RootCertStore::empty();
    for cert in certs { roots.add(CertificateDer::from(cert.to_vec()))?; }
    Ok(WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider()).build()?)
}

#[derive(Clone)]
struct TrustEntry {
    member: MemberRef,
    ca_der: Arc<[u8]>,
    verifier: Arc<dyn ClientCertVerifier>,
}

#[derive(Clone)]
struct TrustSnapshot {
    entries: BTreeMap<MemberRef, TrustEntry>,
    revision: u64,
}

/// A live projection of a verified ledger. Updating it revokes old sessions as
/// well as preventing new requests. No public constructor accepts an arbitrary
/// CA list, an RPC origin, or a profile obtained from untrusted discovery.
#[derive(Clone)]
pub struct NativeTrust {
    state: Arc<RwLock<TrustSnapshot>>,
    changed: watch::Sender<u64>,
}

impl NativeTrust {
    pub fn from_verified_view(view: &View) -> Result<Self> {
        let entries = Self::entries(view)?;
        let (changed, _) = watch::channel(0);
        Ok(Self { state: Arc::new(RwLock::new(TrustSnapshot { entries, revision: 0 })), changed })
    }

    /// The caller verifies/synchronizes ledger history first. Preserve existing
    /// trust if validation fails; a partially decoded update must not replace it.
    pub fn update_verified_view(&self, view: &View) -> Result<()> {
        let entries = Self::entries(view)?;
        let revision = {
            let mut state = self.state.write().map_err(|_| anyhow!("原生成员信任状态不可用。"))?;
            for (member, entry) in &entries {
                if let Some(previous) = state.entries.get(member) {
                    ensure!(previous.ca_der == entry.ca_der, "同一入域代次不能更换原生 CA。");
                }
            }
            state.entries = entries;
            state.revision = state.revision.wrapping_add(1);
            state.revision
        };
        self.changed.send_replace(revision);
        Ok(())
    }

    fn entries(view: &View) -> Result<BTreeMap<MemberRef, TrustEntry>> {
        let mut entries = BTreeMap::new();
        let mut endpoints = BTreeSet::new();
        let mut certificates = BTreeSet::new();
        let mut public_keys = BTreeSet::new();
        for profile in view.active() {
            profile.validate()?;
            let Some(access) = &profile.native_access else { continue; };
            access.validate()?;
            let member = MemberRef::from(&profile);
            let ca_der = STANDARD.decode(&access.ca_der)?;
            validate_ca(&ca_der)?;
            ensure!(endpoints.insert(member.endpoint.clone()), "原生端点对应多个现役身份。");
            ensure!(certificates.insert(ca_der.clone()), "不同成员不能共享原生 CA。");
            let (_, cert) = x509_parser::parse_x509_certificate(&ca_der)
                .map_err(|_| anyhow!("原生成员 CA 证书无效。"))?;
            ensure!(public_keys.insert(cert.public_key().raw.to_vec()), "不同成员不能共享原生 CA 签名密钥。");
            let verifier = client_verifier(std::iter::once(ca_der.as_slice()))?;
            let entry = TrustEntry { member: member.clone(), ca_der: ca_der.into(), verifier };
            ensure!(entries.insert(member, entry).is_none(), "原生成员身份重复。");
        }
        Ok(entries)
    }

    fn snapshot(&self) -> Result<TrustSnapshot> {
        Ok(self.state.read().map_err(|_| anyhow!("原生成员信任状态不可用。"))?.clone())
    }

    pub fn changes(&self) -> watch::Receiver<u64> { self.changed.subscribe() }

    pub fn is_current(&self, session: &AuthenticatedSession) -> bool {
        let Ok(state) = self.state.read() else { return false; };
        [&session.local, &session.peer].iter().all(|old| {
            state.entries.get(&old.member).is_some_and(|current| current.ca_der == old.ca_der)
        })
    }
}

/// Constructed only after successful TLS authentication. The private CA binding
/// prevents a caller from fabricating an authenticated context from member text.
#[derive(Clone)]
pub struct AuthenticatedSession {
    local: TrustEntry,
    peer: TrustEntry,
    revision: u64,
}

impl AuthenticatedSession {
    pub fn local(&self) -> &MemberRef { &self.local.member }
    pub fn peer(&self) -> &MemberRef { &self.peer.member }
    pub fn trust_revision(&self) -> u64 { self.revision }
}

pub struct AuthenticatedIo<T> {
    io: T,
    session: AuthenticatedSession,
}

impl<T> AuthenticatedIo<T> {
    pub fn session(&self) -> &AuthenticatedSession { &self.session }
    pub fn into_parts(self) -> (T, AuthenticatedSession) { (self.io, self.session) }
}

/// One runtime identity shared by inbound and outbound TLS. A new instance can
/// renew the leaf while retaining the same persistent member CA.
#[derive(Clone)]
pub struct NativeTls {
    local: MemberRef,
    credentials: NativeCredentials,
    trust: NativeTrust,
}

impl NativeTls {
    pub fn new(local: MemberRef, credentials: &NativeCredentials, trust: NativeTrust) -> Result<Self> {
        local.validate()?;
        let identity = credentials.runtime_identity()?;
        let snapshot = trust.snapshot()?;
        let current = snapshot.entries.get(&local).context("本机原生成员不在现役名册中。")?;
        ensure!(current.ca_der == identity.ca_der, "本机私有 CA 与已签名成员资料不匹配。");
        Ok(Self { local, credentials: credentials.clone(), trust })
    }

    pub fn trust(&self) -> &NativeTrust { &self.trust }

    fn local_entry(&self, snapshot: &TrustSnapshot, identity: &RuntimeIdentity) -> Result<TrustEntry> {
        let local = snapshot.entries.get(&self.local).context("本机成员已撤权。")?;
        ensure!(local.ca_der == identity.ca_der, "本机原生凭据已失效。");
        Ok(local.clone())
    }

    pub async fn connect<T>(&self, io: T, target: &MemberRef)
        -> Result<AuthenticatedIo<tokio_rustls::client::TlsStream<T>>>
    where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {
        self.connect_until(io, target, Instant::now() + HANDSHAKE_TIMEOUT).await
    }

    /// Shares the caller's establishment budget when the IO may still be dialing.
    pub async fn connect_until<T>(&self, io: T, target: &MemberRef, deadline: Instant)
        -> Result<AuthenticatedIo<tokio_rustls::client::TlsStream<T>>>
    where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {
        let snapshot = self.trust.snapshot()?;
        let identity = self.credentials.runtime_identity()?;
        let local = self.local_entry(&snapshot, &identity)?;
        let peer = snapshot.entries.get(target).context("目标原生成员不在现役名册中。")?.clone();
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(peer.ca_der.to_vec()))?;
        let mut config = ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions()?
            .with_root_certificates(roots).with_client_auth_cert(identity.chain.clone(), identity.key.clone_key())?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.enable_early_data = false;
        config.resumption = Resumption::disabled();
        let stream = timeout_at(deadline, TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from(TLS_NAME)?, io)).await.context("原生 TLS 连接超时。")??;
        ensure!(stream.get_ref().1.alpn_protocol() == Some(ALPN), "原生 TLS 应用协议不匹配。");
        let session = AuthenticatedSession { local, peer, revision: snapshot.revision };
        ensure!(self.trust.is_current(&session), "TLS 建连期间成员身份已撤权。");
        Ok(AuthenticatedIo { io: stream, session })
    }

    pub async fn accept<T>(&self, io: T, expected_source: &MemberRef)
        -> Result<AuthenticatedIo<tokio_rustls::server::TlsStream<T>>>
    where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {
        let snapshot = self.trust.snapshot()?;
        let identity = self.credentials.runtime_identity()?;
        let local = self.local_entry(&snapshot, &identity)?;
        let verifier = client_verifier(snapshot.entries.values().map(|entry| entry.ca_der.as_ref()))?;
        let mut config = ServerConfig::builder_with_provider(provider()).with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier).with_single_cert(identity.chain.clone(), identity.key.clone_key())?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.max_early_data_size = 0;
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        let stream = timeout(HANDSHAKE_TIMEOUT, TlsAcceptor::from(Arc::new(config)).accept(io))
            .await.context("原生 TLS 握手超时。")??;
        ensure!(stream.get_ref().1.alpn_protocol() == Some(ALPN), "原生 TLS 应用协议不匹配。");
        let chain = stream.get_ref().1.peer_certificates().context("原生请求缺少客户端证书。")?;
        let (leaf, intermediates) = chain.split_first().context("原生请求缺少客户端证书。")?;
        // The combined verifier established TLS possession. Verify the chain
        // against individual member anchors to identify the actual signing CA;
        // merely finding a claimed CA at the end of an untrusted chain is unsafe.
        let matches: Vec<_> = snapshot.entries.values().filter(|entry| {
            entry.verifier.verify_client_cert(leaf, intermediates, UnixTime::now()).is_ok()
        }).collect();
        ensure!(matches.len() == 1, "客户端证书无法唯一映射到现役成员。");
        ensure!(&matches[0].member == expected_source, "客户端 TLS 身份与原生通道来源不匹配。");
        let session = AuthenticatedSession { local, peer: matches[0].clone(), revision: snapshot.revision };
        ensure!(self.trust.is_current(&session), "TLS 建连期间成员身份已撤权。");
        Ok(AuthenticatedIo { io: stream, session })
    }
}

#[cfg(test)]
mod runtime_identity_tests {
    use super::*;

    #[test]
    fn leaf_cache_is_private_shared_by_clones_and_renews_before_expiry() {
        let credentials = NativeCredentials::generate().unwrap();
        let first = credentials.runtime_identity().unwrap();
        let cloned = credentials.clone();
        assert!(Arc::ptr_eq(&first, &cloned.runtime_identity().unwrap()));
        let encoded = serde_json::to_value(&credentials).unwrap();
        assert_eq!(encoded.as_object().unwrap().len(), 3);
        assert!(encoded.get("runtime").is_none());
        let restored: NativeCredentials = serde_json::from_value(encoded).unwrap();
        let reloaded = restored.runtime_identity().unwrap();
        assert_eq!(reloaded.ca_der, first.ca_der);
        assert_ne!(reloaded.chain, first.chain);

        *credentials.runtime.lock().unwrap() = Some(Arc::new(RuntimeIdentity {
            chain:first.chain.clone(), key:first.key.clone_key(), ca_der:first.ca_der.clone(),
            renew_at:SystemTime::UNIX_EPOCH,
        }));
        let renewed = cloned.runtime_identity().unwrap();
        assert_eq!(renewed.ca_der, first.ca_der, "leaf renewal must keep the enrolled CA");
        assert_ne!(renewed.chain, first.chain);
        assert!(Arc::ptr_eq(&renewed, &credentials.runtime_identity().unwrap()));
        assert_ne!(NativeCredentials::generate().unwrap().runtime_identity().unwrap().ca_der, first.ca_der);
    }
}
