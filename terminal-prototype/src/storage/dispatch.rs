//! Physical endpoint references are independent of the controller's pairing.
use super::{copy, locations, native, reservation::{MemberRef, WireClaim}, resource_transfer, rclone::{self, Env}, runtime::{Host, Runtime}};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Endpoint {
    pub owner: MemberRef,
    pub native: String,
    pub wire: String,
    pub name: String,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub object_id: Option<Value>,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub cloud: Option<CloudEndpoint>,
    #[serde(default, skip_serializing_if="std::ops::Not::not")]
    pub wsl: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloudEndpoint {
    pub remote:String,
    pub revision:String,
}

impl Endpoint {
    pub(crate) fn cloud(reference:&super::remote_cloud::CloudRef,owner:MemberRef,v:&Value,write:bool)->Result<Self>{
        ensure!(v["path_error"].is_null()||v["path_error"]==false||v["path_error"]=="","云盘路径有歧义，请重新选择。");
        ensure!(v["native_path"]!=true,"云盘不提供本机原生路径。");
        let path=v["path"].as_str().filter(|s|!s.bytes().any(|b|b<32)).context("云盘路径无效。")?;
        let wire=locations::posix_normal(path);
        let name=wire.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_owned();
        ensure!(write||!matches!(name.as_str(),""|"."|".."),"请选择云盘内的文件或目录。");
        Ok(Self{owner,native:String::new(),wire,name,object_id:v.get("object_id").filter(|v|!v.is_null()).cloned(),
            cloud:Some(CloudEndpoint{remote:reference.remote.clone(),revision:reference.revision.clone()}),wsl:false})
    }
}

pub(crate) fn wsl_share(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let unc = path.strip_prefix("//?/UNC/").or_else(|| path.strip_prefix("//"))?;
    let (server, tail) = unc.split_once('/')?;
    (server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$"))
        .then(|| tail.trim_end_matches('/').to_owned())
}

fn wire_path(path:&Path)->Result<String>{
    let raw=path.to_str().context("路径不是有效文本。")?;
    #[cfg(windows)]
    let wire=format!("/{}",raw.replace('\\',"/"));
    #[cfg(not(windows))]
    let wire=raw.to_owned();
    ensure!(super::helper::native_path(&wire)?==path,"此本机路径不能安全地转换为 SFTP 路径。");
    Ok(wire)
}

/// Identify the worker actually created by a dispatch receipt. For the
/// earlier wire format without a marker, only a previously accepted receipt
/// can establish that relationship; a same-ID unrelated job is not evidence.
pub(crate) fn matches_dispatch(row:&Value,receipt:&Value)->bool{
    let id=&receipt["request"]["request_id"];
    id.as_str().is_some_and(super::dispatch_receipt::valid_id)&&row["id"]==*id&&(row["dispatch_request_id"]==*id
        || (row["dispatch_request_id"].is_null()&&row["task_owner"].is_null()
            &&receipt["phase"]=="accepted"&&receipt["result"]["job"]==*id))
}

impl Runtime {
    fn inbound_receipt(&self,id:&str)->Result<Option<Value>>{
        if !self.state.join("storage-dispatch-in").is_dir(){return Ok(None);}
        super::dispatch_receipt::Journal::open(&self.state,false)?.get(id)
    }

    /// Bound requests must refer to the original executing enrollment, not
    /// merely a later enrollment using the same endpoint and OS account.
    pub(crate) fn verify_transfer_owner(&self,request:&Value)->Result<()>{
        if request["owner"].is_null(){return Ok(());}
        let owner:MemberRef=serde_json::from_value(request["owner"].clone())?;
        ensure!(owner==MemberRef::local(&self.state)?,"复制任务所属成员身份已变化。");
        let id=request["job"].as_str().filter(|s|super::dispatch_receipt::valid_id(s)).context("复制任务编号无效。")?;
        let receipt=self.inbound_receipt(id)?;
        let actual=if let Some(row)=self.task_record(id)?{
            if row["task_owner"].is_object(){row["task_owner"].clone()}
            else{receipt.as_ref().filter(|r|matches_dispatch(&row,r)).map(|r|r["request"]["executor"].clone()).unwrap_or(Value::Null)}
        }else{receipt.as_ref().map(|r|r["request"]["executor"].clone()).unwrap_or(Value::Null)};
        ensure!(actual==serde_json::to_value(&owner)?,"复制任务与原所属成员不匹配或历史已清理。");
        Ok(())
    }

    pub(crate) fn transfer_record(&self,request:&Value)->Result<Value>{
        self.verify_transfer_owner(request)?;
        let id=request["job"].as_str().filter(|s|super::dispatch_receipt::valid_id(s)).context("复制任务编号无效。")?;
        if let Some(mut row)=self.task_snapshot(id)?{
            if row["task_owner"].is_null(){
                if let Some(receipt)=self.inbound_receipt(id)?.filter(|r|matches_dispatch(&row,r)){row["task_owner"]=receipt["request"]["executor"].clone();}
            }
            return Ok(row);
        }
        let receipt=self.inbound_receipt(id)?.context("找不到复制任务，详细历史可能已清理。")?;
        let mut row=receipt["result"]["record"].clone();
        let history_pruned=row.is_object();
        if !history_pruned{
            row=json!({"id":id,"name":receipt["request"]["source"]["name"],
                "phase":if receipt["phase"]=="rejected"{"error"}else{"unknown"},
                "dispatch_phase":receipt["phase"],"error":receipt["result"]["error"]});
        }
        row["task_owner"]=receipt["request"]["executor"].clone();
        row["history_pruned"]=json!(history_pruned);
        Ok(row)
    }

    pub(super) fn prune_dispatch_inbound(&self)->Result<()>{
        // Serialize with actual copy admission: an old pending intent must
        // not disappear while a worker is being published.
        let _jobs=self.jobs.lock().unwrap();
        let rows=super::runtime::records(&self.folder())?;
        let mut live=std::collections::HashSet::new();
        for row in &rows{
            if row["phase"]=="running" {
                if let Some(id)=row["id"].as_str(){live.insert(id.to_owned());}
            }else{self.remember_dispatch_terminal(row)?;}
        }
        super::dispatch_receipt::Journal::open(&self.state,false)?
            .prune_inbound(super::dispatch_receipt::clock(),&live)
    }

    /// Keep the last authoritative outcome independently of the bounded
    /// transfer list, including before a later job prunes its history.
    pub(super) fn remember_dispatch_terminal(&self,row:&Value)->Result<()>{
        if !matches!(row["phase"].as_str(),Some("complete"|"error"|"cancelled"))||!self.state.join("storage-dispatch-in").is_dir(){return Ok(());}
        let Some(id)=row["id"].as_str() else{return Ok(());};
        let journal=super::dispatch_receipt::Journal::open(&self.state,false)?;
        let Some(receipt)=journal.get(id)? else{return Ok(());};
        if !matches_dispatch(row,&receipt){return Ok(());}
        let mut record=row.clone();
        record["task_owner"]=receipt["request"]["executor"].clone();
        if let Some(fields)=record.as_object_mut(){
            fields.remove("source_identity");fields.remove("target_identity");fields.remove("source_proof_parent");
        }
        let mut result=receipt["result"].clone();
        if !result.is_object(){result=json!({});}
        if result["record"]!=record||receipt["phase"]!="accepted"{
            result["job"]=json!(id);
            result["record"]=record;
            journal.update(id,"accepted",result)?;
        }
        Ok(())
    }


    /// Obtain owner-side native path evidence using the already authenticated
    /// SFTP connection; a display path is never blindly converted into a
    /// local filesystem path on the chosen executor.
    pub(crate) fn dispatch_endpoint(&self,host:&impl Host,v:&Value,write:bool,origin:&MemberRef)->Result<Endpoint>{
        let mut env=Env::new();
        let loc=locations::resolve(self,host,v,&mut env,&[])?;
        let exe=self.program()?;
        let (owner,native,wire)=if let Some(peer)=&loc.peer{
            ensure!(v["connection"].as_str()==Some(peer.connection.as_str()),"设备连接已变化，请重新选择。");
            let owner=resource_transfer::peer_owner(peer,&self.state)?;
            let (raw,ordinary)=copy::sftp_path(&loc,&loc.argument,"")?;
            ensure!(ordinary,"此路径不能安全地派发。");
            let ssh=host.ssh(&peer.endpoint,&peer.connection)?;
            let wire=self.resolve_sftp_path(peer,&ssh,&raw).context("无法确定选定的 SFTP 路径。")?;
            let alias=loc.argument.split_once(':').context("无效的存储别名。")?.0;
            let proof_id=rclone::token()?;
            let mut params=json!({"executor":origin,"owner":owner,
                "request_id":proof_id,"scopes":[WireClaim{path:wire.clone(),write}]});
            // Negotiate the narrower mapping-only operation. Older members
            // retain their original reservation behavior.
            let probe=host.resource_path_proof(peer)?;
            if probe{params["proof_only"]=json!(true);}
            let reply=host.resource_peer(peer,"resource-reserve",&params)?;
            ensure!(!probe||reply["grant"]["proof_only"]==true,"目标节点未确认路径证明模式。");
            let grant=&reply["grant"];
            let id=grant["id"].as_str().context("资源证明编号无效。")?;
            let proved=(||->Result<String>{
                ensure!(grant["owner"]==serde_json::to_value(&owner)?&&grant["executor"]==serde_json::to_value(origin)?&&grant["request_id"]==proof_id,"资源证明身份不匹配。");
                resource_transfer::prove(self,&loc,&exe,&env,alias,grant)?;
                let confirmed=host.resource_peer(peer,"resource-confirm",&json!({"executor":origin,"owner":owner,"grant":id}))?;
                let g=&confirmed["grant"];
                ensure!(g["id"]==id&&g["confirmed"]==true&&g["claims"]==grant["claims"],"资源证明未确认。");
                Ok(g["claims"][0]["path"].as_str().context("资源证明缺少原生路径。")?.to_owned())
            })();
            let released=host.resource_peer(peer,"resource-release",&json!({"executor":origin,"owner":owner,"grant":id,"cancel":true}));
            let native=proved?;
            ensure!(released?["released"]==true,"资源证明尚未释放。");
            (owner,native,wire)
        }else{
            ensure!(loc.source=="local"&&native::standard_local(&exe,&env)&&native::plain_local_path(Path::new(&loc.path)),"此本机路径不能安全地派发。");
            let physical=copy::canonical(Path::new(&loc.path))?;
            ensure!(physical.exists(),"选定的本机路径不存在。");
            let wire=wire_path(&physical)?;
            (origin.clone(),physical.to_str().context("无效的本机路径。")?.to_owned(),wire)
        };
        if !write{
            ensure!(!loc.name.is_empty()&&wire.trim_end_matches('/').rsplit('/').next()==Some(loc.name.as_str()),"选定名称与物理路径不同，请使用原有复制方式。");
        }
        Ok(Endpoint{owner,native,wire,name:loc.name,object_id:v.get("object_id").filter(|v|!v.is_null()).cloned(),cloud:None,wsl:false})
    }

    /// The copy reads its source through Rclone. Start that reader while the
    /// path is still being verified; the result of this first look is not used.
    pub(crate) fn dispatch_reader(&self,host:&impl Host,ep:&Endpoint)->Result<()>{
        let peers=host.peers()?;
        let peer=peers.iter().find(|p|p.endpoint==ep.owner.device&&p.mesh_incarnation.as_deref()==Some(ep.owner.incarnation.as_str())).context("执行端无法访问选定成员。")?;
        let mut env=Env::new();
        let loc=locations::resolve(self,host,&json!({"source":format!("peer/{}",peer.endpoint),"path":ep.wire,"connection":peer.connection}),&mut env,&[])?;
        self.pooled_query(&self.program()?,&env,&loc,&loc.argument,"stat").map(drop)
    }

    /// Rebind only to the current incarnation and pairing on this executor.
    /// The executor subsequently acquires its own resource grants in copy_impl.
    pub(crate) fn dispatch_location(&self,host:&impl Host,ep:&Endpoint,local:&MemberRef,write:bool)->Result<Value>{
        ep.owner.check(&self.state)?;
        let mut v=if ep.wsl {
            ensure!(ep.owner==*local && ep.cloud.is_none() && ep.wire.is_empty(),"WSL 路径只能由所属节点执行。");
            let path=Path::new(&ep.native);
            ensure!(native::plain_local_path(path) && native::standard_local(&self.program()?,&Env::new()),
                "此 WSL 路径的名称编码不能安全地用于复制。");
            ensure!(if write{path.is_dir()}else{path.exists() && path.file_name().and_then(|s|s.to_str())==Some(ep.name.as_str())},
                "WSL 目录或文件已变化，请重新选择。");
            json!({"source":"local","path":ep.native,"native_path":true})
        }else if let Some(cloud)=&ep.cloud{
            ensure!(ep.owner==*local&&ep.native.is_empty(),"云盘任务必须由配置所属节点执行。");
            let exe=self.program()?;
            self.check_cloud_revision(&exe,&cloud.revision)?;
            let names=self.remotes(&exe,false)?;
            let v=json!({"source":format!("remote/{}",cloud.remote),"path":ep.wire,"cloud_revision":cloud.revision});
            let loc=locations::resolve(self,host,&v,&mut Env::new(),&names)?;
            ensure!(loc.path==ep.wire&&loc.name==ep.name,"云盘位置已变化，请重新选择。");
            v
        }else if ep.owner==*local{
            let exe=self.program()?;
            ensure!(native::standard_local(&exe,&Env::new()),"执行端本机路径编码不支持原生派发。");
            let physical=PathBuf::from(&ep.native);
            ensure!(physical.is_absolute()&&native::plain_local_path(&physical)&&copy::canonical(&physical)?==physical,"本机物理路径已变化。");
            ensure!(super::helper::native_path(&ep.wire).and_then(|p|copy::canonical(&p))?==physical,"SFTP 与本机路径不再一致。");
            ensure!(if write{physical.is_dir()}else{physical.exists()},"选定位置已不存在或类型不符。");
            if !write{ensure!(physical.file_name().and_then(|n|n.to_str())==Some(ep.name.as_str()),"来源名称已变化。");}
            json!({"source":"local","path":ep.native})
        }else{
            let peers=host.peers()?;
            let peer=peers.iter().find(|p|p.endpoint==ep.owner.device&&p.mesh_member.as_deref()==Some(ep.owner.member.as_str())&&p.mesh_incarnation.as_deref()==Some(ep.owner.incarnation.as_str())).context("执行端无法访问选定成员。")?;
            ensure!(resource_transfer::peer_owner(peer,&self.state)?==ep.owner&&host.resource_supported(peer)?,"执行端缺少当前成员的受管 SFTP 能力。");
            let v=json!({"source":format!("peer/{}",peer.endpoint),"path":ep.wire,"connection":peer.connection});
            let loc=locations::resolve(self,host,&v,&mut Env::new(),&[])?;
            let (raw,ordinary)=copy::sftp_path(&loc,&loc.argument,"")?;
            ensure!(ordinary&&self.resolve_sftp_path(peer,&host.ssh(&peer.endpoint,&peer.connection)?,&raw).as_deref()==Some(ep.wire.as_str()),"执行端看到的物理路径与选定路径不同。");
            v
        };
        if !write{if let Some(id)=&ep.object_id{v["object_id"]=id.clone();}}
        Ok(v)
    }
}

#[cfg(test)]
mod dispatch_identity_tests{
    use super::*;
    #[test]
    fn same_id_is_not_proof_of_dispatch(){
        let id="a".repeat(32);
        let mut receipt=json!({"request":{"request_id":id},"phase":"pending"});
        let unrelated=json!({"id":id,"task_owner":{"device":"another"}});
        let worker=json!({"id":id,"dispatch_request_id":id});
        let legacy=json!({"id":id});
        assert!(!matches_dispatch(&unrelated,&receipt));
        assert!(!matches_dispatch(&legacy,&receipt));
        assert!(matches_dispatch(&worker,&receipt));
        receipt["phase"]=json!("accepted");
        receipt["result"]=json!({"job":id});
        assert!(matches_dispatch(&legacy,&receipt));
        assert!(!matches_dispatch(&unrelated,&receipt));
        assert!(!matches_dispatch(&json!({}),&json!({})));
    }

    #[test]
    fn archived_direct_copy_keeps_original_task_owner_checks() -> Result<()> {
        use crate::node::{self,mesh};
        use base64::{Engine,engine::general_purpose::STANDARD};
        let state=tempfile::tempdir()?;
        let runtime=Runtime::new(state.path().into(),state.path().into());
        let mut key=b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();key.extend([1;32]);
        let key=format!("ssh-ed25519 {}",STANDARD.encode(key));
        let profile=mesh::Profile {endpoint:"a".repeat(64),member:mesh::local_member(state.path())?,
            incarnation:"b".repeat(32),name:"synthetic owner".into(),native_access:None,
            ssh_access:Some(mesh::SshAccess {user:"fixture".into(),control_port:49101,
                public_key:key.clone(),host_keys:vec![key]})};
        node::write_json(&state.path().join("mesh/profile.json"),&json!(profile))?;
        mesh::create(state.path(),&profile)?;
        let owner=MemberRef::local(state.path())?;
        let id="c".repeat(32);
        let row=json!({"id":id,"phase":"complete","task_owner":owner,
            "original_request":{"source":{"source":"local","path":"/synthetic"}}});
        let path=runtime.folder().join(&id);node::private_directory(&path)?;
        super::super::lifetime::persist(&path.join("job.json"),&row)?;
        runtime.remove_history(&[row])?;
        let request=json!({"job":id,"owner":owner});
        let result=runtime.transfer_record(&request)?;
        assert_eq!(result["phase"],"complete");
        assert_eq!(result["task_owner"],json!(owner));
        assert_eq!(result["history_pruned"],true);
        let mut other=request.clone();other["owner"]["incarnation"]=json!("d".repeat(32));
        assert!(runtime.transfer_record(&other).is_err());
        mesh::retire(state.path(),&profile.endpoint,&profile.incarnation)?;
        assert!(runtime.transfer_record(&request).is_err());
        Ok(())
    }
}
