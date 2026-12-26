//! Controller-side selection and executor-side admission. The controller
//! publishes exactly one executor before issuing a possibly ambiguous RPC.
use super::*;
use crate::storage::{dispatch::Endpoint, dispatch_receipt::{self as receipts, Journal}, reservation::MemberRef};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::SystemTime};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    request_id: String,
    issued_at: i64,
    origin: MemberRef,
    executor: MemberRef,
    source: Endpoint,
    destination: Endpoint,
    directory: bool,
    selection: Value,
}

fn selection(v:&Value)->Value{
    let stable=|location:&Value|{
        let mut value=location.clone();
        if let Some(fields)=value.as_object_mut(){fields.remove("connection");}
        value
    };
    let mut selection=json!({"source":stable(&v["source"]),"destination":stable(&v["destination"]),"directory":v["directory"]});
    if v["executor_device"].is_string(){selection["executor_device"]=v["executor_device"].clone();}
    selection
}

fn task(s:&Submission)->Value{
    json!({"kind":"transfer","id":s.request_id,"owner_device":s.executor.device,"owner_account":s.executor.account,
        "owner_member":s.executor.member,"owner_incarnation":s.executor.incarnation})
}

fn dispatched(mut row:Value)->Result<(Submission,Value)>{
    let request=row.get_mut("request").context("派单回执缺少请求。")?.take();
    let s:Submission=serde_json::from_value(request)?;
    ensure!(s.selection.is_object() && ["source","destination"].iter().all(|key|
        s.selection[*key].is_null() || s.selection[*key].is_object()), "派单位置格式无效。");
    ensure!(row["result"].is_null() || row["result"].is_object(),"派单回执结果无效。");
    let mut record=row.get_mut("result").and_then(|result|result.get_mut("record"))
        .map(Value::take).unwrap_or_default();
    if !record.is_null(){
        ensure!(record["id"]==s.request_id && (record["phase"]=="running" || terminal_record(&record)),
            "派单任务编号或状态无效。");
    } else {
        record=json!({"id":s.request_id,"name":s.source.name,"created":s.issued_at,
            "directory":s.directory,"phase":if row["phase"]=="rejected"{"error"}else{"running"},
            "lifecycle":"dispatch_pending","error":row["result"]["error"]});
    }
    record["dispatch_phase"]=row["phase"].clone();
    if !terminal_record(&record)&&(row["result"]["stale"]==true||row["phase"]=="unknown"||row["phase"]=="pending"){
        record["lifecycle"]=json!("unknown");
        record["lifecycle_error"]=json!("远端回执尚未确认，保留任务编号以核实实际执行状态。");
    }
    if !terminal_record(&record) && row["result"]["review_required"]==true {
        record["phase"]=json!("unknown");
        record["lifecycle"]=json!("unknown");
        record["lifecycle_error"]=json!("派单已过期，执行端多次未返回任务记录。打开文件明细可再次核对。");
    }
    Ok((s,record))
}

fn needs_poll(row:&Value,now:i64)->bool{
    let result=&row["result"];
    result["review_required"]!=true && result["retry_at"].as_i64().is_none_or(|t| t<=now)
}

// Only positive evidence of an absent receipt counts. An offline peer, or a
// live worker running past the submission window, must continue to be tracked.
fn refresh_result(current:&Value,reply:&Result<Value>,now:i64)->Result<(String,Value)>{
    let issued=receipts::issued_at(&current["request"])?;
    let mut phase=current["phase"].as_str().unwrap_or("unknown").to_owned();
    let mut result=current["result"].clone();
    if !result.is_object(){result=json!({});}
    let absent=match reply {
        Ok(response)=>{
            let mut remote=response["result"].clone();
            if !remote.is_object(){remote=json!({});}
            if response["record"].is_object(){remote["record"]=response["record"].clone();}
            phase=response["phase"].as_str().unwrap_or("unknown").to_owned();
            if phase=="rejected" || remote["record"].is_object(){ return Ok((phase,remote)); }
            if !remote["error"].is_null(){result["error"]=remote["error"].clone();}
            true
        }
        // Older executors use this error instead of a structured receipt.
        Err(e)=>e.chain().any(|cause|cause.to_string().contains("尚未收到此派单。")),
    };
    result["stale"]=json!(true);
    if absent && issued<now && !receipts::fresh(issued,now) {
        let misses=result["misses"].as_u64().unwrap_or(0).saturating_add(1).min(3);
        result["misses"]=json!(misses);
        if misses==3 {
            phase="unknown".into();
            result["review_required"]=json!(true);
            result.as_object_mut().unwrap().remove("retry_at");
        } else {
            result["retry_at"]=json!(now.saturating_add(if misses==1 {15}else{60}));
        }
    }
    Ok((phase,result))
}

pub(super) fn terminal_record(v:&Value)->bool{
    matches!(v["phase"].as_str(),Some("complete"|"error"|"cancelled"))
}

// This cache is only a read model. Admission, retry and cancellation always
// consult the authoritative receipt under submission.lock, even on a cache hit.
#[derive(Default)]
pub(super) struct DispatchIndex {
    stamp: Option<SystemTime>,
    built: Option<Instant>,
    active: HashMap<String,Value>,
    recent: Vec<Value>,
    damaged: HashSet<String>,
}

fn receipt_order(row:&Value) -> std::cmp::Reverse<(i64,&str)> {
    std::cmp::Reverse((row["request"]["issued_at"].as_i64().unwrap_or_default(),
        row["request"]["request_id"].as_str().unwrap_or_default()))
}

impl DispatchIndex {
    fn insert(&mut self,id:&str,row:Value){
        self.damaged.remove(id);
        self.active.remove(id);
        self.recent.retain(|v|v["request"]["request_id"]!=id);
        if row["phase"]=="rejected" || terminal_record(&row["result"]["record"]) {
            let position=self.recent.partition_point(|v|receipt_order(v)<receipt_order(&row));
            if position<12 {
                self.recent.insert(position,row);
                self.recent.truncate(12);
            }
        } else { self.active.insert(id.to_owned(),row); }
    }

    fn recover(&mut self,journal:&Journal,now:i64,id:&str,row:Result<Option<Value>>){
        let row=row.and_then(|row| {
            if let Some(row)=&row {
                let (_,record)=dispatched(row.clone())?;
                if terminal_record(&record) && journal.remove_expired(id,row,now)? {
                    return Ok(None);
                }
            }
            Ok(row)
        });
        match row {
            Ok(Some(row))=>self.insert(id,row),
            Ok(None)=>{self.damaged.remove(id);}
            Err(_)=>{self.damaged.insert(id.to_owned());}
        }
    }

    fn sync(&mut self,journal:&Journal,now:i64)->Result<()> {
        // A different writer can atomically replace receipts. Rebuild on an
        // external change or during periodic expiry maintenance, not each poll.
        if self.stamp.is_none() || self.stamp!=journal.stamp()
            || self.built.is_none_or(|t| t.elapsed()>=Duration::from_secs(300)) {
            *self=Self::default();
            journal.visit(|id,row|{ self.recover(journal,now,id,row); Ok(()) })?;
            self.built=Some(Instant::now());
        } else {
            for id in self.damaged.clone() {
                self.recover(journal,now,&id,journal.get(&id));
            }
        }
        self.stamp=journal.stamp();
        Ok(())
    }

    fn publish<T>(&mut self,journal:&Journal,write:impl FnOnce()->Result<(Value,T)>)->Result<(Value,T)> {
        let current=self.stamp.is_some() && self.stamp==journal.stamp();
        let (row,value)=write()?;
        if current {
            self.insert(receipts::request_id(&row["request"])?,row.clone());
            self.stamp=journal.stamp();
        }
        Ok((row,value))
    }

    fn snapshot(&self,active_only:bool)->(Vec<Value>,usize) {
        let now=receipts::clock();
        let mut rows:Vec<_>=self.active.values().filter(|row| !active_only || needs_poll(row,now)).cloned().collect();
        if !active_only {rows.extend(self.recent.iter().cloned());}
        rows.sort_by(|a,b|receipt_order(a).cmp(&receipt_order(b)));
        (rows,self.damaged.len())
    }
}

impl Node {
    fn dispatch_rows(&self,active_only:bool)->Result<(Vec<Value>,usize)> {
        let journal=Journal::open(&self.state,true)?;
        let mut index=self.dispatch_index.lock().unwrap();
        index.sync(&journal,receipts::clock())?;
        drop(journal);
        Ok(index.snapshot(active_only))
    }

    fn update_dispatch(&self,journal:&Journal,id:&str,phase:&str,result:Value)->Result<Value>{
        self.dispatch_index.lock().unwrap()
            .publish(journal,||Ok((journal.update(id,phase,result)?,()))).map(|(row,_)|row)
    }

    pub(super) fn dispatch_cap(&self,id:&str,cap:&str)->bool{
        self.peers.pairing(id).is_ok_and(|(_,p)|{
            let info=p["result"].get("node").filter(|v|v.is_object()).unwrap_or(&p["last_node"]);
            info["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|v|v==cap))
        })
    }

    pub(super) fn dispatch_rpc(&self,owner:&MemberRef,op:&str,params:&Value)->Result<Value>{
        owner.check(&self.state)?;
        let (generation,entry)=self.peers.pairing(&owner.device)?;
        ensure!(entry["ssh_user"]==owner.account,"目标执行账户已变化。");
        manage::invoke(self,&owner.device,op,params,&json!(generation))
    }

    // Re-project a stable resource onto the access node's current connection.
    // A historical path cannot invalidate or act on a replacement enrollment.
    fn display_location(&self,endpoint:&Endpoint,selection:&Value)->Value{
        let mut location=selection.clone();
        let source=location["source"].as_str().unwrap_or("").to_owned();
        let valid=if source=="local"{
            MemberRef::local(&self.state).is_ok_and(|m|m==endpoint.owner)
        }else{
            endpoint.owner.check(&self.state).is_ok()
                && self.peers.pairing(&endpoint.owner.device).is_ok_and(|(generation,peer)|{
                    if peer["ssh_user"]!=endpoint.owner.account{return false;}
                    location["connection"]=json!(generation);
                    true
                })
        };
        if !valid{location["unavailable"]=json!(true);}
        location
    }

    fn project_dispatch(&self,s:&Submission,record:&mut Value){
        record["source"]=self.display_location(&s.source,&s.selection["source"]);
        record["destination"]=self.display_location(&s.destination,&s.selection["destination"]);
        let parent=s.selection["destination"]["path"].as_str().unwrap_or("");
        record["target"]=if s.selection["destination"]["source"]=="local"{
            json!(std::path::Path::new(parent).join(&s.source.name))
        }else{
            json!(if parent.is_empty(){s.source.name.clone()}else{format!("{}/{}",parent.trim_end_matches('/'),s.source.name)})
        };
        record["directory"]=json!(s.directory);
    }

    fn invalidate_dispatch(&self,s:&Submission){
        let mut record=json!({});
        self.project_dispatch(s,&mut record);
        if record["destination"]["unavailable"]!=true{self.storage.invalidate(&record);}
    }

    fn dispatch_result(&self,s:&Submission,row:&Value)->Value{
        json!({"job":s.request_id,"request_id":s.request_id,"issued_at":s.issued_at,
            "owner_device":s.executor.device,"owner":s.executor,"task":task(s),
            "dispatch_phase":row["phase"],"dispatch_error":row["result"]["error"]})
    }

    pub(super) fn dispatch_copy(&self,v:&Value)->Result<Value>{
        let local_copy=||self.storage.operate(self,v);
        let source=v["source"]["source"].as_str().context("无效的来源。")?;
        let destination=v["destination"]["source"].as_str().context("无效的目标。")?;
        let wsl = wsl_storage::peer_path(&v["source"]) || wsl_storage::peer_path(&v["destination"]);
        let physical=|s:&str|s=="local"||s.starts_with("peer/");
        let remote_cloud=source.starts_with("cloud/")||destination.starts_with("cloud/");
        let explicit=match v.get("executor_device").filter(|v|!v.is_null()){
            Some(v)=>Some(v.as_str().filter(|s|!s.is_empty()).context("指定执行节点无效。")?),
            None=>None,
        };
        ensure!(explicit.is_some()||v["executor_connection"].is_null(),"指定执行连接必须绑定执行节点。");
        let native = storage::native_peer::member(self, &v["source"])?.is_some()
            || storage::native_peer::member(self, &v["destination"])?.is_some();
        if native {
            ensure!(explicit.is_none() || explicit == Some("local"),
                "原生文件任务由当前桌面执行，请在所选执行端提交。");
            ensure!(v["executor_connection"].is_null() && v["issued_at"].is_null(),
                "原生文件任务保留原 request_id，不使用远端路径派单编号。");
            return local_copy();
        }
        if explicit==Some("local"){
            ensure!(!wsl,"远端 WSL 路径只能在所属 Windows 节点上执行复制。");
            ensure!(v["executor_connection"].is_null()&&v["request_id"].is_null()&&!remote_cloud,
                "本机执行不应携带远端派单编号或连接，也不能借用远端云盘凭据。");
            return local_copy();
        }
        if remote_cloud{
            ensure!((physical(source)||source.starts_with("cloud/"))&&(physical(destination)||destination.starts_with("cloud/")),
                "不同节点上的云盘之间暂不支持直接复制。");
        }else if !physical(source)||!physical(destination)||(destination=="local"&&explicit.is_none()&&!wsl){
            ensure!(!wsl,"远端 WSL 路径和本机云盘无法由同一节点访问。");
            ensure!(explicit.is_none()&&v["request_id"].is_null(),"此复制使用本地执行路径，不支持远端执行节点或派单编号。");
            return local_copy();
        }
        let origin=match MemberRef::local(&self.state){Ok(m)=>m,Err(_)=>{
            ensure!(!wsl&&!remote_cloud&&explicit.is_none()&&v["request_id"].is_null(),"当前未加入织域，无法提交远端派单。");return local_copy();
        }};
        let supplied=v.get("request_id").filter(|v|!v.is_null());
        let id=match supplied{
            Some(v)=>v.as_str().filter(|s|receipts::valid_id(s)).context("派单 request_id 无效。")?.to_owned(),
            None=>match v["assigned_id"].as_str(){Some(id) if receipts::valid_id(id)=>id.to_owned(),_=>storage::rclone::token()?}
        };
        let stage=self.storage.starts.enter(&id);
        let issued=if supplied.is_some(){receipts::issued_at(v)?}else{receipts::clock()};
        if supplied.is_some(){
            let prior=Journal::open(&self.state,true)?.get(&id)?;
            if let Some(row)=prior{
                let (s,_)=dispatched(row.clone())?;
                ensure!(s.origin==origin&&s.issued_at==issued&&s.selection==selection(v),"同一派单请求已变更。");
                // An explicit same-ID retry is allowed on this protocol.
                // Never re-run selection, refresh its timestamp or replay a
                // legacy write. The receiver's journal is the start gate.
                if matches!(row["phase"].as_str(),Some("pending"|"unknown"))
                    &&receipts::fresh(s.issued_at,receipts::clock())
                    &&self.dispatch_cap(&s.executor.device,"storage.dispatch.v1"){
                    return self.submit_dispatch(&s,&row["request"]);
                }
                return Ok(self.dispatch_result(&s,&row));
            }
        }
        let peer_ids=[source,destination].into_iter().filter_map(|s|s.strip_prefix("peer/")).collect::<Vec<_>>();
        // Mixed-version peers stay on the original controller-side path.
        if !peer_ids.iter().all(|id|self.dispatch_cap(id,"storage.dispatch.v1")){
            ensure!(!wsl&&!remote_cloud&&explicit.is_none()&&supplied.is_none(),"参与节点缺少远端派单能力，请更新后重新探测。");
            return local_copy();
        }
        // Resolve paths that require a specific executor before any physical path proofs.
        let owned_endpoint=|location:&Value,write:bool|->Result<Option<Endpoint>>{
            if wsl_storage::peer_path(location){ return self.wsl_endpoint(location).map(Some); }
            let Some(id)=location["source"].as_str().filter(|s|s.starts_with("cloud/"))else{return Ok(None);};
            let (reference,owner,_)=self.cloud_binding(id,&location["connection"])?;
            Ok(Some(Endpoint::cloud(&reference,owner,location,write)?))
        };
        let owned_source=owned_endpoint(&v["source"],false)?;
        let owned_destination=owned_endpoint(&v["destination"],true)?;
        if let (Some(a),Some(b))=(&owned_source,&owned_destination){
            ensure!(a.owner==b.owner,"两个位置需要由不同节点执行，无法直接复制。");
        }
        stage.at("确认两端路径");
        for id in &peer_ids{storage::runtime::Host::connect_ahead(self,id);}
        let selected=(||->Result<(Endpoint,Endpoint)>{
            let from=||match owned_source{Some(ep)=>Ok(ep),None=>self.storage.dispatch_endpoint(self,&v["source"],false,&origin)};
            let to=||match owned_destination{Some(ep)=>Ok(ep),None=>self.storage.dispatch_endpoint(self,&v["destination"],true,&origin)};
            // Two devices answer independently. One device has one session.
            if peer_ids.len()==2 && peer_ids[0]!=peer_ids[1]{
                return thread::scope(|scope|{
                    let to=scope.spawn(to);
                    let from=from();
                    let to=to.join().map_err(|_|anyhow::anyhow!("路径检查失败。"))?;
                    Ok((from?,to?))
                });
            }
            Ok((from()?,to()?))
        })();
        let (from,to)=match selected{
            Ok(pair)=>pair,
            Err(e) if !wsl&&!remote_cloud&&explicit.is_none()&&supplied.is_none()=>{
                // Legacy execution still passes the original copy admission,
                // including all applicable D1 resource/permission checks.
                let mut result=local_copy().with_context(||format!("原路径不能转换为远端派单：{e}"))?;
                result["dispatch_fallback"]=json!([e.to_string()]);
                return Ok(result);
            }
            Err(e)=>return Err(e),
        };
        let directory=v["directory"].as_bool().context("请选择要复制的文件或目录。")?;
        let mut failures=Vec::new();
        // Target pull is preferred, then source push. No network copy is
        // attempted during preparation and no alternate executor is chosen
        // once the outbound journal has been published.
        let chosen=if let Some(device)=explicit{
            ensure!(device!=origin.device,"指定本机执行请使用 local。");
            let selected=mesh::active(&self.state)?.iter().find(|p|p.endpoint==device).map(MemberRef::from)
                .context("指定执行节点不是现役成员。")?;
            let (generation,peer)=self.peers.pairing(device)?;
            ensure!(v["executor_connection"]==generation&&peer["ssh_user"]==selected.account,"指定执行节点连接已变化。");
            ensure!(self.dispatch_cap(device,"storage.explicit-dispatch.v1"),"指定执行节点尚不支持此派单方式。");
            for ep in [&from,&to]{
                ensure!((ep.cloud.is_none()&&!ep.wsl)||ep.owner==selected,"云盘或 WSL 任务必须在所属节点执行。");
            }
            Some(selected)
        }else{None};
        let executors=if let Some(executor)=&chosen{vec![executor]}else if from.cloud.is_some()||from.wsl{vec![&from.owner]}else if to.cloud.is_some()||to.wsl{vec![&to.owner]}else{vec![&to.owner,&from.owner]};
        for executor in executors{
            if executor==&origin{continue;}
            let s=Submission{request_id:id.clone(),issued_at:issued,origin:origin.clone(),executor:executor.clone(),
                source:from.clone(),destination:to.clone(),directory,selection:selection(v)};
            let envelope=serde_json::to_value(&s)?;
            stage.at("询问执行节点");
            let prepare=self.dispatch_rpc(executor,"transfer-prepare",&json!({"submission":envelope}));
            match prepare{
                Ok(r) if r["ready"]==true=>(),
                Ok(r)=>{failures.push(r["error"].as_str().unwrap_or("执行端未就绪。").to_owned());continue;}
                Err(e)=>{failures.push(e.to_string());continue;}
            }
            stage.check()?;
            stage.at("提交任务");
            let journal=Journal::open(&self.state,true)?;
            let (row,new)=self.dispatch_index.lock().unwrap()
                .publish(&journal,||journal.begin(&envelope,receipts::clock()))?;
            drop(journal);
            if !new{return Ok(self.dispatch_result(&s,&row));}
            return self.submit_dispatch(&s,&envelope);
        }
        // The original local-to-remote copy is already a source push; keep
        // that valid route when the destination cannot pull from this node.
        ensure!(!wsl&&!remote_cloud&&explicit.is_none()&&supplied.is_none(),"没有可确认的远端执行路线：{}",failures.join("；"));
        if source=="local"{return local_copy();}
        // A controller not owning either endpoint can still execute the old
        // route; D1 supplies grants wherever the owners support them.
        let mut result=local_copy().with_context(||format!("目标拉取及来源推送均不可用：{}",failures.join("；")))?;
        result["dispatch_fallback"]=json!(failures);
        Ok(result)
    }

    fn submit_dispatch(&self,s:&Submission,envelope:&Value)->Result<Value>{
        let result=self.dispatch_rpc(&s.executor,"transfer-submit",&json!({"submission":envelope}));
        let (phase,result)=match result{
            Ok(reply) if matches!(reply["phase"].as_str(),Some("accepted"|"rejected"))=>{
                let phase=reply["phase"].as_str().unwrap().to_owned();
                let mut result=reply["result"].clone();
                if !result.is_object(){result=json!({});}
                if reply["record"].is_object(){result["record"]=reply["record"].clone();}
                (phase,result)
            }
            Ok(_)=>("unknown".into(),json!({"error":"执行回执尚未确认。"})),
            Err(e)=>("unknown".into(),json!({"error":e.to_string()})),
        };
        let journal=Journal::open(&self.state,true)?;
        let current=journal.get(&s.request_id)?.context("派单回执不存在。")?;
        let row=if terminal_record(&current["result"]["record"])||current["phase"]=="rejected"{
            current
        }else if current["phase"]=="accepted"&&phase=="unknown" {
            current
        }else{self.update_dispatch(&journal,&s.request_id,&phase,result)?};
        drop(journal);
        if row["phase"]!="rejected"{self.invalidate_dispatch(s);}
        return Ok(self.dispatch_result(s,&row));
    }

    /// The checks of an executor need up to three connections to the other
    /// device. Open them together, not each in front of its first use.
    fn dispatch_connect(&self,s:&Submission){
        if MemberRef::local(&self.state).ok().as_ref()!=Some(&s.executor)||s.origin.check(&self.state).is_err(){return;}
        for endpoint in [&s.source,&s.destination]{
            if endpoint.owner!=s.executor&&endpoint.owner.check(&self.state).is_ok(){
                storage::runtime::Host::connect_ahead(self,&endpoint.owner.device);
            }
        }
        if s.source.owner!=s.executor&&s.source.cloud.is_none()&&!s.source.wsl{
            if let Some(node)=self.this.upgrade(){
                let source=s.source.clone();
                thread::spawn(move||{let _=node.storage.dispatch_reader(node.as_ref(),&source);});
            }
        }
    }

    fn dispatch_validate(&self,s:&Submission)->Result<Value>{
        ensure!(receipts::valid_id(&s.request_id),"无效的派单编号。");
        let local=MemberRef::local(&self.state)?;
        ensure!(local==s.executor&&(s.source.owner==local||s.destination.owner==local||s.selection["executor_device"]==local.device),"派单与本机执行身份不匹配。");
        s.origin.check(&self.state)?;
        for endpoint in [&s.source,&s.destination]{
            if endpoint.wsl {
                ensure!(endpoint.owner==local,"WSL 路径必须由所属节点操作。");
                wsl_storage::check_path(&self.state,&endpoint.native)?;
            }
            if endpoint.cloud.is_some(){
                ensure!(endpoint.owner==local,"云盘凭据及流量账本必须留在执行节点。");
            }
        }
        let source=self.storage.dispatch_location(self,&s.source,&local,false)?;
        let destination=self.storage.dispatch_location(self,&s.destination,&local,true)?;
        Ok(json!({"action":"storage-copy","source":source,"destination":destination,"directory":s.directory}))
    }

    fn dispatch_inbound(&self,s:&Submission,row:&Value)->Result<Value>{
        let record=self.storage.task_snapshot(&s.request_id)?.filter(|j|storage::dispatch::matches_dispatch(j,row));
        let mut result=row.clone();
        if let Some(record)=record{
            result["phase"]=json!("accepted");
            result["record"]=record;
        }else if row["result"]["record"].is_object(){
            result["record"]=row["result"]["record"].clone();
        }
        Ok(result)
    }

    pub(super) fn dispatch_receive(&self,op:&str,p:&Value)->Result<Value>{
        if op=="storage-transfer-receipt"{
            let id=receipts::request_id(p)?;
            let Some(row)=Journal::open(&self.state,false)?.get(id)? else {
                let origin:MemberRef=serde_json::from_value(p["origin"].clone())?;
                origin.check(&self.state)?;
                ensure!(serde_json::from_value::<MemberRef>(p["executor"].clone())?==MemberRef::local(&self.state)?, "派单回执身份不匹配。");
                return Ok(json!({"phase":"unknown","missing":true}));
            };
            let s:Submission=serde_json::from_value(row["request"].clone())?;
            ensure!(s.origin==serde_json::from_value::<MemberRef>(p["origin"].clone())?&&s.executor==serde_json::from_value::<MemberRef>(p["executor"].clone())?&&s.executor==MemberRef::local(&self.state)?,"派单回执身份不匹配。");
            s.origin.check(&self.state)?;
            return self.dispatch_inbound(&s,&row);
        }
        let s:Submission=serde_json::from_value(p["submission"].clone())?;
        if op=="storage-transfer-prepare"{
            self.dispatch_connect(&s);
            self.dispatch_validate(&s)?;
            return Ok(json!({"ready":true}));
        }
        ensure!(op=="storage-transfer-submit","未知派单操作。");
        // An existing receipt must win over changed paths or pairings. It
        // never authorizes a second worker after a lost reply.
        ensure!(s.executor==MemberRef::local(&self.state)?,"执行节点已变化。");
        s.origin.check(&self.state)?;
        let journal=Journal::open(&self.state,false)?;
        if journal.get(&s.request_id)?.is_none(){
            ensure!(!self.state.join("storage-transfers").join(&s.request_id).exists(),"执行端已有相同编号的其他复制任务。");
        }
        let (row,new)=journal.begin(&p["submission"],receipts::clock())?;
        drop(journal);
        if !new{return self.dispatch_inbound(&s,&row);}
        let started=self.dispatch_validate(&s).and_then(|request|self.storage.copy_submitted(self,&request,&s.request_id));
        let (phase,result)=match started{
            Ok(v)=>("accepted",v),
            Err(e)=>("rejected",json!({"error":e.to_string()})),
        };
        let journal=Journal::open(&self.state,false)?;
        let current=journal.get(&s.request_id)?.context("派单回执不存在。")?;
        // A fast worker can finish before the submission RPC returns.
        let row=if current["result"]["record"].is_object(){current}else{journal.update(&s.request_id,phase,result)?};
        drop(journal);
        self.dispatch_inbound(&s,&row)
    }

    fn refresh_dispatch_row(&self,row:&Value,reachable:bool)->Result<()>{
        let s:Submission=serde_json::from_value(row["request"].clone())?;
        let reply=if reachable{self.dispatch_rpc(&s.executor,"transfer-receipt",&json!({"request_id":s.request_id,"origin":s.origin,"executor":s.executor}))}else{Err(anyhow::anyhow!("执行节点暂不可达。"))};
        let journal=Journal::open(&self.state,true)?;
        if let Some(current)=journal.get(&s.request_id)? {
            if terminal_record(&current["result"]["record"]) || current["phase"]=="rejected" {return Ok(())}
            let (phase,result)=refresh_result(&current,&reply,receipts::clock())?;
            if current["phase"]!=phase || current["result"]!=result {
                let terminal=terminal_record(&result["record"]);
                self.update_dispatch(&journal,&s.request_id,&phase,result)?;
                drop(journal);
                if terminal {self.invalidate_dispatch(&s);}
            }
        }
        Ok(())
    }
    pub(super) fn refresh_dispatches(&self)->Result<()>{
        let (pending,_)=self.dispatch_rows(true)?;
        if pending.is_empty() { return Ok(()); }
        let peers=self.peers.storage_peers();
        for group in pending.chunks(4){
            thread::scope(|scope|{
                let work=group.iter().map(|row|{
                    let owner=&row["request"]["executor"];
                    let reachable=peers.iter().any(|p|owner["device"]==p.endpoint&&p.status!="offline");
                    scope.spawn(move||self.refresh_dispatch_row(row,reachable))
                }).collect::<Vec<_>>();
                for worker in work {let _=worker.join();}
            });
        }
        Ok(())
    }

    pub(super) fn dispatch_view(&self)->Result<Value>{
        let mut status=self.storage.status()?;
        if !self.state.join("storage-dispatch-out").is_dir(){return Ok(status);}
        let jobs=status["jobs"].as_array_mut().context("复制状态格式无效。")?;
        let peers=self.peers.storage_peers();
        let (rows,mut damaged)=match self.dispatch_rows(false) {
            Ok(view)=>view,
            Err(error)=>{
                status["dispatch_warning"]=json!(format!("远端派单列表暂不可用：{error}。请勿重复提交。"));
                return Ok(status);
            }
        };
        for row in rows {
            let Ok((s,mut record))=dispatched(row) else {damaged+=1;continue};
            self.project_dispatch(&s,&mut record);
            record["owner_device"]=json!(s.executor.device);
            record["owner"]=serde_json::to_value(&s.executor)?;
            record["owner_name"]=json!(peers.iter().find(|p|p.endpoint==s.executor.device).map(|p|p.name.clone()).unwrap_or_else(||s.executor.device.chars().take(8).collect()));
            jobs.push(record);
        }
        if damaged>0 {
            status["dispatch_warning"]=json!(format!("{damaged} 条远端派单回执无法读取，请核对原任务，避免重复提交。"));
        }
        Ok(status)
    }

    /// The last known state of a copy that this node handed to another one.
    pub(super) fn dispatched_copy(&self,id:&str)->Result<Option<Value>>{
        if !self.state.join("storage-dispatch-out").is_dir(){return Ok(None);}
        let Some(row)=Journal::open(&self.state,true)?.get(id)? else{return Ok(None);};
        let (s,mut record)=dispatched(row)?;
        self.project_dispatch(&s,&mut record);
        record["task_owner"]=serde_json::to_value(&s.executor)?;
        Ok(Some(record))
    }

    pub(super) fn dispatch_access(&self,op:&str,v:&Value)->Result<Value>{
        let id=v["job"].as_str().filter(|s|receipts::valid_id(s)).context("复制任务编号无效。")?;
        if v["task_scope"]=="local"{return self.storage.operate(self,v);}
        if self.state.join("storage-dispatch-out").is_dir(){
            let row=Journal::open(&self.state,true)?.get(id)?;
            if let Some(row)=row{
                let s:Submission=serde_json::from_value(row["request"].clone())?;
                ensure!(v["task_scope"]=="remote"||!v["owner"].is_null()||!self.state.join("storage-transfers").join(id).exists(), "同编号存在本机及远端任务，请提供任务所属节点。");
                if !v["owner"].is_null(){ensure!(v["owner"]==serde_json::to_value(&s.executor)?,"复制任务所属节点已变化。");}
                if op=="storage-results" && row["result"]["review_required"]==true {
                    self.refresh_dispatch_row(&row,true)?;
                }
                let mut params=json!({"job":id});
                if self.dispatch_cap(&s.executor.device,"storage.task-ref.v1"){params["owner"]=serde_json::to_value(&s.executor)?;}
                return if op=="storage-cancel"{
                    self.dispatch_rpc(&s.executor,"transfer-cancel",&params)
                }else{
                    params["offset"]=json!(v["offset"].as_u64().unwrap_or(0));
                    self.dispatch_rpc(&s.executor,"transfer-results",&params)
                };
            }
        }
        ensure!(v["task_scope"]!="remote","找不到原远端派单记录。");
        self.storage.operate(self,v)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn expired_missing_receipts_back_off_and_manual_progress_resumes_tracking() -> Result<()> {
        let issued=1_000_000;
        let now=issued+24*60*60+301;
        let mut row=json!({"request":{"issued_at":issued},"phase":"pending"});
        let missing=Ok(json!({"phase":"unknown","missing":true}));
        assert!(refresh_result(&row,&missing,issued)?.1["misses"].is_null());
        assert!(refresh_result(&row,&Err(anyhow::anyhow!("offline")),now)?.1["misses"].is_null());
        for time in [now,now+15,now+75] {
            assert!(needs_poll(&row,time));
            let (phase,result)=refresh_result(&row,&missing,time)?;
            row["phase"]=json!(phase);
            row["result"]=result;
            assert!(!needs_poll(&row,time+2));
        }
        assert_eq!(row["phase"],"unknown");
        assert!(!needs_poll(&row,now+86400));
        assert!(!terminal_record(&row["result"]["record"]));
        let live=Ok(json!({"phase":"accepted","record":{"phase":"running","bytes":1234}}));
        row["result"]=refresh_result(&row,&live,now+86400)?.1;
        assert!(needs_poll(&row,now+86400));
        assert_eq!(row["result"]["record"]["bytes"],1234);
        Ok(())
    }

    #[test]
    fn damaged_receipts_do_not_block_the_recent_or_active_index() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let journal=Journal::open(temp.path(),true)?;
        let dir=temp.path().join("storage-dispatch-out");
        let owner=json!({"device":"d","member":"m","incarnation":"i","account":"a"});
        let endpoint=json!({"owner":owner,"native":"a","wire":"a","name":"a"});
        let now=1_000_000;
        let mut index=DispatchIndex::default();
        for i in 0..1002 {
            let id=format!("{i:032x}");
            let request=json!({"request_id":id,"issued_at":now-i,"origin":owner,"executor":owner,
                "source":endpoint,"destination":endpoint,"directory":false,"selection":{}});
            let phase=if i>=1000 {"running"} else {"complete"};
            let row=json!({"phase":"accepted","request":request,"result":{"record":{"id":id,"phase":phase}}});
            fs::write(dir.join(format!("{id}.json")),serde_json::to_vec(&row)?)?;
        }
        let bad="a".repeat(32);
        let path=dir.join(format!("{bad}.json"));
        fs::write(&path,b"{")?;
        index.sync(&journal,now)?;
        let built=index.built;
        let (rows,damaged)=index.snapshot(false);
        assert_eq!((rows.len(),damaged),(14,1));
        assert_eq!(rows[11]["request"]["issued_at"],now-11);
        assert_eq!(index.snapshot(true).0.len(),2);
        let request=json!({"request_id":bad,"issued_at":now});
        assert!(journal.begin(&request,now).is_err());
        assert_eq!(fs::read(&path)?,b"{");
        index.sync(&journal,now)?;
        assert_eq!(built,index.built);
        let id=format!("{:032x}",1001);
        index.publish(&journal,||Ok((journal.update(&id,"rejected",json!({}))?,())))?;
        index.sync(&journal,now)?;
        assert_eq!(built,index.built);
        assert_eq!(index.snapshot(true).0.len(),1);
        let mut repaired=rows[0].clone();
        repaired["request"]["request_id"]=json!(bad);
        repaired["result"]["record"]["id"]=json!(bad);
        fs::write(&path,serde_json::to_vec(&repaired)?)?;
        index.sync(&journal,now)?;
        assert_eq!(index.snapshot(false).1,0);
        Ok(())
    }

    #[test]
    fn selection_does_not_depend_on_pairing_generation(){
        let mut v=json!({"source":{"source":"peer/a","path":"/a","connection":"old"},"destination":{"source":"peer/b","path":"/b","connection":"old"},"directory":false});
        let old=selection(&v);
        v["source"]["connection"]=json!("new");
        assert_eq!(old,selection(&v));
        v["source"]["path"]=json!("/another");
        assert_ne!(old,selection(&v));
    }
}
