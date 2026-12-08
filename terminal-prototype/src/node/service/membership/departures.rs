//! Persist a self-removal until every remaining recipient has accepted it. A
//! later enrollment may replace the local profile and ledger before delivery.
use super::*;
use serde::{Serialize, Deserialize};

#[derive(Serialize, Deserialize)]
pub(super) struct Departure {
    domain: String,
    local: mesh::Profile,
    proof: Value,
    recipients: Vec<mesh::Profile>,
}
impl Node {
    fn departure_dir(&self)->PathBuf {self.state.join("mesh/departures")}
    pub(super) fn queue_previous_exits(&self) -> Result<()> {
        let _projection = self.fabric.projection.lock().unwrap();
        let Some((domain, active, history, _)) = mesh::roster(&self.state)? else {return Ok(())};
        let Some(current) = mesh::current_profile(&self.state)? else { return Ok(()); };
        for local in history.iter().filter(|p|p.endpoint == current.endpoint && !active.iter().any(|a|a.same_enrollment(p))) {
            self.queue_leave(local, &domain, &active)?;
        }
        Ok(())
    }
    pub(super) fn queue_leave(&self,local:&mesh::Profile,domain:&str,active:&[mesh::Profile])->Result<()> {
        let path=self.departure_dir().join(format!("{}.json",local.incarnation));
        if path.try_exists()? {return Ok(());}
        let Some(proof)=mesh::self_departure_proof(&self.state,local)? else {return Ok(())};
        let departure=Departure{domain:domain.to_owned(),local:local.clone(),proof,
            recipients:active.iter().filter(|p|p.member!=local.member).cloned().collect()};
        crate::node::private_directory(&self.departure_dir())?;
        let value=if departure.recipients.is_empty(){json!({"complete":true})}else{serde_json::to_value(departure)?};
        write_json(&path,&value)?;
        *self.fabric.departures.lock().unwrap()=None;
        Ok(())
    }
    pub(super) fn departures(&self)->Result<BTreeMap<String,(PathBuf,String)>> {
        let mut cache=self.fabric.departures.lock().unwrap();
        if let Some(cached)=cache.as_ref(){return Ok(cached.clone());}
        let mut result=BTreeMap::new();
        let dir=self.departure_dir();
        if !dir.try_exists()? {*cache=Some(result.clone()); return Ok(result);}
        for file in fs::read_dir(dir)? {
            let path=file?.path();
            if path.extension().is_none_or(|ext|ext!="json") {continue;}
            let data=json_file(&path)?;
            if data["complete"]==true {continue;}
            let d:Departure=serde_json::from_value(data)?;
            for target in d.recipients {
                result.insert(format!("exit/{}/{}",d.local.incarnation,target.endpoint),(path.clone(),target.endpoint));
            }
        }
        *cache=Some(result.clone());
        Ok(result)
    }
    pub(super) fn deliver_departure(&self,path:&Path,endpoint:&str)->Result<()> {
        let mut d:Departure=serde_json::from_value(json_file(path)?)?;
        let target=d.recipients.iter().find(|p|p.endpoint==endpoint).context("退域通知收件人已更新。")?;
        self.gateway.deliver_leave(&d.local,target,&d.domain,&d.proof)?;
        d.recipients.retain(|p|p.endpoint!=endpoint);
        let data=if d.recipients.is_empty(){json!({"complete":true})}else{serde_json::to_value(d)?};
        write_json(path,&data)?;
        *self.fabric.departures.lock().unwrap()=None;
        Ok(())
    }
}
