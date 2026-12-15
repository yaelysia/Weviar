//! Windows login preference for the local panel. The Run value itself is
//! the source of truth; no setting is copied into an update slot.
use super::*;
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
        RRF_NOEXPAND, RRF_RT_REG_SZ,
    },
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub(super) struct LoginEntry<'a> {
    key: &'a str,
    name: String,
    state: &'a Path,
    port: u16,
    workbench: bool,
}

impl Node {
    pub(super) fn login_entry(&self) -> LoginEntry<'_> {
        LoginEntry {
            key: RUN,
            name: format!("Weviar 织域 ({})", &self.state_id[..16]),
            state: &self.state,
            port: self.port,
            workbench: self.workbench,
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn checked(code: u32) -> Result<()> {
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32).into());
    }
    Ok(())
}

impl LoginEntry<'_> {
    fn arguments(&self) -> Result<String> {
        let state = self.state.to_str().context("状态目录无法表示为 Windows 启动路径。")?;
        ensure!(self.state.is_absolute(), "启动项需要绝对状态目录。");
        let trailing = if state.ends_with('\\') { "\\" } else { "" };
        Ok(format!(r#" start --state "{state}{trailing}""#))
    }

    fn command(&self, launcher: &Value) -> Result<String> {
        let path = launcher["path"].as_str().context("请先在「织域更新」中登记原安装目录的启动器。")?;
        let mut command = format!("\"{path}\"{}", self.arguments()?);
        if self.workbench {
            command.push_str(" --workbench");
        }
        if self.port != 18769 {
            command.push_str(&format!(" --loopback-port {}", self.port));
        }
        ensure!(command.encode_utf16().count() <= 260, "启动命令超过 Windows 的 260 字符限制，请缩短安装目录路径。");
        Ok(command)
    }

    fn read(&self) -> Result<Option<String>> {
        let mut data = [0u16; 261];
        let mut bytes = std::mem::size_of_val(&data) as u32;
        let code = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, wide(self.key).as_ptr(), wide(&self.name).as_ptr(),
                RRF_RT_REG_SZ | RRF_NOEXPAND, ptr::null_mut(), data.as_mut_ptr().cast(), &mut bytes)
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        checked(code).context("无法读取当前用户的 Windows 启动项。")?;
        let command = String::from_utf16(&data[..bytes as usize / 2])?;
        let command = command.trim_end_matches('\0');
        let args = self.arguments()?;
        ensure!(command.strip_prefix('"').and_then(|s| s.split_once('"'))
            .is_some_and(|(exe,rest)| exe.ends_with(r"\Wevia.exe") && rest.strip_prefix(&args)
                .is_some_and(|suffix| {
                    let port = suffix.strip_prefix(" --workbench").unwrap_or(suffix);
                    port.is_empty() || port.strip_prefix(" --loopback-port ").is_some_and(|s| s.parse::<u16>().is_ok())
                })),
            "同名启动项不属于当前节点，未修改。");
        Ok(Some(command.to_owned()))
    }

    pub(super) fn status(&self, launcher: &Value) -> Value {
        let current = match self.read() {
            Ok(value) => value,
            Err(e) => return json!({"error":format!("{e:#}")}),
        };
        let message = match self.command(launcher) {
            Err(e) => Some(e.to_string()),
            Ok(expected) if current.as_ref().is_some_and(|s| *s != expected) =>
                Some("启动器或端口已变化，请关闭后重新开启自动启动。".to_owned()),
            _ => None,
        };
        json!({"enabled":current.is_some(),"message":message})
    }

    pub(super) fn set(&self, launcher: &Value, enabled: bool) -> Result<()> {
        let current = self.read()?;
        let expected = enabled.then(|| self.command(launcher)).transpose()?;
        if current == expected {
            return Ok(());
        }
        let key = wide(self.key);
        let name = wide(&self.name);
        let code = if let Some(command) = &expected {
            ensure!(launcher["phase"] != "pending", "启动器正在更新，请稍后重试。");
            let data = wide(command);
            unsafe {
                RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ,
                    data.as_ptr().cast(), std::mem::size_of_val(data.as_slice()) as u32)
            }
        } else {
            unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) }
        };
        checked(code).context("无法修改当前用户的 Windows 启动项。")?;
        ensure!(self.read()? == expected, "Windows 启动项已变化，请刷新后重试。");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::RegDeleteKeyW;

    // Exercise native reads/writes under an isolated key, never Windows Run.
    struct TestKey(String);
    impl Drop for TestKey {
        fn drop(&mut self) {
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide(&self.0).as_ptr()); }
        }
    }

    #[test]
    fn login_toggle_survives_update_and_remains_removable_without_launcher() -> Result<()> {
        let key = TestKey(format!(r"Software\Weviar-Login-Test-{}", std::process::id()));
        let temp = tempfile::tempdir()?;
        let dir = dunce::canonicalize(temp.path())?;
        let state = dir.join("节点 数据");
        let base = dir.join("Weviar 测试/app");
        let slot = "v1.0.1-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let updated = state.join("updates/versions").join(slot).join("app");
        for (app, version) in [(&base,"1.0.0"), (&updated,"1.0.1")] {
            fs::create_dir_all(app)?;
            crate::node::write_json(&app.join("wevia-release.json"), &json!({
                "repository":"yaelysia/Weviar", "node_runtime":"rust", "version":version
            }))?;
            fs::write(crate::node::launcher(app)?, b"fixture")?;
        }
        let entry = LoginEntry { key:&key.0, name:"Weviar 测试".into(), state:&state, port:18769, workbench:false };
        let program = crate::node::launcher(&base)?;
        let missing = update::launcher_status(&state, &base);
        assert!(entry.set(&missing,true).is_err());
        assert_eq!(entry.read()?,None);
        update::register_launcher(&state,&program,Some(&base))?;
        let launcher = update::launcher_status(&state,&base);
        entry.set(&launcher,true)?;
        entry.set(&launcher,true)?;
        assert_eq!(entry.read()?.unwrap(),format!(r#""{}" start --state "{}""#,program.display(),state.display()));
        crate::node::write_json(&state.join("updates/current.json"), &json!({"version":"1.0.1","slot":slot}))?;
        assert_eq!(update::check_registered_launcher(&state,&updated)?, base);
        assert!(update::check_registered_launcher(&state,&base).is_err());
        let new = update::launcher_status(&state,&updated);
        assert_eq!(entry.status(&new),json!({"enabled":true,"message":null}));
        let other = LoginEntry { state:&dir, name:entry.name.clone(), ..entry };
        assert!(other.set(&new,false).is_err());
        assert_eq!(entry.status(&new)["enabled"],true);
        fs::remove_file(program)?;
        let missing = update::launcher_status(&state,&updated);
        assert!(entry.status(&missing)["message"].is_string());
        entry.set(&missing,false)?;
        entry.set(&missing,false)?;
        assert_eq!(entry.read()?,None);
        Ok(())
    }

    #[test]
    fn custom_login_options_and_windows_length_limit() -> Result<()> {
        let entry = LoginEntry { key:"", name:String::new(), state:Path::new(r"C:\我的 目录"),
            workbench:true, port:24567 };
        let command = entry.command(&json!({"path":r"C:\Program Files\Weviar\Wevia.exe"}))?;
        assert_eq!(command,r#""C:\Program Files\Weviar\Wevia.exe" start --state "C:\我的 目录" --workbench --loopback-port 24567"#);
        assert!(entry.command(&json!({"path":"a".repeat(260)})).is_err());
        Ok(())
    }
}
