//! Owner-local cloud generation and remote source references. Never export
//! configuration contents or hashes of the owner's local environment.
use super::{rclone::{self,Env}, reservation::MemberRef, runtime::{Host,Runtime}};
use anyhow::{ensure,Context,Result};
use serde_json::{json,Value};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloudRef {
    pub device:String,
    pub member:String,
    pub incarnation:String,
    pub revision:String,
    pub remote:String,
}

fn hex(s:&str,len:usize)->bool{
    s.len()==len&&s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}

impl CloudRef {
    pub(crate) fn new(owner:&MemberRef,revision:&str,remote:&str)->Result<Self>{
        Self::parse(&format!("cloud/{}/{}/{}/{}/{}",owner.device,owner.member,owner.incarnation,revision,remote))
    }
    pub(crate) fn parse(id:&str)->Result<Self>{
        let p:Vec<_>=id.split('/').collect();
        ensure!(p.len()==6&&p[0]=="cloud"&&hex(p[1],64)&&hex(p[2],64)
            &&hex(p[3],32)&&hex(p[4],32)&&p[5].len()<=255&&rclone::valid_remote(p[5]),
            "无效的跨节点云盘来源，请重新选择。");
        Ok(Self{device:p[1].into(),member:p[2].into(),incarnation:p[3].into(),revision:p[4].into(),remote:p[5].into()})
    }
    pub(crate) fn id(&self)->String{
        format!("cloud/{}/{}/{}/{}/{}",self.device,self.member,self.incarnation,self.revision,self.remote)
    }
    pub(crate) fn owner(&self,state:&Path)->Result<MemberRef>{
        crate::node::mesh::active(state)?.iter().find(|p|p.endpoint==self.device&&p.member==self.member&&p.incarnation==self.incarnation)
            .map(MemberRef::from).context("云盘所属成员身份已变化，请重新浏览。")
    }
}

impl Runtime {
    // A random generation is stable within this running owner/configuration;
    // a node restart deliberately requires a fresh source reference.
    pub(crate) fn cloud_generation(&self,exe:&Path)->Result<(String,String)>{
        let mut state=self.cloud_revision.lock().unwrap();
        let key=rclone::config_key(exe,&Env::new()).context("无法确认云盘配置身份。")?;
        if let Some((old,revision))=&*state{
            if old==&key{return Ok((key,revision.clone()));}
        }
        let revision=rclone::token()?;
        *state=Some((key.clone(),revision.clone()));
        Ok((key,revision))
    }

    pub(crate) fn check_cloud_revision(&self,exe:&Path,revision:&str)->Result<String>{
        let (key,current)=self.cloud_generation(exe)?;
        ensure!(revision==current,"云盘配置已变化，请刷新存储来源后重新选择。");
        Ok(key)
    }

    pub(crate) fn cloud_catalog(&self,host:&impl Host,refresh:bool)->Result<Value>{
        let owner=MemberRef::local(&self.state)?;
        let exe=self.program()?;
        let (_,revision)=self.cloud_generation(&exe)?;
        self.remotes(&exe,refresh)?;
        let summary=self.operate(host,&json!({"action":"storage-cloud-summary"}))?;
        self.check_cloud_revision(&exe,&revision)?;
        Ok(json!({"owner":owner,"revision":revision,"summary":summary}))
    }

    pub(crate) fn cloud_owned_operation(&self,host:&impl Host,p:&Value)->Result<Value>{
        let owner:MemberRef=serde_json::from_value(p["owner"].clone())?;
        ensure!(owner==MemberRef::local(&self.state)?,"云盘所属成员身份已变化。");
        let remote=p["remote"].as_str().filter(|s|rclone::valid_remote(s)).context("云盘名称无效。")?;
        let revision=p["revision"].as_str().context("缺少云盘配置代次。")?;
        let exe=self.program()?;
        self.check_cloud_revision(&exe,revision)?;
        ensure!(self.remotes(&exe,false)?.iter().any(|n|n==remote),"云盘不存在，请刷新存储来源。");
        let mut request=p["request"].clone();
        let op=request["action"].as_str().context("云盘操作无效。")?.to_owned();
        match op.as_str(){
            "storage-browse"|"storage-file-info"|"storage-file-read"=>{
                ensure!(request["project_directory"]!=true&&request["location"]["native_path"]!=true,
                    "云盘不提供本机原生目录。");
                ensure!(request["location"]["source"]==format!("remote/{remote}"),"云盘来源与请求不一致。");
                request["location"]["cloud_revision"]=json!(revision);
            }
            "storage-cloud-capacity"|"storage-cloud-policy"=>{
                ensure!(request["remote"]==remote,"云盘来源与请求不一致。");
                request["cloud_revision"]=json!(revision);
            }
            _=>anyhow::bail!("此操作不属于云盘所属端路由。"),
        }
        let result=self.operate(host,&request)?;
        if op!="storage-cloud-policy"{self.check_cloud_revision(&exe,revision)?;}
        Ok(result)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn source_reference_distinguishes_members_and_revisions()->Result<()>{
        let owner=MemberRef{device:"a".repeat(64),member:"b".repeat(64),incarnation:"c".repeat(32),account:"fixture".into()};
        let a=CloudRef::new(&owner,&"d".repeat(32),"drive 1")?;
        assert_eq!(CloudRef::parse(&a.id())?,a);
        assert_ne!(CloudRef::new(&owner,&"e".repeat(32),"drive 1")?.id(),a.id());
        let mut other=owner.clone();other.incarnation="f".repeat(32);
        assert_ne!(CloudRef::new(&other,&a.revision,"drive 1")?.id(),a.id());
        assert!(CloudRef::parse(&format!("{}/another",a.id())).is_err());
        assert!(CloudRef::new(&owner,&a.revision,"../drive").is_err());
        Ok(())
    }
}
