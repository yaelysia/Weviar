use super::*;
use crate::capabilities;
use crate::peer_control::{self, Channel, Reply, WINDOWS_MANAGEMENT_PIPE, WINDOWS_NATIVE_MANAGEMENT_PIPE};
use command_group::{CommandGroup, GroupChild};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::process::{Command, ExitStatus, Stdio};

mod spare;
pub(super) use spare::Spares;

type Credential = (String, String, String);
fn as_json(body: &serde_json::value::RawValue) -> Result<Value> {
    Ok(serde_json::from_str(body.get())?)
}

impl Peers {
    pub fn with_pairings<T>(
        &self,
        expected: &[(String, String)],
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let reg = lock(&self.inner);
        ensure!(!self.stopped.load(Ordering::Acquire), "节点正在退出。");
        ensure!(expected.is_empty() || !reg.suspended, "织域访问已暂停。");
        for (id, token) in expected {
            let pair = reg.pairs.get(id).filter(|p| &p.generation == token).context("设备连接已变化。")?;
            self.verify_binding(id, &pair.entry)?;
        }
        action()
    }

    fn checked<'a>(
        &self,
        reg: &'a Registry,
        id: &str,
        user: &str,
        token: &str,
    ) -> Result<&'a Pair> {
        ensure!(!self.stopped.load(Ordering::Acquire), "节点正在退出。");
        ensure!(!reg.suspended, "织域访问已暂停。");
        reg.pairs
            .get(id)
            .filter(|p| p.generation == token && p.entry["ssh_user"] == user)
            .context("设备连接已变化。")
    }

    pub fn ssh(&self, id: &str, user: &str, pairing: &str) -> Result<Vec<String>> {
        self.checked(&lock(&self.inner), id, user, pairing)?;
        let command = (self.ssh)(id, user)?;
        self.verify_binding(id, &self.checked(&lock(&self.inner), id, user, pairing)?.entry)?;
        ensure!(command.len() >= 3, "节点 SSH 命令无效。");
        Ok(command)
    }

    /// Execute the installed account-local helper over the selected pairing.
    /// The fixed wrapper contains no user command or path; stdin/out are ASCII.
    pub fn terminal_rpc(&self,id:&str,user:&str,token:&str,platform:&str,payload:&Value)->Result<Value> {
        use base64::{engine::general_purpose::STANDARD,Engine};
        let wrapper=match platform {
            "windows"=>{
                // Hand the SSH handles straight to the bounded native reader.
                // PowerShell's Console.In.ReadToEnd can stall before the helper
                // even starts on Windows OpenSSH. Never replay a timed-out RPC.
                let script=include_str!("terminal-rpc.ps1");
                let bytes:Vec<u8>=script.encode_utf16().flat_map(u16::to_le_bytes).collect();
                format!("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}",STANDARD.encode(bytes))
            }
            "linux"|"darwin"=>r#"exec "$HOME/.local/share/claude-workbench/bin/workbench" terminal-rpc"#.into(),
            _=>bail!("尚未识别执行设备平台；请先探测，或短命令使用 ssh 模式"),
        };
        let mut argv=Some(self.ssh(id,user,token)?);
        let serialized=serde_json::to_vec(payload)?;
        ensure!(serialized.len()<=crate::terminal_agent::MAX_RPC_JSON,"终端请求过大");
        let data=STANDARD.encode(serialized);
        let deadline=Instant::now()+Duration::from_secs(65);
        let key=(id.to_owned(),user.to_owned(),token.to_owned());
        let channel=match self.spares.take(&key,&wrapper) {
            Some(channel)=>channel,
            None=>spare::Channel::start(&argv.take().unwrap(),&wrapper)?,
        };
        // Connect the next channel while this request is already on its way.
        let request=channel.submit(data.into_bytes())?;
        self.warm(&key,&wrapper);
        let (status,bytes,errors) = request.wait(deadline,||self.checked(&lock(&self.inner),id,user,token).is_err())
            .context("未收到目标账户的完整执行结果；写操作可能已受理，请查询原任务，勿盲目重试")?;
        self.checked(&lock(&self.inner),id,user,token)
            .context("目标设备连接已变化。写操作可能已受理，请核对原任务。")?;
        if status.code()==Some(255) {
            if let Some(notice)=super::super::mesh_gateway::locked_account(&errors) {bail!("{notice}");}
        }
        ensure!(status.success(),"目标账户的 Workbench 结构化执行组件不可用或连接中断，请检查实际状态");
        let decoded=STANDARD.decode(std::str::from_utf8(&bytes)?.trim()).context("目标账户未返回有效结构化结果")?;
        let response:Value=serde_json::from_slice(&decoded)?;
        if let Some(error)=response["error"].as_str(){bail!("{error}");}
        response.get("value").filter(|v|v.is_object()).cloned().context("目标账户未返回有效的结构化执行结果")
    }
    /// Raw SSH is deliberately a separate short-command mode for paired
    /// accounts without the new helper. Transport timeout is not a confirmed
    /// remote process exit.
    pub fn terminal_raw(&self,id:&str,user:&str,token:&str,script:&str,timeout:u64,limit:u64)->Result<Value> {
        let argv=self.ssh(id,user,token)?;
        let mut cmd=Command::new(&argv[0]);
        cmd.args(&argv[1..argv.len()-2]).args(["-T","-o","StrictHostKeyChecking=yes","peer",script]).stdin(Stdio::null());
        let deadline_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis()
            + u128::from(timeout) * 1000;
        cmd.env("WEVIAR_TRAFFIC", "interactive");
        cmd.env(super::super::mesh_gateway::RAW_SSH_DEADLINE_ENV, deadline_ms.to_string());
        let mut result=crate::terminal_agent::capture_short(&mut cmd,timeout,limit,
            ||self.checked(&lock(&self.inner),id,user,token).is_err())?;
        self.checked(&lock(&self.inner),id,user,token)
            .context("目标设备连接已变化。远端命令结果未知，请核对原执行账户。")?;
        if result["phase"]=="timed_out" || result["exit_code"]==255 || result["exit_code"].is_null() {
            result["phase"]="unknown".into();
            result["exit_code"]=Value::Null;
            result["success"]=Value::Null;
            result["remote_may_continue"]=true.into();
        }
        Ok(result)
    }

    fn channel(&self, id: &str, user: &str, token: &str) -> Result<Arc<Channel>> {
        let reg = lock(&self.inner);
        self.verify_binding(id, &self.checked(&reg, id, user, token)?.entry)?;
        self.pool
            .channel((id.into(), user.into(), token.into()))
            .map_err(|_| anyhow!("设备连接已变化。"))
    }

    fn probe_channel(&self, id: &str, user: &str, token: &str) -> Result<Arc<Channel>> {
        let reg = lock(&self.inner);
        self.verify_binding(id, &self.checked(&reg, id, user, token)?.entry)?;
        self.pool
            .probe_channel((id.into(), user.into(), token.into()))
            .map_err(|_| anyhow!("设备连接已变化。"))
    }

    pub fn control(
        &self,
        id: &str,
        user: &str,
        pairing: &str,
        payload: &Value,
    ) -> Result<(u16, Value, Value)> {
        let channel = self.channel(id, user, pairing)?;
        self.control_until(id, user, pairing, payload, &channel, Instant::now() + Duration::from_secs(70))
    }

    fn control_until(
        &self,
        id: &str,
        user: &str,
        pairing: &str,
        payload: &Value,
        channel: &Channel,
        deadline: Instant,
    ) -> Result<(u16, Value, Value)> {
        let (owner_pipe, windows_forward, unix_relay, port) = {
            let reg = lock(&self.inner);
            let pair = self.checked(&reg, id, user, pairing)?;
            let node = reported(&pair.entry);
            let pipe = node["capabilities"].as_array().filter(|_| node["platform"] == "windows").and_then(|caps| {
                if caps.iter().any(|cap| cap == WINDOWS_NATIVE_MANAGEMENT_PIPE) {
                    Some(true)
                } else if caps.iter().any(|cap| cap == WINDOWS_MANAGEMENT_PIPE) {
                    Some(false)
                } else {
                    None
                }
            });
            let unix_relay=matches!(node["platform"].as_str(),Some("linux"|"darwin"))
                && node["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|cap|cap==peer_control::UNIX_MANAGEMENT_RELAY));
            let windows_forward = pipe == Some(true) && node["capabilities"].as_array()
                .is_some_and(|caps| caps.iter().any(|cap| cap == peer_control::WINDOWS_MANAGEMENT_FORWARD));
            (pipe, windows_forward, unix_relay, peer_control_port(&pair.entry).unwrap_or(self.port))
        };
        let body = serde_json::to_vec(payload)?;
        if let Some(native) = owner_pipe {
            let make = |remaining: Duration| -> std::io::Result<_> {
                let prepare = || -> Result<_> {
                    let ssh = self.ssh(id, user, pairing)?;
                    let helper = peer_control::windows_pipe_command(port, true)
                        .replace("__owner-pipe-relay", "__owner-pipe-info");
                    let (status, bytes, _) = legacy_until(&ssh,
                        &["-n", "-T", "-o", "StrictHostKeyChecking=yes", "peer", &helper],
                        None, deadline.min(Instant::now() + remaining),
                        || channel.is_closed() || self.checked(&lock(&self.inner), id, user, pairing).is_err())?;
                    ensure!(status.success(), "Windows 管理转发定位失败。");
                    self.checked(&lock(&self.inner), id, user, pairing)?;
                    Ok((ssh, peer_control::WindowsForward::parse(&bytes)?))
                };
                prepare().map_err(std::io::Error::other)
            };
            // Windows SSH exec may drop subsequent writes while stdin stays
            // open. Deliver one complete request and EOF before reading back.
            // Both the persistent and compatibility paths occupy the same
            // selected lane, including a safe pre-request fallback.
            let fallback = |remaining: Duration| {
                let execute = || -> Result<Reply> {
                    let ssh = self.ssh(id, user, pairing)?;
                    let command = peer_control::windows_pipe_command(port, native);
                    let request = peer_control::windows_management_request(port, &body)?;
                    let (status, response, _) = legacy_until(
                        &ssh,
                        &["-T", "-o", "StrictHostKeyChecking=yes", "peer", &command],
                        Some(&request),
                        deadline.min(Instant::now() + remaining),
                        || channel.is_closed() || self.checked(&lock(&self.inner), id, user, pairing).is_err(),
                    )?;
                    self.checked(&lock(&self.inner), id, user, pairing)?;
                    ensure!(status.success(), "未收到 Windows 管理结果，请先读取实际状态。");
                    let (code, result) = peer_control::windows_management_reply(&response)
                        .context("Windows 节点未返回完整管理结果，请先读取实际状态。")?;
                    Ok(Reply(code, result, "", Default::default()))
                };
                execute().map_err(|error| peer_control::Error::Start(std::io::Error::other(error)))
            };
            let Reply(code, value, route, timing) = channel.request_windows(
                windows_forward.then_some(make), port, &body, probe_remaining(deadline)?, fallback,
            ).map_err(|_| anyhow!("未收到 Windows 管理结果，请先读取实际状态。"))?;
            return Ok((code, as_json(&value)?,json!({"route":route,"ssh":timing})));
        }
        ensure!(unix_relay,"目标节点尚未提供账户验证管理中继，请升级后重新探测。");
        let make = || self.ssh(id, user, pairing).map_err(std::io::Error::other);
        let Reply(status, value, route, timing) = channel
            .request(
                make,
                port,
                "/api/node-manage",
                Some(&body),
                probe_remaining(deadline)?,
            )
            .map_err(|_| anyhow!("未收到节点管理结果，请先读取实际状态。"))?;
        Ok((status, as_json(&value)?,json!({"route":route,"ssh":timing})))
    }

    pub(super) fn probe(&self, id: &str, user: &str, token: &str) -> Result<Value> {
        let started = Instant::now();
        let (control_port, timeout, windows) = {
            let reg = lock(&self.inner);
            let entry = &self.checked(&reg, id, user, token)?.entry;
            let timeout = if entry["mesh_member"].is_string() {
                super::super::mesh_gateway::SSH_PROBE_TIMEOUT_SECS
            } else {
                30
            };
            (peer_control_port(entry), timeout, reported(entry)["platform"] == "windows")
        };
        let deadline = started + Duration::from_secs(timeout);
        let port = control_port.unwrap_or(self.port);
        let fallback_port = control_port.unwrap_or(18769);
        let native = self.ssh(id, user, token)?;
        let ch = self.probe_channel(id, user, token)?;
        let make = || Ok(native.clone());
        // The persistent owner relay starts a Unix executable via SSH. A
        // previously verified Windows node uses the existing read-only GET,
        // rather than opening a doomed Unix relay before every probe.
        let shared = if windows {
            None
        } else {
            Some(ch.request(
                make,
                port,
                "/api/node-info",
                None,
                probe_remaining(deadline)?,
            ))
        };
        let (status, value, route, shared) = match shared {
            Some(Ok(Reply(status, raw, route, _))) => (status, as_json(&raw)?, route.to_owned(), true),
            Some(Err(peer_control::Error::Busy | peer_control::Error::Closed)) => {
                bail!("目标节点控制通道繁忙或已关闭。");
            }
            _ => {
                self.checked(&lock(&self.inner), id, user, token)?;
                // A failed connection and its compatibility fallback share the
                // original probe deadline; never spend another full timeout.
                let (status,bytes,err)=legacy_until(&native,&["-n","-T","peer",&format!("curl --fail --silent --show-error --noproxy 127.0.0.1 --max-time 5 http://127.0.0.1:{fallback_port}/api/node-info")],None,deadline,|| self.checked(&lock(&self.inner),id,user,token).is_err())?;
                if status.code() == Some(255) {
                    bail!(super::super::mesh_gateway::locked_account(&err)
                        .unwrap_or_else(|| "SSH 握手或登录失败，请检查对端接入和公钥授权。".into()));
                }
                let route = crate::peer_control::reported_route(&err).to_owned();
                (
                    if status.success() { 200 } else { 502 },
                    serde_json::from_slice(&bytes).unwrap_or_default(),
                    route,
                    false,
                )
            }
        };
        let mut message = "SSH 已连接，未收到节点服务信息。".to_owned();
        let mut node = Value::Null;
        if status == 200 {
            if value["protocol"] == 1 && value["endpoint"] == id {
                if let Some(info) = Record::parse(&value, id, 0) {
                    node = json!({"endpoint":id,"name":info.name,"platform":info.platform,"capabilities":info.capabilities,
                        "version":value["version"].as_str().unwrap_or("")});
                    if value["mesh_migration_version"] == 1 { node["mesh_migration_version"] = 1.into(); }
                    let windows_pipe=info.platform=="windows" && info.capabilities.iter().any(|cap|cap==WINDOWS_MANAGEMENT_PIPE||cap==WINDOWS_NATIVE_MANAGEMENT_PIPE);
                    let unix_relay=matches!(info.platform.as_str(),"linux"|"darwin")
                        && info.capabilities.iter().any(|cap|cap==peer_control::UNIX_MANAGEMENT_RELAY);
                    // A cold GET can establish host trust before the strict
                    // relay is opened. Preserve its advertised relay support;
                    // control() still authenticates that relay before any POST.
                    if (shared || windows_pipe || unix_relay) && value["control_version"] == 1 {
                        node["control_version"] = 1.into();
                    }
                    message.clear();
                }
            } else {
                message = "节点协议或设备 ID 不匹配。".into();
            }
        }
        let mut directory = Value::Null;
        if shared && node.is_object() && value["directory_version"] == 1 {
            let exchange = (|| -> Result<Value> {
                let outgoing = {
                    let mut reg = lock(&self.inner);
                    self.checked(&reg, id, user, token)?;
                    reg.refresh_directory(None, &self.state)?;
                    let (rows, digest) = reg.cached.as_ref().unwrap();
                    if value["directory_digest"].as_str() == Some(digest.as_str()) {
                        return Ok(Value::Array(
                            rows.iter()
                                .filter(|r| r["id"] == id || r["id"] == reg.owner)
                                .cloned()
                                .collect(),
                        ));
                    }
                    serde_json::to_vec(&json!({"recipient":id,"devices":rows}))?
                };
                let data = {
                    let Reply(code, body, _, _) = ch
                        .request(
                            make,
                            port,
                            "/api/directory",
                            Some(&outgoing),
                            Duration::from_secs(30).min(probe_remaining(deadline)?),
                        )
                        .map_err(|_| anyhow!("与目标节点的控制连接已断开。"))?;
                    ensure!(code == 200, "对端未返回有效目录。");
                    as_json(&body)?
                };
                ensure!(
                    data["endpoint"] == id
                        && data["devices"].as_array().is_some_and(|d| d.len() <= 512),
                    "对端未返回有效目录。"
                );
                Ok(data["devices"].clone())
            })();
            match exchange {
                Ok(v) => directory = v,
                Err(e) => message = format!("SSH 已连接，共享目录未同步：{e}"),
            }
        }
        let mut retirements = Value::Null;
        if node.is_object() && value["directory_retirement_version"] == 1 {
            let exchange = (|| -> Result<Value> {
                let (ids,digest) = {
                    let reg = lock(&self.inner);
                    self.checked(&reg,id,user,token)?;
                    (reg.retired.iter().cloned().collect::<Vec<_>>(),reg.retired_digest.clone())
                };
                if value["directory_retired_digest"].as_str() == Some(digest.as_str()) {
                    return Ok(Value::Null);
                }
                // Requests stay within the existing 8 KiB management limit.
                // Every response includes the complete, bounded remote history.
                let mut result = Value::Null;
                for chunk in ids.chunks(RETIRED_BATCH).chain(std::iter::once(&[][..])).take(ids.len().div_ceil(RETIRED_BATCH).max(1)) {
                    let request = json!({"recipient":id,"account":user,"operation":"directory-retirements","params":{"retired":chunk}});
                    // Revalidate the binding for every batch without occupying
                    // the management lane or restarting the probe budget.
                    let channel = self.probe_channel(id, user, token)?;
                    let (status,reply,_) = self.control_until(id, user, token, &request, &channel, deadline)?;
                    ensure!(status == 200 && reply["endpoint"] == id, "目标节点未接受退役目录。");
                    retirement_ids(&reply["result"]["retired"],RETIRED_LIMIT)?;
                    result=reply["result"]["retired"].clone();
                }
                Ok(result)
            })();
            match exchange {
                Ok(value) => retirements=value,
                Err(e) => {
                    if !message.is_empty() {message.push('；');}
                    message.push_str(&format!("退役目录未同步：{e}"));
                }
            }
        }
        let mut result = json!({"ssh_connected":true,"node":node,"message":message,"route":route,"retirements":retirements,
            "elapsed_ms":started.elapsed().as_millis() as u64,"ssh_command":super::super::components::show_argv(&native),"directory":directory});
        if result["node"].is_object() {
            if let Some(sample) = valid_resources(&value["resources"]) {
                result["resources"] = sample;
            }
        }
        Ok(result)
    }

    pub fn component(
        &self,
        id: &str,
        cap: &str,
        local: &Value,
        owner: &str,
        app: &Path,
        version: &str,
    ) -> Result<capabilities::Component> {
        self.component_bound(id, cap, local, owner, app, version, None)
    }

    pub fn component_bound(
        &self,
        id: &str,
        cap: &str,
        local: &Value,
        owner: &str,
        app: &Path,
        version: &str,
        expected: Option<(&str, &str)>,
    ) -> Result<capabilities::Component> {
        use crate::console::{self,Config,Proxy,Transport};
        let def = capabilities::definition(cap).context("未知节点能力。")?;
        let application = def["application"].as_str().context("组件标识无效。")?;
        let (user,generation,platform,control_port,tunnel,is_local)={
            let reg=lock(&self.inner);
            ensure!(!self.stopped.load(Ordering::Acquire),"节点正在退出。");
            let is_local=id=="local" || (!id.is_empty() && (local["endpoint"]==id || reg.owner==id));
            if is_local {
                ensure!(expected.is_none(),"执行目标身份已变化");
                let key=("local".into(),"local".into(),cap.into());
                let tunnel=lock(&self.tunnels).0.entry(key).or_default().clone();
                (owner.to_owned(),"local".to_owned(),String::new(),self.port,tunnel,true)
            } else {
                ensure!(!reg.suspended,"织域访问已暂停。");
                let pair=reg.pairs.get(id).context("此设备尚未授权访问，请重新探测。");
                let pair=pair?;
                self.verify_binding(id,&pair.entry)?;
                if let Some((generation,account))=expected {ensure!(pair.generation==generation && pair.entry["ssh_user"]==account,"设备连接或账户已变化。");}
                let report=reported(&pair.entry);
                ensure!(report["capabilities"].as_array().is_some_and(|c|c.iter().any(|s|s==cap)),"此设备未公布该能力，请重新探测。");
                let key=(id.into(),pair.generation.clone(),cap.into());
                let tunnel=lock(&self.tunnels).0.entry(key).or_default().clone();
                (pair.entry["ssh_user"].as_str().context("设备账户无效。")?.to_owned(),pair.generation.clone(),
                    report["platform"].as_str().unwrap_or("").to_owned(),peer_control_port(&pair.entry).unwrap_or(self.port),tunnel,false)
            }
        };
        let _starter=lock(&tunnel.starter);tunnel.check()?;
        let state=super::super::components::claude_state(&self.state)?;
        // Only the local account's private descriptor can name an owner endpoint.
        let local_descriptor=is_local.then(||console::read_descriptor(&state)).transpose()?;
        let owner_url=if let Some(d)=&local_descriptor {
            let port=d.extra.get("owner_port").unwrap_or(&def["port"]).as_u64()
                .and_then(|n|u16::try_from(n).ok()).filter(|&n|n!=0).context("组件端口无效。")?;
            Some(format!("http://127.0.0.1:{port}"))
        } else {None};
        let existing=lock(&tunnel.proxy).clone();
        if let Some((instance,proxy))=existing {
            let same_instance=local_descriptor.as_ref().is_none_or(|d|d.instance==instance);
            if same_instance && health(proxy.url(),application,&user,if is_local{Some((app,version,&state))}else{None}) {
                tunnel.check()?;
                return Ok(capabilities::Component {url:proxy.url().into(),owner_url,pairing:Some(format!("{generation}:{instance}"))});
            }
        }
        lock(&tunnel.proxy).take();
        let (descriptor,transport)=if let Some(descriptor)=local_descriptor {
            (descriptor,Transport::Local)
        } else {
            let argv=self.ssh(id,&user,&generation)?;
            let helper=match platform.as_str() {
                "windows"=>peer_control::windows_pipe_command(control_port,true).replace("__owner-pipe-relay","__console-descriptor"),
                "linux"|"darwin"=>format!(r#"exec "$HOME/.local/share/claude-workbench/management/Wevia-management-{control_port}" __console-descriptor {control_port}"#),
                _=>bail!("对端尚未支持经过账户验证的控制台，请升级后重新探测。"),
            };
            let (status,bytes,_)=legacy(&argv,&["-T","-o","StrictHostKeyChecking=yes","peer",&helper],None,20,
                ||tunnel.check().is_err() || self.checked(&lock(&self.inner),id,&user,&generation).is_err())?;
            ensure!(status.success(),"对端未提供经过账户验证的控制台，请升级后重新探测。");
            let value:Value=serde_json::from_slice(&bytes).context("对端控制台定位信息无效。")?;
            ensure!(value["endpoint"]==id,"控制台目标节点身份不匹配。");
            let descriptor:console::Descriptor=serde_json::from_value(value["descriptor"].clone())?;
            descriptor.validate()?;
            let account_matches=if platform=="windows" {caseless::default_case_fold_str(&descriptor.owner)==caseless::default_case_fold_str(&user)} else {descriptor.owner==user};
            ensure!(account_matches,"控制台账户不匹配。");
            self.checked(&lock(&self.inner),id,&user,&generation)?;
            let mut command=argv[..argv.len()-2].to_vec();
            command.extend(["-o".into(),"StrictHostKeyChecking=yes".into(),"-T".into(),"-W".into(),format!("127.0.0.1:{}",descriptor.port),"peer".into()]);
            let profile=self.state.join("cc-routes").join(format!("{id}.json"));
            let transport=if profile.is_file() && command.get(2).is_some_and(|p|
                Path::new(p).parent()==Some(self.state.join("mesh").as_path())) {
                Transport::Paired{argv:command,profile}
            } else {Transport::Command{argv:command}};
            (descriptor,transport)
        };
        let instance=descriptor.instance.clone();
        let proxy=Arc::new(Proxy::start(Config{descriptor,transport,listen:0})?);
        // Install before health so revocation can cancel an in-progress TLS/SSH
        // handshake without waiting for the serialized component starter.
        {
            let mut slot=lock(&tunnel.proxy);tunnel.check()?;*slot=Some((instance.clone(),proxy.clone()));
        }
        if !health(proxy.url(),application,&user,if is_local{Some((app,version,&state))}else{None}) {
            proxy.close();lock(&tunnel.proxy).take();
            bail!("无法验证控制台健康状态，请检查组件版本、账户与连接。");
        }
        tunnel.check()?;
        Ok(capabilities::Component {url:proxy.url().into(),owner_url,pairing:Some(format!("{generation}:{instance}"))})
    }
}

fn health(base: &str, app: &str, owner: &str, local: Option<(&Path, &str, &Path)>) -> bool {
    let Ok((status,_,bytes))=crate::console::owned_get(base,"/health",Duration::from_secs(15),64*1024) else {return false;};
    if status!=200 {return false;}
    let Ok(data)=serde_json::from_slice::<Value>(&bytes) else {return false;};
    data["app"] == app
        && data["owner"] == owner
        && local.is_none_or(|(path, version, state)| {
            data["version"] == version
                && data["root"].as_str() == path.to_str()
                && data["state"].as_str() == state.to_str()
        })
}

#[derive(Default)]
pub(super) struct Tunnels(HashMap<Credential, Arc<Tunnel>>);
impl Tunnels {
    pub(super) fn forget(&mut self, id: Option<&str>) {
        self.0.retain(|(endpoint, _, _), t| {
            if id.is_none_or(|id| id == endpoint) {
                t.closed.store(true, Ordering::Release);
                if let Some((_,proxy))=lock(&t.proxy).take(){proxy.close();}
                false
            } else {
                true
            }
        });
    }
}
#[derive(Default)]
struct Tunnel {
    starter: Mutex<()>,
    closed: AtomicBool,
    proxy: Mutex<Option<(String, Arc<crate::console::Proxy>)>>,
}

impl Tunnel {
    fn check(&self) -> Result<()> {
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "设备连接已变化，请重新探测。"
        );
        Ok(())
    }
}

struct Process(GroupChild);
impl Process {
    fn spawn(cmd: &mut Command) -> Result<Self> {
        let mut group = cmd.group();
        #[cfg(windows)]
        {
            group.creation_flags(0x08000000).kill_on_drop(true);
        }
        Ok(Self(group.spawn()?))
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn probe_remaining(deadline: Instant) -> Result<Duration> {
    deadline.checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .context("等待目标节点响应超时。")
}

fn legacy(
    argv: &[String],
    tail: &[&str],
    body: Option<&[u8]>,
    seconds: u64,
    stopping: impl Fn() -> bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    execute_until(argv, tail, body, Instant::now() + Duration::from_secs(seconds), stopping, true)
}

fn legacy_until(
    argv: &[String],
    tail: &[&str],
    body: Option<&[u8]>,
    deadline: Instant,
    stopping: impl Fn() -> bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    execute_until(argv, tail, body, deadline, stopping, false)
}

fn execute_until(
    argv: &[String],
    tail: &[&str],
    body: Option<&[u8]>,
    deadline: Instant,
    stopping: impl Fn() -> bool,
    interactive: bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    probe_remaining(deadline)?;
    // Anonymous files keep synchronous SSH I/O from bypassing the deadline.
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..argv.len() - 2])
        .args(tail)
        .env("RUST_LOG", peer_control::PIGEONS_ROUTE_LOG);
    if interactive {
        cmd.env("WEVIAR_TRAFFIC", "interactive");
    }
    if let Some(body) = body {
        let mut input = tempfile::tempfile()?;
        input.write_all(body)?;
        input.rewind()?;
        cmd.stdin(input);
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    probe_remaining(deadline)?;
    ensure!(!stopping(), "目标节点连接已变化。");
    let child = Process::spawn(&mut cmd)?;
    collect(child, stdout, stderr, deadline, stopping)
}

fn collect(
    mut child: Process,
    mut stdout: File,
    mut stderr: File,
    deadline: Instant,
    stopping: impl Fn() -> bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let status = loop {
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        ensure!(
            !stopping() && Instant::now() < deadline,
            "等待目标节点响应超时。"
        );
        ensure!(
            stdout.metadata()?.len() <= 8 * 1024 * 1024
                && stderr.metadata()?.len() <= 8 * 1024 * 1024,
            "节点响应过大。"
        );
        thread::sleep(Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())));
    };
    fn read(f: &mut File) -> Result<Vec<u8>> {
        ensure!(f.metadata()?.len() <= 8 * 1024 * 1024, "节点响应过大。");
        f.rewind()?;
        let mut bytes = Vec::new();
        f.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 8 * 1024 * 1024, "节点响应过大。");
        Ok(bytes)
    }
    Ok((status, read(&mut stdout)?, read(&mut stderr)?))
}

#[cfg(all(test,unix))]
mod discovery_tests {
    use super::*;
    #[test]
    fn expired_probe_budget_does_not_start_legacy_process() {
        let result = legacy_until(&[], &[], None, Instant::now(), || false);
        assert!(result.is_err());
    }

    #[test]
    fn retirement_sync_reuses_the_probe_connection_and_its_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let id = "b".repeat(64);
        let info = json!({"protocol":1,"endpoint":id,"name":"fixture","platform":"linux",
            "capabilities":[peer_control::UNIX_MANAGEMENT_RELAY],"directory_retirement_version":1});
        write_json(&temp.path().join("nodes.json"), &json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
        // A new SSH process cannot handle the POST without the preceding GET.
        let script = temp.path().join("ssh.py");
        fs::write(&script, r#"
import json, sys
src = sys.stdin.buffer
info = json.loads(sys.argv[1])
for method, reply in [(b'GET /api/node-info ', info),
                      (b'POST /api/node-manage ', {'endpoint':info['endpoint'],'result':{'retired':[]}})]:
    assert src.readline().startswith(method)
    size = 0
    for header in iter(src.readline, b'\r\n'):
        assert header
        if header.lower().startswith(b'content-length:'):
            size = int(header.split(b':')[1])
    if size:
        assert json.loads(src.read(size))['operation'] == 'directory-retirements'
    data = json.dumps(reply).encode()
    sys.stdout.buffer.write(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n' % len(data) + data)
    sys.stdout.buffer.flush()
"#).unwrap();
        let argv = vec!["python3".into(), script.to_string_lossy().into_owned(), info.to_string(), "-tt".into(), "peer".into()];
        let peers = Peers::open(temp.path().into(), 18769, Arc::new(move |_,_| Ok(argv.clone()))).unwrap();
        let (token, _) = peers.pairing(&id).unwrap();
        lock(&peers.inner).pairs.get_mut(&id).unwrap().entry["last_node"] = info;
        let result = peers.probe(&id, "fixture", &token).unwrap();
        assert_eq!(result["retirements"], json!([]), "{result}");
        let channel = peers.probe_channel(&id, "fixture", &token).unwrap();
        let error = peers.control_until(&id, "fixture", &token, &json!({}), &channel, Instant::now()).unwrap_err();
        assert_eq!(error.to_string(), "等待目标节点响应超时。");
    }

    #[test]
    fn known_windows_probe_skips_unix_relay() {
        let temp = tempfile::tempdir().unwrap();
        let id = "b".repeat(64);
        let reply = json!({"protocol":1,"endpoint":id,"name":"fixture","platform":"windows",
            "control_version":1,"capabilities":["node.management.v1",WINDOWS_NATIVE_MANAGEMENT_PIPE]});
        write_json(&temp.path().join("nodes.json"), &json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
        let script = temp.path().join("windows-ssh.sh");
        let log = temp.path().join("calls");
        fs::write(&script, format!("printf '%s\\n' \"$1\" >> '{}'\ncase \"$1\" in -n) printf '%s\\n' '{}';; *) exit 255;; esac\n",
            log.display(), reply)).unwrap();
        let argv = vec!["/bin/sh".into(), script.to_string_lossy().into_owned(), "-tt".into(), "peer".into()];
        let peers = Peers::open(temp.path().into(), 18769, Arc::new(move |_,_| Ok(argv.clone()))).unwrap();
        let (token, _) = peers.pairing(&id).unwrap();
        // Simulate the platform learned from a verified probe.
        lock(&peers.inner).pairs.get_mut(&id).unwrap().entry["last_node"] = reply.clone();
        let result = peers.probe(&id, "fixture", &token).unwrap();
        assert_eq!(result["node"]["platform"], "windows");
        assert_eq!(result["node"]["control_version"], 1);
        assert_eq!(fs::read_to_string(log).unwrap(), "-n\n");
    }

    #[test]
    fn a_locked_windows_account_is_named_instead_of_a_login_failure() {
        for notice in [Some(super::super::super::mesh_gateway::locked_notice("fixture", 10)), None] {
            let temp = tempfile::tempdir().unwrap();
            let id = "b".repeat(64);
            write_json(&temp.path().join("nodes.json"), &json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
            let script = temp.path().join("refused-ssh.sh");
            fs::write(&script, format!("echo 'Weviar native path direct\n{}\nConnection closed by UNKNOWN port 65535' >&2\nexit 255\n",
                notice.as_deref().unwrap_or_default())).unwrap();
            let argv = vec!["/bin/sh".into(), script.to_string_lossy().into_owned(), "-tt".into(), "peer".into()];
            let peers = Peers::open(temp.path().into(), 18769, Arc::new(move |_,_| Ok(argv.clone()))).unwrap();
            let (token, _) = peers.pairing(&id).unwrap();
            lock(&peers.inner).pairs.get_mut(&id).unwrap().entry["last_node"] =
                json!({"platform":"windows","capabilities":[]});
            let expected = notice.unwrap_or_else(|| "SSH 握手或登录失败，请检查对端接入和公钥授权。".into());
            assert_eq!(peers.probe(&id, "fixture", &token).unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn cold_readonly_probe_preserves_only_advertised_owner_relay() {
        for relay in [false,true] {
            let temp=tempfile::tempdir().unwrap();
            let id="b".repeat(64);
            write_json(&temp.path().join("nodes.json"),&json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
            let mut caps=vec!["node.management.v1"];
            if relay {caps.push(peer_control::UNIX_MANAGEMENT_RELAY);}
            let reply=json!({"protocol":1,"endpoint":id,"name":"fixture","platform":"linux",
                "control_version":1,"mesh_migration_version":1,"capabilities":caps});
            let script=temp.path().join("cold-ssh.sh");
            // Strict relay before host discovery fails; the existing readonly
            // GET succeeds. No write transport is substituted by this fixture.
            fs::write(&script,format!("case \"$1\" in -n) printf '%s\\n' '{reply}';; *) exit 255;; esac\n")).unwrap();
            let argv=vec!["/bin/sh".into(),script.to_string_lossy().into_owned(),"-tt".into(),"peer".into()];
            let peers=Peers::open(temp.path().into(),18769,Arc::new(move|_,_|Ok(argv.clone()))).unwrap();
            let (token,_)=peers.pairing(&id).unwrap();
            let result=peers.probe(&id,"fixture",&token).unwrap();
            assert_eq!(result["node"]["mesh_migration_version"],1);
            assert_eq!(result["node"]["control_version"]==1,relay);
            assert!(result["directory"].is_null());
        }
    }
}
