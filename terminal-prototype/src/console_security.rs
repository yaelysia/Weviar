//! Account-local console bootstrap and a credential-holding browser proxy.
//! The browser never receives the backend credential or TLS trust descriptor.
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{ffi::{c_char,CStr,CString}, fs, io::{self,Read,Write}, path::{Path,PathBuf}, panic::{catch_unwind,AssertUnwindSafe}};

#[path = "console/private.rs"]
mod private;
#[path = "console/proxy.rs"]
mod proxy;
pub use proxy::{Config, Proxy, Transport};
pub(crate) use proxy::owned_get;

#[derive(Clone, Serialize, Deserialize)]
pub struct Descriptor {
    pub protocol: u8,
    pub instance: String,
    pub port: u16,
    pub credential: String,
    pub ca_der: String,
    pub leaf_der: String,
    pub owner: String,
    pub state: PathBuf,
    #[serde(flatten)]
    pub extra: serde_json::Map<String,Value>,
}
impl Descriptor {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.protocol==1 && self.port!=0 && self.instance.len()>=32 && self.instance.len()<=128
            && self.instance.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-'||b==b'_'),"控制台实例无效。");
        ensure!(self.credential.len()>=32 && self.credential.len()<=256
            && self.credential.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-'||b==b'_'),"控制台凭证无效。");
        let text=self.state.to_string_lossy();let raw=text.as_bytes();
        let absolute=text.starts_with('/') || text.starts_with("\\\\")
            || (raw.len()>=3 && raw[0].is_ascii_alphabetic() && raw[1]==b':' && matches!(raw[2],b'/'|b'\\'));
        ensure!(!self.owner.is_empty() && absolute,"控制台账户或状态目录无效。");
        ensure!(self.ca_der.len()<=16384 && self.leaf_der.len()<=16384,"控制台证书过大。");
        Ok(())
    }
}

pub fn certificate() -> Result<Value> {
    use rcgen::{CertificateParams,KeyPair,Issuer,IsCa,BasicConstraints,DnType,KeyUsagePurpose,ExtendedKeyUsagePurpose};
    let key=KeyPair::generate()?;
    let mut params=CertificateParams::new(Vec::<String>::new())?;
    params.is_ca=IsCa::Ca(BasicConstraints::Constrained(0));
    params.distinguished_name.push(DnType::CommonName,"Weviar process CA");
    params.key_usages=vec![KeyUsagePurpose::KeyCertSign,KeyUsagePurpose::DigitalSignature];
    let ca=params.self_signed(&key)?;
    let issuer=Issuer::new(params,key);
    let key=KeyPair::generate()?;
    let mut params=CertificateParams::new(vec!["localhost".into()])?;
    params.distinguished_name.push(DnType::CommonName,"Weviar console");
    params.key_usages=vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages=vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension=true;
    let certificate=params.signed_by(&key,&issuer)?;
    Ok(json!({"certificate_pem":certificate.pem(),"private_key_pem":key.serialize_pem(),
        "ca_der":STANDARD.encode(ca.der()),"leaf_der":STANDARD.encode(certificate.der())}))
}

pub fn runtime() -> Result<PathBuf> {private::runtime()}

pub(crate) fn health(state:&Path,timeout:std::time::Duration)->Result<Value> {
    let descriptor=read_descriptor(state)?;
    let proxy=Proxy::start(Config{descriptor,transport:Transport::Local,listen:0})?;
    let (status,_,data)=owned_get(proxy.url(),"/health",timeout,64*1024)?;
    ensure!(status==200,"控制台未返回有效健康状态。");
    Ok(serde_json::from_slice(&data)?)
}

pub(crate) fn read_private(path:&Path)->Result<Value> {
    private::check_file(path)?;
    let file=fs::File::open(path)?;
    ensure!(file.metadata()?.len()<=64*1024,"控制台定位记录过大。");
    Ok(serde_json::from_reader(file.take(64*1024))?)
}

#[cfg(windows)]
pub(crate) fn write_private_record(path: &Path, value: &Value) -> Result<()> {
    private::write_json(path, value)
}

pub fn read_descriptor(state:&Path)->Result<Descriptor> {
    let home=runtime()?;
    let owner=crate::node::manage::account_name()?;
    for entry in fs::read_dir(home)? {
        let path=entry?.path();
        if path.extension().is_none_or(|v|v!="json") || path.file_name().unwrap().to_string_lossy().starts_with("node-") {continue;}
        let value=match read_private(&path) {
            Ok(value)=>value,
            Err(error) if error.downcast_ref::<io::Error>().is_some_and(|e|e.kind()==io::ErrorKind::NotFound)=>continue,
            Err(error)=>return Err(error),
        };
        let Ok(descriptor)=serde_json::from_value::<Descriptor>(value) else {continue};
        if same_file::is_same_file(state,&descriptor.state).unwrap_or(false) {
            descriptor.validate()?;
            ensure!(same_account(&descriptor.owner,&owner),"控制台账户不匹配。");
            return Ok(descriptor);
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound,"控制台尚未发布经过账户验证的实例，请启动或升级组件。").into())
}

pub fn same_account(first:&str,second:&str)->bool {
    if cfg!(windows) {caseless::default_case_fold_str(first)==caseless::default_case_fold_str(second)} else {first==second}
}

/// The native node publishes only a private locator. Never take this path from
/// remote node-info, a browser URL or an arbitrary request body.
pub(crate) fn publish_node(port:u16,state:&Path,endpoint:&str)->Result<()> {
    if endpoint.len()!=64 {return Ok(());}
    let path=runtime()?.join(format!("node-{port}.json"));
    let value=json!({"state":state,"endpoint":endpoint});
    if read_private(&path).ok().as_ref()!=Some(&value) {private::write_json(&path,&value)?;}
    Ok(())
}
pub fn node_descriptor(port:u16)->Result<Value> {
    let home=runtime()?;
    let value=read_private(&home.join(format!("node-{port}.json")))?;
    let state=Path::new(value["state"].as_str().context("控制台定位信息无效。")?);
    let descriptor=read_descriptor(state)?;
    Ok(json!({"endpoint":value["endpoint"],"descriptor":descriptor}))
}

fn ffi_json(action:impl FnOnce()->Result<Value>)->*mut c_char {
    let result=catch_unwind(AssertUnwindSafe(action)).map_err(|_|anyhow!("控制台原生接口失败。")).and_then(|v|v);
    let value=result.unwrap_or_else(|e| {
        let mut value=json!({"error":e.to_string()});
        if e.downcast_ref::<io::Error>().is_some_and(|e|e.kind()==io::ErrorKind::NotFound) {
            value["kind"]="not_found".into();
        }
        value
    });
    CString::new(value.to_string()).map(CString::into_raw).unwrap_or(std::ptr::null_mut())
}
#[no_mangle]
pub extern "C" fn wevia_console_certificate()->*mut c_char {ffi_json(certificate)}
#[no_mangle]
pub extern "C" fn wevia_console_runtime()->*mut c_char {ffi_json(||Ok(json!({"path":runtime()?})))}
#[no_mangle]
pub unsafe extern "C" fn wevia_console_read_descriptor(state:*const c_char)->*mut c_char {
    ffi_json(||{
        ensure!(!state.is_null(),"缺少控制台状态目录。");
        let state=CStr::from_ptr(state).to_str()?;
        Ok(serde_json::to_value(read_descriptor(Path::new(state))?)?)
    })
}
#[no_mangle]
pub unsafe extern "C" fn wevia_console_publish_descriptor(path:*const c_char,value:*const c_char)->*mut c_char {
    ffi_json(||{
        ensure!(!path.is_null() && !value.is_null(),"缺少控制台定位记录。");
        let path=Path::new(CStr::from_ptr(path).to_str()?);
        let home=runtime()?;
        ensure!(path.parent().is_some_and(|parent|same_file::is_same_file(parent,&home).unwrap_or(false)),
            "控制台定位记录不在当前账户运行目录。");
        let name=path.file_name().and_then(|v|v.to_str()).context("控制台定位记录文件名无效。")?;
        ensure!(name.strip_suffix(".json").is_some_and(|v|v.len()==64 && v.bytes().all(|b|b.is_ascii_hexdigit())),
            "控制台定位记录文件名无效。");
        let bytes=CStr::from_ptr(value).to_bytes();
        ensure!(bytes.len()<=64*1024,"控制台定位记录过大。");
        let descriptor:Descriptor=serde_json::from_slice(bytes)?;
        descriptor.validate()?;
        ensure!(same_account(&descriptor.owner,&crate::node::manage::account_name()?),"控制台账户不匹配。");
        private::write_json(path,&serde_json::to_value(descriptor)?)?;
        Ok(json!({"published":true}))
    })
}
#[no_mangle]
pub unsafe extern "C" fn wevia_console_proxy_start(config:*const c_char)->*mut Proxy {
    if config.is_null(){return std::ptr::null_mut();}
    catch_unwind(AssertUnwindSafe(|| -> Result<*mut Proxy> {
        let config=serde_json::from_slice(CStr::from_ptr(config).to_bytes())?;
        Ok(Box::into_raw(Box::new(Proxy::start(config)?)))
    })).ok().and_then(Result::ok).unwrap_or(std::ptr::null_mut())
}
#[no_mangle]
pub unsafe extern "C" fn wevia_console_proxy_url(proxy:*const Proxy)->*mut c_char {
    ffi_json(||Ok(json!({"url":proxy.as_ref().context("控制台代理已关闭。")?.url()})))
}
#[no_mangle]
pub unsafe extern "C" fn wevia_console_proxy_drop(proxy:*mut Proxy) {
    if !proxy.is_null(){drop(Box::from_raw(proxy));}
}

pub fn proxy_stdio()->Result<()> {
    use std::io::BufRead;
    let mut input=io::stdin().lock();
    let mut line=String::new();
    (&mut input).take(64*1024+1).read_line(&mut line)?;
    ensure!(line.len()<=64*1024 && line.ends_with('\n'),"控制台代理启动参数无效。");
    let proxy=Proxy::start(serde_json::from_str(&line)?)?;
    println!("{}",json!({"url":proxy.url()}));io::stdout().flush()?;
    let mut byte=[0];
    // The supervising process owns this pipe. Its EOF tears down listeners,
    // keepalive channels and long-lived event streams together.
    while input.read(&mut byte)?!=0 {}
    drop(proxy); Ok(())
}
