//! Bootstrap from the pre-upgrade SSH owner connections. Each reachable
//! legacy cohort can start independently. A signed union survives either
//! originating endpoint going offline, including on one-way legacy links.
use super::*;

impl Node {
    pub(crate) fn permits_legacy_key(&self, endpoint: &str, key: &str) -> Result<bool> {
        let view = self.fabric.view.lock().unwrap();
        let joined = view["domain"].is_string() && view["unavailable"] != true && view["conflicted"] != true;
        drop(view);
        if !joined || endpoint == self.membership_identity() || mesh::known(&self.state, endpoint)? ||
            !self.fabric.unlabelled.lock().unwrap().contains(key) { return Ok(false); }
        // Once a legacy key was associated with an endpoint, it cannot identify
        // a different returning device after the first endpoint has retired.
        let old = mesh_keys::load_legacy(&self.state.join("mesh/legacy-keys.json"))?;
        Ok(!old.iter().any(|(id, keys)| id != endpoint && keys.contains(key)))
    }

    pub(crate) fn verified_legacy_stream(&self, endpoint: &str, key: &str) {
        let now = Instant::now();
        let mut verified = self.fabric.verified.lock().unwrap();
        verified.retain(|_, (_, expiry)| *expiry > now);
        verified.insert(endpoint.to_owned(), (key.to_owned(), now + Duration::from_secs(120)));
    }

    fn legacy_key(&self,id:&str,key:&Value)->Result<()> {
        let Some(raw) = key.as_str().filter(|k| !k.trim().is_empty()) else { return Ok(()); };
        let key = crate::node::transport::invitation_key(raw)?;
        let mut projection = self.fabric.projection.lock().unwrap();
        let path = self.state.join("mesh/legacy-keys.json");
        crate::node::private_directory(path.parent().unwrap())?;
        let mut keys = mesh_keys::load_legacy(&path)?;
        if keys.entry(id.to_owned()).or_default().insert(key) {
            *projection = None;
            write_json(&path, &json!(keys))?;
        }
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

    pub(super) fn check_migration_authorization(&self) -> Result<()> {
        let result = mesh_keys::migration_ready(&self.state);
        *self.fabric.migration_authorization.lock().unwrap() = result.as_ref().err().map(|e|
            format!("原连接暂保留，无法迁入织域：{e}"));
        result
    }

    pub(super) fn legacy_mesh_operation(&self, op: &str, v: &Value) -> Result<Value> {
        self.check_migration_authorization()?;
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
            let key=crate::node::transport::invitation_key(str_field(v,"key")?)?;
            let verified = self.fabric.verified.lock().unwrap().get(endpoint)
                .is_some_and(|(old,expires)| *old == key && *expires > Instant::now());
            ensure!(verified || (mesh::domain(&self.state)?.is_none() && !self.mesh_mode.load(Ordering::Acquire)),
                "目标不在升级前的可信连接中。");
            self.legacy_key(endpoint,&v["key"])?;
            if !verified { self.fabric.inbound.lock().unwrap().insert(endpoint.into()); }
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
        let (status, result, _) = self.peers.control(id, user, token, &req)?;
        if status != 200 {
            bail!("{}", result["error"].as_str().unwrap_or("目标账户尚未接受织域迁入。"));
        }
        ensure!(result["endpoint"] == id, "织域迁入响应来自其他设备。");
        ensure!(result["result"].get("error").is_none(), "原连接迁入失败。");
        Ok(result["result"].clone())
    }

    pub(super) fn migrate_peer(&self, id: &str) -> Result<()> {
        ensure!(self.legacy_candidates().iter().any(|e|e==id), "设备不在升级前的连接中。");
        self.check_migration_authorization()?;
        let (token, row) = self.peers.pairing(id)?;
        ensure!(row["mesh_incarnation"].is_null(), "设备已完成迁入。");
        if row["result"]["node"]["mesh_migration_version"] != 1 {
            if !row["last_checked"].is_null() && row["result"]["ssh_connected"] != true {
                let mut local = self.membership_identity();
                if local.is_empty() { self.mesh_ingress()?; local = self.membership_identity(); }
                crate::node::mesh_gateway::prepare_legacy(&self.state,&local,id)?;
                self.peers.operate(&json!({"action":"check","endpoint":id}), &self.local()?)?;
            }
            bail!("等待原连接完成节点能力探测。");
        }
        let user = str_field(&row,"ssh_user")?;
        let info = self.legacy_rpc(id,user,&token,"legacy-mesh-status",json!({})).context("检查对端 SSH 授权")?;
        ensure!(info["migration"] == 1, "目标不支持此版本的成员迁入。");
        self.legacy_key(id,&info["key"])?;
        let domain = self.migration_domain()?;
        let own = self.mesh_profile().context("核对本机入域资料")?;
        let response = self.legacy_rpc(id,user,&token,"legacy-mesh-offer",json!({
            "domain":domain, "endpoint":own.endpoint, "key":self.local()?["ssh_public_key"]
        })).context("获取对端签名名册")?;
        let (current, _) = self.peers.pairing(id)?;
        ensure!(current == token, "迁入期间原连接身份发生变化。");
        if response["proof"]["domain"] == domain {
            ensure!(mesh::standalone_active(&response["proof"])?.iter().any(|p|p.endpoint==id),
                "原连接目标不是当前有效成员。");
            mesh::merge(&self.state,&response["proof"]).context("保存对端成员名册")?;
        } else {
            mesh::unify_migration(&self.state,&response,id).context("合并双方签名名册")?;
        }
        self.apply_mesh()?;
        // If delivery fails, the committed roster is retained. The scheduler
        // now retries via the authenticated membership channel, never raw SSH.
        self.gateway.sync(self,id)
    }
}
