//! A local Windows account can open its management pipe from any logon session.
use super::{data_home, private_directory, write_json};
use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::json;
use std::{fs, io, mem, path::PathBuf, ptr};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
};

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn for_user(sid: &str) -> io::Result<Self> {
        // Explicit owner and protected DACL. The account SID is stable across
        // desktop and SSH logons, unlike their per-logon SIDs.
        let sddl: Vec<_> = format!("O:{sid}D:P(A;;GA;;;{sid})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut raw = ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut raw, ptr::null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn instance(name: &str, sid: &str, first: bool) -> io::Result<NamedPipeServer> {
    let descriptor = Descriptor::for_user(sid)?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    unsafe {
        ServerOptions::new()
            .reject_remote_clients(true)
            .first_pipe_instance(first)
            .create_with_security_attributes_raw(name, (&mut attributes as *mut SECURITY_ATTRIBUTES).cast())
    }
}

pub(super) struct Listener {
    locator: PathBuf,
    name: String,
    sid: String,
    server: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind(port: u16) -> Result<Self> {
        let home = data_home()?;
        private_directory(&home)?;
        let locator = home.join(format!("node-management-{port}.json"));
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).map_err(|e| anyhow!("{e}"))?;
        let suffix = URL_SAFE_NO_PAD.encode(random);
        let name = format!(r"\\.\pipe\wevia-manage-{suffix}");
        let sid = crate::system::current_user_sid()?;
        let server = instance(&name, &sid, true)?;
        write_json(&locator, &json!({"pipe":suffix}))?;
        Ok(Self { locator, name, sid, server })
    }

    pub(super) async fn connect(&self) -> io::Result<()> {
        self.server.connect().await
    }

    pub(super) fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let next = instance(&self.name, &self.sid, false)?;
        Ok(mem::replace(&mut self.server, next))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.locator);
    }
}
