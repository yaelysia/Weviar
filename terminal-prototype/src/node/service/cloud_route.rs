//! Access-node cloud discovery/routing, using the existing management channel.
use super::*;
use crate::storage::{remote_cloud::CloudRef,reservation::MemberRef};
use std::collections::HashMap;

#[derive(Clone)]
struct Sample {
    owner:MemberRef,
    connection:String,
    name:String,
    data:Value,
    at:Instant,
    stale:bool,
}
#[derive(Default)]
pub(super) struct Catalogs {
    samples:Mutex<HashMap<String,Sample>>,
    sampling:Mutex<()>,
    epoch:std::sync::atomic::AtomicU64,
}

impl Node {
    fn cloud_samples(&self,refresh:bool)->Result<(Vec<Sample>,Vec<String>)>{
        let requested=Instant::now();
        // Source discovery and the overview often arrive together. Reuse
        // the first completed sample instead of duplicating all peer RPCs.
        let _sampling=self.cloud_catalogs.sampling.lock().unwrap();
        let epoch=self.cloud_catalogs.epoch.load(Ordering::Acquire);
        let profiles=match mesh::active(&self.state){
            Ok(profiles)=>profiles,
            Err(e)=>return Ok((vec![],vec![format!("远端云盘暂不可查询：{e}")])),
        };
        let peers=runtime::Host::peers(self)?;
        let mut result=Vec::new();
        let mut warnings=Vec::new();
        let mut pending=Vec::new();
        {
            let mut cache=self.cloud_catalogs.samples.lock().unwrap();
            cache.retain(|id,s|profiles.iter().any(|p|MemberRef::from(p)==s.owner)&&peers.iter().any(|p|&p.endpoint==id&&p.connection==s.connection));
            for peer in peers{
                if !self.dispatch_cap(&peer.endpoint,"storage.remote-cloud.v1"){continue;}
                let Some(owner)=profiles.iter().find(|p|p.endpoint==peer.endpoint
                    &&Some(p.member.as_str())==peer.mesh_member.as_deref()
                    &&Some(p.incarnation.as_str())==peer.mesh_incarnation.as_deref()).map(MemberRef::from) else{continue;};
                let old=cache.get(&peer.endpoint).cloned();
                if peer.status=="offline"{
                    if let Some(mut sample)=old{sample.stale=true;sample.name=peer.name.clone();result.push(sample);}
                    warnings.push(format!("{}：离线",peer.name));continue;
                }
                if let Some(sample)=old.as_ref().filter(|s|
                    if refresh{s.at>=requested}else{s.at.elapsed()<Duration::from_secs(if s.stale{10}else{5})}){
                    let mut sample=sample.clone();
                    sample.name=peer.name.clone();
                    result.push(sample);continue;
                }
                pending.push((peer,owner,old));
            }
        }
        for batch in pending.chunks(4){
            let replies=thread::scope(|scope|{
                let calls=batch.iter().map(|(peer,owner,_)|scope.spawn(move||{
                    manage::invoke(self,&owner.device,"cloud-catalog",&json!({"refresh":refresh}),&json!(peer.connection))
                })).collect::<Vec<_>>();
                calls.into_iter().map(|c|c.join().unwrap_or_else(|_|Err(anyhow::anyhow!("云盘查询中断。")))).collect::<Vec<_>>()
            });
            for ((peer,owner,old),reply) in batch.iter().zip(replies){
                if !self.peers.pairing(&owner.device).is_ok_and(|(generation,p)|generation==peer.connection&&p["ssh_user"]==owner.account)
                    ||owner.check(&self.state).is_err(){continue;}
                let valid=reply.and_then(|data|{
                    ensure!(data["owner"]==serde_json::to_value(owner)?,"云盘目录所属身份不匹配。");
                    let revision=data["revision"].as_str().context("云盘配置代次无效。")?;
                    for row in data["summary"]["remotes"].as_array().context("云盘目录响应无效。")?{
                        CloudRef::new(owner,revision,row["name"].as_str().context("云盘名称无效。")?)?;
                    }
                    Ok(data)
                });
                let sample=match valid{
                    Ok(data)=>Some(Sample{owner:owner.clone(),connection:peer.connection.clone(),name:peer.name.clone(),data,at:Instant::now(),stale:false}),
                    Err(e)=>{
                        warnings.push(format!("{}：{}",peer.name,e));
                        old.clone().map(|mut s|{s.stale=true;s.name=peer.name.clone();s.at=Instant::now();s})
                    }
                };
                if let Some(mut sample)=sample{
                    let mut cache=self.cloud_catalogs.samples.lock().unwrap();
                    if self.cloud_catalogs.epoch.load(Ordering::Acquire)==epoch{
                        cache.insert(owner.device.clone(),sample.clone());
                    }else{
                        // The policy/capacity change overlapped this sample.
                        // Return it as a stale observation, never a new cache.
                        sample.stale=true;
                    }
                    result.push(sample);
                }
            }
        }
        result.sort_by(|a,b|a.owner.device.cmp(&b.owner.device));
        Ok((result,warnings))
    }

    pub(super) fn cloud_sources(&self,request:&Value)->Result<Value>{
        let mut result=self.storage.operate(self,request)?;
        // The file browser already receives member clouds from cloud_summary.
        // Its first directory and the message picker must not queue on remote SSH.
        if request["include_member_clouds"]==false { return Ok(result); }
        let (samples,warnings)=self.cloud_samples(request["refresh"]==true)?;
        let rows=result["sources"].as_array_mut().context("存储来源响应无效。")?;
        let mut count=0;
        for sample in samples{
            let revision=sample.data["revision"].as_str().context("云盘配置代次无效。")?;
            for row in sample.data["summary"]["remotes"].as_array().context("云盘目录无效。")?{
                let remote=row["name"].as_str().context("云盘名称无效。")?;
                let reference=CloudRef::new(&sample.owner,revision,remote)?;
                rows.push(json!({"id":reference.id(),"name":format!("{} · {}",sample.name,remote),
                    "remote_name":remote,"owner":sample.owner,"owner_device":sample.owner.device,"owner_name":sample.name,
                    "kind":"remote","path":"","connection":sample.connection,"status":if sample.stale{"offline"}else{"configured"},
                    "roots":[""],"shortcuts":[]}));
                if !sample.stale{count+=1;}
            }
        }
        if count>0{result["available"]=json!(true);}
        if !warnings.is_empty(){
            let mut warning=result["warning"].as_str().unwrap_or("").to_owned();
            if !warning.is_empty(){warning.push_str("；");}
            warning.push_str(&warnings.join("；"));result["warning"]=json!(warning);
        }
        Ok(result)
    }

    pub(super) fn cloud_summary(&self,request:&Value)->Result<Value>{
        let local=self.storage.operate(self,request);
        let (samples,warnings)=self.cloud_samples(request["refresh"]==true)?;
        let mut local_warning=String::new();
        let mut result=match local{
            Ok(v)=>v,
            Err(e) if !samples.is_empty()=>{local_warning=e.to_string();json!({"remotes":[],"capacities":{}})}
            Err(e)=>return Err(e),
        };
        for sample in samples{
            let revision=sample.data["revision"].as_str().context("云盘配置代次无效。")?;
            let summary=&sample.data["summary"];
            for row in summary["remotes"].as_array().context("云盘目录无效。")?{
                let remote=row["name"].as_str().context("云盘名称无效。")?;
                let id=CloudRef::new(&sample.owner,revision,remote)?.id();
                let mut item=row.clone();
                item["name"]=json!(id);item["source_id"]=json!(id);
                item["remote_name"]=json!(remote);item["label"]=json!(format!("{} · {}",sample.name,remote));
                item["owner_device"]=json!(sample.owner.device);item["owner_name"]=json!(sample.name);
                item["connection"]=json!(sample.connection);item["stale"]=json!(sample.stale);
                result["remotes"].as_array_mut().context("云盘统计无效。")?.push(item);
                if let Some(mut capacity)=summary["capacities"].get(remote).cloned(){
                    let ttl=capacity["ttl_ms"].as_u64().unwrap_or(0);
                    capacity["ttl_ms"]=json!(ttl.saturating_sub(sample.at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64));
                    if sample.stale{capacity["value"]["stale"]=json!(true);}
                    result["capacities"][id.as_str()]=capacity;
                }
            }
        }
        if !warnings.is_empty()||!local_warning.is_empty(){
            result["warning"]=json!(warnings.into_iter().chain((!local_warning.is_empty()).then_some(local_warning)).collect::<Vec<_>>().join("；"));
        }
        Ok(result)
    }

    pub(super) fn cloud_binding(&self,id:&str,connection:&Value)->Result<(CloudRef,MemberRef,String)>{
        let reference=CloudRef::parse(id)?;
        let owner=reference.owner(&self.state)?;
        let (generation,peer)=self.peers.pairing(&owner.device)?;
        ensure!(connection.as_str()==Some(generation.as_str())&&peer["ssh_user"]==owner.account,
            "云盘连接已变化，请重新选择。");
        ensure!(self.dispatch_cap(&owner.device,"storage.remote-cloud.v1"),"目标节点尚不支持跨节点云盘。");
        Ok((reference,owner,generation))
    }

    pub(super) fn cloud_operation(&self,v:&Value)->Result<Value>{
        let action=v["action"].as_str().context("云盘操作无效。")?;
        let location=matches!(action,"storage-browse"|"storage-file-info"|"storage-file-read");
        if location && wsl_storage::peer_path(&v["location"]) {
            return self.wsl_read(v);
        }
        let selector=if location{&v["location"]["source"]}else{&v["remote"]};
        let Some(id)=selector.as_str().filter(|s|s.starts_with("cloud/"))else{return self.storage.operate(self,v);};
        let connection=if location{&v["location"]["connection"]}else{&v["connection"]};
        let (reference,owner,generation)=self.cloud_binding(id,connection)?;
        let mut request=v.clone();
        if location{
            request["location"]["source"]=json!(format!("remote/{}",reference.remote));
            request["location"].as_object_mut().context("云盘位置无效。")?.remove("connection");
        }else{
            request["remote"]=json!(reference.remote);
            request.as_object_mut().unwrap().remove("connection");
        }
        let mut result=manage::invoke(self,&owner.device,"cloud-route",
            &json!({"owner":owner,"remote":reference.remote,"revision":reference.revision,"request":request}),&json!(generation))?;
        if action!="storage-cloud-policy"{self.cloud_binding(id,connection)?;}
        if location{
            if result["location"].is_object(){result["location"]=v["location"].clone();}
            if action=="storage-browse"{result["connection"]=json!(generation);}
        }
        if matches!(action,"storage-cloud-policy"|"storage-cloud-capacity"){
            let mut cache=self.cloud_catalogs.samples.lock().unwrap();
            self.cloud_catalogs.epoch.fetch_add(1,Ordering::AcqRel);
            cache.remove(&owner.device);
        }
        Ok(result)
    }
}
