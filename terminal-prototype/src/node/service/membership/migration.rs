//! Bootstrap from the pre-upgrade SSH owner connections. Each reachable
//! legacy cohort can start independently. A signed union survives either
//! originating endpoint going offline, including on one-way legacy links.
use super::*;

impl Node {
    fn legacy_key(&self,id:&str,key:&Value)->Result<()> {
        let Some(raw)=key.as_str() else{return Ok(())};
        let fields:Vec<_>=raw.split_whitespace().take(2).collect();
        if fields.len()!=2 || fields[0]!="ssh-ed25519" || fields[1].len()>1024 {return Ok(())}
        let _guard=self.fabric.projection.lock().unwrap();
        let path=self.state.join("mesh/legacy-keys.json");
        crate::node::private_directory(path.parent().unwrap())?;
        let mut keys:BTreeMap<String,String>=if path.try_exists()? {serde_json::from_value(json_file(&path)?)?}else{BTreeMap::new()};
        if keys.insert(id.into(),fields.join(" ")).as_deref()!=Some(&fields.join(" ")) {write_json(&path,&json!(keys))?;}
        Ok(())
    }
    fn migration_domain(&self) -> Result<String> {
        if let Some(domain) = mesh::domain(&self.state)? {
            let member = mesh::local_member(&self.state)?;
            ensure!(mesh::active(&self.state)?.iter().any(|p| p.member == member),
                "本机已退出织域，旧连接不能自动恢复成员身份。");
            return Ok(domain);
        }
        self.mesh_ingress()?;
        mesh::seed(&self.state, &self.mesh_profile()?)?;
        self.apply_mesh()?;
        mesh::domain(&self.state)?.context("无法建立迁入织域。")
    }

    pub(super) fn legacy_mesh_operation(&self, op: &str, v: &Value) -> Result<Value> {
        if op == "mesh-migrate-status" {
            return Ok(json!({"migration":1,"key":self.local()?["ssh_public_key"]}));
        }
        let endpoint = str_field(v, "endpoint")?;
        let target_domain = str_field(v, "domain")?;
        ensure!(endpoint.len()==64 && endpoint.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && endpoint!=self.membership_identity(), "原连接设备身份无效。");
        if !self.legacy_allowed_peer(endpoint) {
            // With a one-way v1 connection only the initiator has an endpoint
            // row. Its owner-account SSH management call is the trust boundary
            // on an unmigrated receiver; record this single in-flight endpoint
            // before switching roost, in case that interrupts the reply.
            ensure!(mesh::domain(&self.state)?.is_none() && !self.mesh_mode.load(Ordering::Acquire),
                "目标不在升级前的可信连接中。");
            let key=str_field(v,"key")?;
            let mut fields=key.split_ascii_whitespace();
            ensure!(fields.next()==Some("ssh-ed25519") && fields.next().is_some_and(|x|x.len()==68),
                "原连接的 SSH 身份无效。");
            self.legacy_key(endpoint,&v["key"])?;
            self.fabric.inbound.lock().unwrap().insert(endpoint.into());
        }
        ensure!(!mesh::known(&self.state, endpoint)?
            || mesh::active(&self.state)?.iter().any(|p| p.endpoint == endpoint),
            "旧连接不能恢复已退役的成员。");
        let domain = self.migration_domain()?;
        self.legacy_key(endpoint, &v["key"])?;
        if domain == target_domain {
            return Ok(json!({"proof":mesh::export(&self.state)?}));
        }
        mesh::migration_consent(&self.state, target_domain)
    }

    fn legacy_rpc(&self, id: &str, user: &str, token: &str, op: &str, params: Value) -> Result<Value> {
        let req = json!({"recipient":id,"account":user,"operation":op,"params":params});
        let (status, result) = self.peers.control(id, user, token, &req)?;
        ensure!(status == 200 && result["endpoint"] == id, "目标账户尚未接受织域迁入。");
        ensure!(result["result"].get("error").is_none(), "原连接迁入失败。");
        Ok(result["result"].clone())
    }

    pub(super) fn migrate_peer(&self, id: &str) -> Result<()> {
        ensure!(self.legacy_candidates().iter().any(|e|e==id), "设备不在升级前的连接中。");
        let (token, row) = self.peers.pairing(id)?;
        ensure!(row["mesh_incarnation"].is_null(), "设备已完成迁入。");
        ensure!(row["result"]["node"]["mesh_migration_version"] == 1,
            "目标离线或尚未升级到支持织域迁入的版本。");
        let user = str_field(&row,"ssh_user")?;
        let info = self.legacy_rpc(id,user,&token,"legacy-mesh-status",json!({}))?;
        ensure!(info["migration"] == 1, "目标不支持此版本的成员迁入。");
        self.legacy_key(id,&info["key"])?;
        let domain = self.migration_domain()?;
        let own = self.mesh_profile()?;
        let response = self.legacy_rpc(id,user,&token,"legacy-mesh-offer",json!({
            "domain":domain, "endpoint":own.endpoint, "key":self.local()?["ssh_public_key"]
        }))?;
        let (current, _) = self.peers.pairing(id)?;
        ensure!(current == token, "迁入期间原连接身份发生变化。");
        if response["proof"]["domain"] == domain {
            ensure!(mesh::standalone_active(&response["proof"])?.iter().any(|p|p.endpoint==id),
                "原连接目标不是当前有效成员。");
            mesh::merge(&self.state,&response["proof"])?;
        } else {
            mesh::unify_migration(&self.state,&response,id)?;
        }
        self.apply_mesh()?;
        // If delivery fails, the committed roster is retained. The scheduler
        // now retries via the authenticated membership channel, never raw SSH.
        self.gateway.sync(self,id)
    }
}
