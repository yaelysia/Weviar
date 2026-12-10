use super::{rpc, session_rpc, Component, Failure, Host};
use serde_json::{json, Value};
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

type Callback = unsafe extern "C" fn(*const c_char) -> *const c_char;
struct Bridge(Callback);
impl Bridge {
    fn get(&self, input: Value) -> Result<Value, String> {
        let msg = CString::new(input.to_string()).map_err(|e| e.to_string())?;
        let ptr = unsafe { (self.0)(msg.as_ptr()) };
        if ptr.is_null() {
            return Err("节点操作失败".into());
        }
        let result: Value = serde_json::from_slice(unsafe { CStr::from_ptr(ptr) }.to_bytes())
            .map_err(|e| e.to_string())?;
        if let Some(err) = result["error"].as_str() {
            return Err(err.into());
        }
        Ok(result["value"].clone())
    }
}
impl Host for Bridge {
    fn devices(&mut self) -> Result<Value, String> {
        self.get(json!({"op":"devices"}))
    }
    fn component(&mut self, device: &Value, capability: &str) -> Result<Component, String> {
        let value = self.get(
            json!({"op":"component_url","device":device,"capability":capability,"binding":true}),
        )?;
        // Older hosts returned only the URL.
        if let Some(url) = value.as_str() {
            return Ok(Component {
                url: url.into(),
                owner_url: Some(url.into()),
                pairing: (device == "local").then(|| "local".into()),
            });
        }
        serde_json::from_value(value).map_err(|_| "组件地址无效".into())
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_capabilities_rpc(input: *const c_char, cb: Callback) -> *mut c_char {
    if input.is_null() {
        return ptr::null_mut();
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let v: Value = serde_json::from_slice(CStr::from_ptr(input).to_bytes()).ok()?;
        let req = &v["request"];
        let version = v["version"].as_str()?;
        let mut host = Bridge(cb);
        let result = if let Some(route) = v["route"].as_str() {
            session_rpc(&mut host, route, v["bearer"].as_str()?, req, version)
        } else {
            Ok(rpc(&mut host, req, version))
        };
        Some(match result {
            Ok(reply) => json!({"reply":reply}),
            Err(Failure::Unauthorized) => json!({"permission":true}),
            Err(Failure::Http(code, reason)) => json!({"status":code,"reason":reason}),
            Err(Failure::Invalid(error)) => json!({"error":error}),
        })
    }));
    result
        .ok()
        .flatten()
        .and_then(|v| CString::new(v.to_string()).ok())
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}
