//! Synthetic peers with real certificates, a signed roster and bounded duplex streams.
use tokio::io::DuplexStream;
use weviar_core::{identity::{MemberRef, Profile, SigningIdentity}, ledger::{Change, Instance, Proof},
    tls::{AuthenticatedIo, NativeCredentials, NativeTls, NativeTrust}};

type ClientIo = AuthenticatedIo<tokio_rustls::client::TlsStream<DuplexStream>>;
type ServerIo = AuthenticatedIo<tokio_rustls::server::TlsStream<DuplexStream>>;

pub struct Fixture<const MEMBERS: u8, const CAPACITY: usize> {
    pub profiles: Vec<Profile>,
    pub credentials: Vec<NativeCredentials>,
    pub signer: SigningIdentity,
    pub proof: Proof,
}

impl<const MEMBERS: u8, const CAPACITY: usize> Fixture<MEMBERS, CAPACITY> {
    pub fn new() -> Self {
        let mut profiles = Vec::new();
        let mut credentials = Vec::new();
        for id in 1..=MEMBERS {
            let signer = SigningIdentity::from_seed(&[id; 32]).unwrap();
            let credential = NativeCredentials::generate().unwrap();
            let reference = MemberRef { endpoint: format!("{id:02x}").repeat(32),
                member: signer.member(), incarnation: format!("{id:02x}").repeat(16) };
            profiles.push(Profile::native(reference, format!("native fixture {id}"),
                credential.native_access().unwrap()).unwrap());
            credentials.push(credential);
        }
        let signer = SigningIdentity::from_seed(&[1; 32]).unwrap();
        let mut proof = Proof::create(profiles[0].clone(), &signer).unwrap();
        for profile in &profiles[1..] {
            proof = proof.changed(&MemberRef::from(&profiles[0]), Change::Include(profile.clone()), &signer).unwrap();
        }
        Self { profiles, credentials, signer, proof }
    }
    pub fn member(&self, index: usize) -> MemberRef { MemberRef::from(&self.profiles[index]) }
    pub fn trust(&self) -> NativeTrust { NativeTrust::from_verified_view(&self.proof.verify().unwrap()).unwrap() }
    pub fn revoke_caller(&self, trust: &NativeTrust) {
        let removed = self.proof.changed(&self.member(0),
            Change::Remove(Instance::from(&self.profiles[0])), &self.signer).unwrap();
        trust.update_verified_view(&removed.verify().unwrap()).unwrap();
    }
    pub fn tls(&self, index: usize, trust: NativeTrust) -> NativeTls {
        NativeTls::new(self.member(index), &self.credentials[index], trust).unwrap()
    }
    pub async fn pair(&self, trust: NativeTrust) -> (ClientIo, ServerIo) {
        let client = self.tls(0, trust.clone());
        let server = self.tls(1, trust);
        let (left, right) = tokio::io::duplex(CAPACITY);
        let source = self.member(0);
        let target = self.member(1);
        let (a, b) = tokio::join!(client.connect(left, &target), server.accept(right, &source));
        (a.unwrap(), b.unwrap())
    }
}
