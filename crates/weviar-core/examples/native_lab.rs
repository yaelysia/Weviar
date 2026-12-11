//! Bounded stdin fixture for native emulator acceptance, not a product management
//! API. Private keys remain in the host's isolated state directory. Only public
//! profiles/proofs are exchanged with the APK.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, io::{self, BufRead, Read, Write}, path::{Path, PathBuf}};
use weviar_core::{identity::{MemberRef, Profile, SigningIdentity},
    ledger::{Change, Instance, Proof}, network::{CallTarget, NativeNode}, iroh_transport::DialHint,
    rpc::RpcRequest, tls::validate_native_access};

#[path = "native_lab/storage.rs"]
mod storage_lab;

const LINE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Start { #[serde(default)] direct_only: bool },
    Status,
    NetworkChanged,
    RequestJoin,
    CancelJoinRequest,
    RefreshMembership,
    Admit { code: String, #[serde(default)] hint: Option<DialHint> },
    Call { target: CallTarget, request: RpcRequest },
    StorageRegister,
    StorageSeed { name: String, size: u64 },
    DataGet { target: CallTarget, request: weviar_core::storage::DataRequest, name: String },
    DataPut { target: CallTarget, request: weviar_core::storage::DataRequest, name: String },
    InstallRoster { proof: Proof },
    CreateFixture { profiles: Vec<Profile> },
    Retire { member: MemberRef },
    Stop,
}

fn state(node: &NativeNode) -> Result<Value> { Ok(serde_json::from_str(&node.status()?)?) }

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "夹具状态文件超过限制。");
    Ok(bytes)
}

fn host_signer(directory: &Path) -> Result<SigningIdentity> {
    let stored: Value = serde_json::from_slice(&read_bounded(&directory.join("identity.json"), 64 * 1024)?)?;
    let seed: Vec<u8> = serde_json::from_value(stored["signing_seed"].clone())?;
    SigningIdentity::from_seed(&seed)
}

fn host_profile(node: &NativeNode) -> Result<Profile> {
    Ok(serde_json::from_value(state(node)?["profile"].clone())?)
}

fn handle(node: &NativeNode, directory: &Path, command: Command) -> Result<Value> {
    match command {
        Command::Start { direct_only } => Ok(serde_json::from_str(&node.start(&json!({"direct_only":direct_only}).to_string())?)?),
        Command::Status => state(node),
        Command::StorageRegister => storage_lab::register(node,directory,MemberRef::from(&host_profile(node)?)),
        Command::StorageSeed { name,size } => storage_lab::seed(directory,&name,size),
        Command::DataGet { target,request,name } => storage_lab::get(node,directory,target,request,&name),
        Command::DataPut { target,request,name } => storage_lab::put(node,directory,target,request,&name),
        Command::NetworkChanged => Ok(serde_json::from_str(&node.network_changed()?)?),
        Command::RequestJoin => Ok(serde_json::from_str(&node.request_join()?)?),
        Command::CancelJoinRequest => Ok(serde_json::from_str(&node.cancel_join_request()?)?),
        Command::RefreshMembership => Ok(serde_json::from_str(&node.refresh_membership()?)?),
        Command::Admit { code, hint } => Ok(serde_json::from_str(&node.accept_join(&code,
            &hint.map(|hint| serde_json::to_string(&hint)).transpose()?.unwrap_or_default())?)?),
        Command::Stop => { node.stop()?; state(node) }
        Command::Call { target, request } => Ok(serde_json::from_str(&node.call(
            &serde_json::to_string(&target)?, &serde_json::to_string(&request)?)?)?),
        Command::InstallRoster { proof } => Ok(serde_json::from_str(&node.install_roster(&serde_json::to_string(&proof)?)?)?),
        Command::CreateFixture { profiles } => {
            ensure!(profiles.len() <= 8, "夹具最多接纳八个合成成员。");
            ensure!(!directory.join("roster.json").exists(), "夹具名册已存在，请复用现有证明或使用新的隔离目录。");
            let host = host_profile(node)?;
            let actor = MemberRef::from(&host);
            let signer = host_signer(directory)?;
            let mut proof = Proof::create(host, &signer)?;
            for profile in profiles {
                profile.validate()?;
                validate_native_access(profile.native_access.as_ref().context("夹具成员必须提供原生接入资料。")?)?;
                proof = proof.changed(&actor, Change::Include(profile), &signer)?;
            }
            let installed: Value = serde_json::from_str(&node.install_roster(&serde_json::to_string(&proof)?)?)?;
            Ok(json!({"proof":proof,"state":installed}))
        }
        Command::Retire { member } => {
            member.validate()?;
            let proof: Proof = serde_json::from_slice(&read_bounded(&directory.join("roster.json"), LINE_LIMIT)?)?;
            ensure!(proof.verify()?.active().iter().any(|p| MemberRef::from(p) == member), "待退役夹具成员已变化。");
            let host = host_profile(node)?;
            let signer = host_signer(directory)?;
            let proof = proof.changed(&MemberRef::from(&host), Change::Remove(Instance {
                member: member.member, incarnation: member.incarnation }), &signer)?;
            let installed: Value = serde_json::from_str(&node.install_roster(&serde_json::to_string(&proof)?)?)?;
            Ok(json!({"proof":proof,"state":installed}))
        }
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let directory = PathBuf::from(args.next().context("usage: native_lab ABSOLUTE_SYNTHETIC_STATE_DIR [NAME]")?);
    let name = args.next().unwrap_or_else(|| "Synthetic native host".into());
    ensure!(args.next().is_none(), "夹具不接受其他命令行参数。");
    let node = NativeNode::open(directory.to_str().context("状态目录不是 UTF-8。")?, &name)?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    writeln!(output, "{}", json!({"ok":true,"event":"ready","result":state(&node)?}))?;
    output.flush()?;
    loop {
        let mut bytes = Vec::new();
        let count = (&mut input).take(LINE_LIMIT + 1).read_until(b'\n', &mut bytes)?;
        if count == 0 { break; }
        ensure!(count as u64 <= LINE_LIMIT && bytes.last() == Some(&b'\n'), "夹具 JSON 行超过限制或未结束。");
        let result = serde_json::from_slice::<Command>(&bytes).map_err(anyhow::Error::from)
            .and_then(|command| handle(&node, &directory, command));
        let reply = match result {
            Ok(value) => json!({"ok":true,"result":value}),
            Err(error) => json!({"ok":false,"error":format!("{error:#}")}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    node.stop()?;
    Ok(())
}
