//! Local route preferences and the last successful path per remote device.
//!
//! Proxy settings are local to this node. Per-device modes are local choices
//! bound to the peer's current member enrollment generation; a new enrollment
//! never inherits an older preference or observation. The default fast path
//! (no settings file) does not touch the membership roster.
use weviar_core::clock::seconds as now_unix;
use super::{
    mesh, mesh_gateway::public,
    transport::{broker::Force, ssh_binding},
    write_json,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const SETTINGS_FILE: &str = "route-settings.json";
const LOCK_FILE: &str = "route-settings.lock";
const MAX_SETTINGS_BYTES: usize = 256 * 1024;
const MAX_PROXY_LEN: usize = 512;
const MODES: [&str; 4] = ["auto", "direct", "proxy", "only"];
const PATHS: [&str; 5] = ["direct", "relay", "member", "proxy", "public_proxy"];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    proxy: String,
    #[serde(default)]
    routes: BTreeMap<String, Route>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Route {
    member: String,
    incarnation: String,
    mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public: Option<Public>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Public {
    address: String,
    gateway: u16,
    manual: bool,
}

impl Route {
    fn matches(&self, peer: &mesh::Profile) -> bool {
        self.member == peer.member && self.incarnation == peer.incarnation
    }
}

fn settings_path(state: &Path) -> PathBuf {
    state.join(SETTINGS_FILE)
}

fn load(state: &Path) -> Result<Settings> {
    let path = settings_path(state);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settings::default())
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(bytes.len() <= MAX_SETTINGS_BYTES, "线路设置文件过大。");
    serde_json::from_slice(&bytes).context("线路设置文件无效。")
}

fn save(state: &Path, settings: &Settings) -> Result<()> {
    let value=serde_json::to_value(settings)?;
    ensure!(serde_json::to_vec(&value)?.len()<MAX_SETTINGS_BYTES,"线路设置文件过大。");
    write_json(&settings_path(state), &value)
}

fn valid_host(host: &str) -> bool {
    if let Some(inner) = host.strip_prefix('[').and_then(|value| value.strip_suffix(']')) {
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return false;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    if host
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Strictly accept `http(s)://host:port` without credentials, path, query or
/// fragment. An empty string clears the local proxy. Error messages never echo
/// the supplied URL because it may contain credentials.
fn validate_proxy(raw: &str) -> Result<&str> {
    if raw.is_empty() {
        return Ok(raw);
    }
    ensure!(raw.len() <= MAX_PROXY_LEN, "代理地址过长，最多 512 个字符。");
    ensure!(
        !raw.chars().any(|c| c.is_whitespace() || c.is_control()),
        "代理地址不能包含空白或控制字符。"
    );
    let (scheme, authority) = raw
        .split_once("://")
        .context("代理地址必须为 HTTP(S) host:port。")?;
    ensure!(
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"),
        "代理地址仅支持 HTTP(S)。"
    );
    ensure!(!authority.is_empty(), "代理地址缺少主机和端口。");
    ensure!(
        !authority.contains(['/', '?', '#', '@', '\\']),
        "代理地址不能包含凭据、路径、查询或片段。"
    );
    let (host, port) = authority
        .rsplit_once(':')
        .context("代理地址必须包含主机和端口。")?;
    ensure!(!host.is_empty() && !port.is_empty(), "代理地址缺少主机或端口。");
    ensure!(
        port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().ok().is_some_and(|value| value != 0),
        "代理端口无效。"
    );
    ensure!(valid_host(host), "代理主机无效。");
    Ok(raw)
}

// Keep last-path diagnostics separate. SSH helpers never rewrite the policy
// file or take its lock, and unrelated peers cannot block each other.
fn observation(state:&Path, peer:&mesh::Profile) -> PathBuf {
    state.join("mesh").join(format!("route-last-{}.json",peer.endpoint))
}

pub(super) fn record(state:&Path, peer:&mesh::Profile, path:&str, ms:u64, handshake_ms:u64, reused:bool, reason:&str) {
    let _ = write_json(&observation(state,peer), &json!({
        "member":peer.member,"incarnation":peer.incarnation,
        "last":{"path":path,"ms":ms,"handshake_ms":handshake_ms,"reused":reused,"reason":reason,"at":now_unix()}
    }));
}

fn view(state:&Path, settings:&Settings, peer:&mesh::Profile) -> Value {
    let mode=settings.routes.get(&peer.endpoint).filter(|r|r.matches(peer))
        .map_or("auto",|r|r.mode.as_str());
    let last=super::json_file(&observation(state,peer)).ok()
        .filter(|row|row["member"]==peer.member && row["incarnation"]==peer.incarnation)
        .map(|row|row["last"].clone());
    json!({"mode":mode,"last":last,"configured":!settings.proxy.is_empty()})
}

fn carrier(state:&Path,peer:&mesh::Profile,settings:&Settings,public:&Public)->Result<Force>{
    let local=mesh::current_profile(state)?.context("缺少本机成员身份。")?;
    ensure!(public.gateway>=1024,"请重新获取目标网关端口。");
    Ok(Force::Public(public::PublicRoute{
        destination:public::destination(&public.address)?,
        proxy:public::local_proxy(&settings.proxy)?,
        gateway:public.gateway,
        binding:ssh_binding(&local,peer),
    }))
}

// Only an authenticated probe may update the loopback hint. Never take
// the public destination or proxy from a peer or a shared directory.
pub(super) fn refresh_gateway(state:&Path,id:&str,member:&str,incarnation:&str,port:u16)->Result<()> {
    if port<1024 || !settings_path(state).is_file(){return Ok(())}
    let _guard=super::exclusive_lock(state.join(LOCK_FILE))?;
    let mut settings=load(state)?;
    if let Some(public)=settings.routes.get_mut(id)
        .filter(|r|r.member==member && r.incarnation==incarnation)
        .and_then(|r|r.public.as_mut()) {
        if public.gateway!=port || public.manual {
            public.gateway=port;
            public.manual=false;
            save(state,&settings)?;
        }
    }
    Ok(())
}

pub(super) fn public_route(state:&Path,peer:&mesh::Profile)->Result<Force>{
    let settings=load(state)?;
    let public=settings.routes.get(&peer.endpoint).filter(|r|r.matches(peer))
        .and_then(|r|r.public.as_ref()).context("请先保存目标设备的公网 SSH 地址。")?;
    carrier(state,peer,&settings,public)
}

pub(super) fn policy(state:&Path, endpoint:&str) -> Result<(String,Option<Force>)> {
    let settings=load(state)?;
    let Some(route)=settings.routes.get(endpoint).filter(|r|r.mode!="auto") else{return Ok(("auto".into(),None))};
    let Some(peer)=mesh::active(state)?.into_iter().find(|p|p.endpoint==endpoint && route.matches(p))
        else{return Ok(("auto".into(),None))};
    let proxy=validate_proxy(&settings.proxy)?;
    ensure!(route.mode!="only" || !proxy.is_empty(),"仅代理模式需要有效的本机代理设置。");
    let force=if proxy.is_empty(){None}
        else if let Some(address)=&route.public{
            let choice=carrier(state,&peer,&settings,address);
            if route.mode=="only"{Some(choice?)}else{choice.ok()}
        }
        else{Some(Force::Proxy(proxy.to_owned()))};
    Ok((route.mode.clone(),force))
}

pub(super) fn operate(state:&Path, v:&Value,
    selected:impl Fn(&str,Option<&Value>)->Result<(String,Value)>, changed:impl Fn(&str)) -> Result<Value> {
    let endpoint=v["endpoint"].as_str().context("请选择设备。")?;
    let probe=v["action"]=="route-probe";
    let writing=match v.get("save") {
        None=>false,Some(Value::Bool(b)) if !probe=>*b,_=>anyhow::bail!("保存标记无效。")
    };
    let guard=writing.then(||super::exclusive_lock(state.join(LOCK_FILE))).transpose()?;
    let mut settings=load(state)?;
    if endpoint=="local" {
        ensure!(!probe && v.get("mode").is_none(),"请选择远端设备。");
        if writing {
            let proxy=validate_proxy(v["proxy"].as_str().context("本机代理地址无效。")?)?;
            if proxy!=settings.proxy {
                settings.proxy=proxy.to_owned();
                save(state,&settings)?;
                drop(guard);
                for (id,r) in &settings.routes {
                    if matches!(r.mode.as_str(),"direct"|"proxy"|"only"){changed(id);}
                }
            }
        }
        return Ok(json!({"proxy":settings.proxy}));
    }
    ensure!(v.get("proxy").is_none(),"代理地址只能在本机设置。");
    let token=v["connection"].as_str().filter(|s|!s.is_empty()).context("请重新选择设备。")?;
    let check=||->Result<(mesh::Profile,Option<u16>)>{
        let (generation,entry)=selected(endpoint,Some(&v["connection"]))?;
        ensure!(generation==token,"设备连接已变化。");
        let advertised=entry["result"]["node"]["mesh_gateway_port"].as_u64()
            .or_else(||entry["last_node"]["mesh_gateway_port"].as_u64())
            .and_then(|n|u16::try_from(n).ok()).filter(|n|*n>=1024);
        let peer=mesh::active(state)?.into_iter().find(|p|p.endpoint==endpoint && p.ssh_access.is_some()
            && entry["mesh_member"]==p.member && entry["mesh_incarnation"]==p.incarnation)
            .context("请重新选择已授权的桌面设备。")?;
        Ok((peer,advertised))
    };
    let (peer,advertised)=check()?;
    if probe {
        let path=v["path"].as_str().filter(|p|PATHS.contains(p)).context("线路类型无效。")?;
        if path=="proxy" {ensure!(!validate_proxy(&settings.proxy)?.is_empty(),"请先在本机设置代理。");}
        let result=super::mesh_gateway::probe(state,&peer,path,&settings.proxy)?;
        ensure!(peer.same_enrollment(&check()?.0),"目标成员已变化。");
        return Ok(result);
    }
    if writing {
        let mut route=settings.routes.remove(endpoint).filter(|r|r.matches(&peer)).unwrap_or_else(||Route{
            mode:"auto".into(),member:peer.member.clone(),incarnation:peer.incarnation.clone(),public:None});
        if let Some(addr)=v.get("public_ssh") {
            ensure!(v.get("mode").is_none(),"请单独保存公网地址。");
            let addr=addr.as_str().context("无效的公网地址。")?.trim();
            route.public=if addr.is_empty(){None}else{
                let address=public::destination(addr)?.to_string();
                let manual=if v["gateway_port"].is_null(){None}else{
                    Some(v["gateway_port"].as_u64().and_then(|n|u16::try_from(n).ok()).filter(|n|*n>=1024)
                        .context("网关回环端口无效。")?)
                };
                ensure!(advertised.is_none() || manual.is_none() || manual==advertised,"请使用目标上报的网关端口。");
                Some(Public{address,gateway:advertised.or(manual).context("请检查目标连接，或填写旧版设备的网关回环端口。")?,manual:advertised.is_none()})
            };
        }else{
            let mode=v["mode"].as_str().filter(|m|MODES.contains(m)).context("线路模式无效。")?;
            route.mode=mode.into();
        }
        if matches!(route.mode.as_str(),"proxy"|"only") {
            ensure!(!validate_proxy(&settings.proxy)?.is_empty(),"请先在本机设置代理。");
            if route.public.is_some(){public::local_proxy(&settings.proxy)?;}
        }
        if route.mode!="auto" || route.public.is_some(){settings.routes.insert(endpoint.into(),route);}
        save(state,&settings)?;
        drop(guard);
        changed(endpoint);
    }
    let mut data=view(state,&settings,&peer);
    let public=settings.routes.get(endpoint).filter(|r|r.matches(&peer)).and_then(|r|r.public.as_ref());
    data["public_ssh"]=json!(public.map_or("",|p|p.address.as_str()));
    data["gateway_port"]=json!(advertised.or_else(||public.map(|p|p.gateway)));
    data["gateway_manual"]=json!(advertised.is_none() && public.is_some_and(|p|p.manual));
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh::fixture::member;

    #[test]
    fn proxy_urls_are_strict_and_do_not_echo_secrets(){
        for value in ["http://127.0.0.1:8080","https://[::1]:443",""] {
            assert_eq!(validate_proxy(value).unwrap(),value);
        }
        for value in ["http://user:secret@host:80","socks5://host:80","http://host:0","http://host:80/","http://host:80?secret","http://host:80#secret"] {
            assert!(!validate_proxy(value).unwrap_err().to_string().contains("secret"));
        }
    }

    #[test]
    fn projection_keeps_only_current_route_bindings_and_unrelated_files() -> Result<()> {
        use crate::node::{peers::Peers, transport::ssh_binding};
        let tmp=tempfile::tempdir()?;
        let remote=tempfile::tempdir()?;
        let state=tmp.path();
        let local=member(state,1);
        let peer=member(remote.path(),2);
        let mut old=local.clone();
        old.incarnation="03".repeat(16);
        let config=|binding:&str|state.join("mesh").join(format!("peer-{}-{}-{binding}.conf", peer.endpoint,peer.incarnation));
        let current=config(&ssh_binding(&local,&peer));
        let legacy=config(&local.incarnation);
        let stale=config(&ssh_binding(&old,&peer));
        let stale_legacy=config(&old.incarnation);
        let other=config("manual");
        for path in [&current,&legacy,&stale,&stale_legacy,&other] {fs::write(path,b"fixture")?;}
        let peers=Peers::open(state.into(),18769,std::sync::Arc::new(|_,_|unreachable!()))?;
        peers.project_members(&[peer],&Default::default(),&Default::default(),false)?;
        assert!(current.exists() && legacy.exists() && other.exists());
        assert!(!stale.exists() && !stale_legacy.exists());
        peers.project_members(&[],&Default::default(),&Default::default(),true)?;
        assert!(!current.exists() && !legacy.exists() && other.exists());
        peers.close();
        Ok(())
    }

    #[test]
    fn bound_policy_and_last_business_path_are_independent() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let remote=tempfile::tempdir()?;
        let state=tmp.path();
        let local=member(state,1);
        mesh::create(state,&local)?;
        let peer=member(remote.path(),2);
        mesh::admit(state,&peer)?;
        let changed=std::cell::RefCell::new(Vec::new());
        let action=|v:Value|operate(state,&v,|_,_|Ok(("gen".into(),json!({
            "mesh_member":peer.member,"mesh_incarnation":peer.incarnation
        }))),|id|changed.borrow_mut().push(id.to_owned()));
        let request=json!({"endpoint":peer.endpoint,"connection":"gen","mode":"only","save":true});
        assert!(action(request.clone()).is_err());
        action(json!({"endpoint":"local","save":true,"proxy":"http://localhost:7890"}))?;
        let mut stale=request.clone();
        stale["connection"]="old".into();
        assert!(action(stale).is_err());
        action(request)?;
        assert_eq!(policy(state,&peer.endpoint)?.0,"only");
        assert_eq!(policy(state,&local.endpoint)?.0,"auto");
        assert!(super::super::mesh_gateway::probe(state,&peer,"bogus","").is_err());
        assert_eq!(changed.borrow().as_slice(),[peer.endpoint.clone()]);
        let public=json!({"endpoint":peer.endpoint,"connection":"gen","save":true,"public_ssh":"1.2.3.4:443"});
        assert!(action(public.clone()).is_err());
        let mut public=public;
        public["gateway_port"]=38000.into();
        assert_eq!(action(public.clone())?["mode"],"only");
        refresh_gateway(state,&peer.endpoint,&peer.member,"old",38001)?;
        let Some(Force::Public(before))=policy(state,&peer.endpoint)?.1 else{panic!("lost public route")};
        assert_eq!(before.gateway,38000);
        refresh_gateway(state,&peer.endpoint,&peer.member,&peer.incarnation,38002)?;
        let Some(Force::Public(after))=policy(state,&peer.endpoint)?.1 else{panic!("lost new route")};
        assert_eq!(after.gateway,38002);
        assert!(after.command(state,&local.endpoint, std::time::Duration::from_secs(5)).is_err());
        let cmd=after.command(state,&peer.endpoint,std::time::Duration::from_secs(5))?;
        let argv:Vec<_>=cmd.get_args().map(|a|a.to_string_lossy()).collect();
        for option in ["StrictHostKeyChecking=yes","127.0.0.1:38002","BatchMode=yes","-W","1.2.3.4"] {
            assert!(argv.iter().any(|a|a==option));
        }
        assert!(argv.iter().any(|a|a.starts_with("HostKeyAlias=weviar-")));
        assert!(argv.iter().any(|a|a.ends_with(" __route-connect 127.0.0.1:7890 1.2.3.4:443")));
        action(json!({"endpoint":"local","save":true,"proxy":"https://localhost:7890"}))?;
        assert!(policy(state,&peer.endpoint).is_err(),"严格模式不允许代理类型变化后静默绕行");
        action(json!({"endpoint":"local","save":true,"proxy":"http://localhost:7890"}))?;
        public["public_ssh"]="".into();
        action(public)?;
        assert!(matches!(policy(state,&peer.endpoint)?.1,Some(Force::Proxy(_))));
        record(state,&peer,"proxy",5042,42,true,"首选直连超时");
        let mut next=peer.clone();
        next.incarnation="new".into();
        let settings=load(state)?;
        assert_eq!(view(state,&settings,&peer)["last"]["ms"],5042);
        assert_eq!(view(state,&settings,&peer)["last"]["handshake_ms"],42);
        assert_eq!(view(state,&settings,&next),json!({"mode":"auto","configured":true,"last":null}));
        action(json!({"endpoint":"local","save":true,"proxy":""}))?;
        assert!(policy(state,&peer.endpoint).is_err());
        action(json!({"endpoint":peer.endpoint,"connection":"gen","mode":"direct","save":true}))?;
        changed.borrow_mut().clear();
        action(json!({"endpoint":"local","save":true,"proxy":"http://localhost:7888"}))?;
        assert_eq!(changed.borrow().as_slice(),[peer.endpoint.clone()]);
        Ok(())
    }
}
