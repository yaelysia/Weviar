use super::rclone::{self, Env};
use super::runtime::{Host, Peer, Runtime};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(super) fn home() -> Result<PathBuf> {
    std::env::home_dir().context("无法取得主目录。")
}

fn drive(s: &str) -> Option<(char, &str)> {
    let s = s.strip_prefix('/').unwrap_or(s);
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'/')
    {
        Some((
            (b[0] as char).to_ascii_uppercase(),
            s[2..].strip_prefix('/').unwrap_or(&s[2..]),
        ))
    } else {
        None
    }
}

pub(super) fn posix_normal(path: &str) -> String {
    let absolute = path.starts_with('/');
    let slash = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if absolute {
        "/"
    } else {
        ""
    };
    let mut parts = Vec::new();
    for part in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if part == ".." {
            if parts.last().is_some_and(|p| *p != "..") {
                parts.pop();
                continue;
            }
            if absolute {
                continue;
            }
        }
        parts.push(part);
    }
    format!("{slash}{}", parts.join("/"))
}

pub(super) fn join(parent: &str, name: &str, local: bool) -> String {
    if local {
        return Path::new(parent).join(name).to_string_lossy().into();
    }
    if parent.is_empty() || parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn local_path(path: &str) -> PathBuf {
    let path: PathBuf = Path::new(path).components().collect();
    #[cfg(windows)]
    if let Some(s) = path.to_str() {
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_lowercase() && bytes[1] == b':' {
            return PathBuf::from(format!(
                "{}{}",
                (bytes[0] as char).to_ascii_uppercase(),
                &s[1..]
            ));
        }
    }
    path
}

#[derive(Clone)]
pub(super) struct Location {
    pub source: String,
    pub path: String,
    pub argument: String,
    pub name: String,
    pub parent: String,
    pub peer: Option<Peer>,
}

impl Location {
    pub fn windows_peer(&self) -> bool {
        self.peer.as_ref().is_some_and(|p| p.platform == "windows")
    }
    pub fn crumbs(&self) -> Vec<Value> {
        if self.source == "local" {
            let mut crumbs:Vec<_>=Path::new(&self.path).ancestors().map(|p|json!({"path":p,
                "name":p.file_name().map(|n|n.to_string_lossy().into_owned()).unwrap_or_else(||p.to_string_lossy().into_owned())})).collect();
            crumbs.reverse();
            return crumbs;
        }
        let (root, name) =
            if let Some((letter, rest)) = drive(&self.path).filter(|_| self.windows_peer()) {
                (
                    &self.path[..self.path.len() - rest.len()],
                    format!("{letter}:"),
                )
            } else {
                let root = if self.path.starts_with("//") {
                    "//"
                } else if self.path.starts_with('/') {
                    "/"
                } else {
                    ""
                };
                (
                    root,
                    if root.is_empty() {
                        self.source.strip_prefix("remote/").unwrap_or("~").into()
                    } else {
                        root.into()
                    },
                )
            };
        let mut parent = root.to_owned();
        let mut crumbs = vec![json!({"name":name,"path":root})];
        for part in self.path[root.len()..]
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
        {
            parent = join(&parent, part, false);
            crumbs.push(json!({"name":part,"path":parent}));
        }
        crumbs
    }
}

pub(super) fn resolve(
    rt: &Runtime,
    host: &impl Host,
    v: &Value,
    env: &mut Env,
    names: &[String],
) -> Result<Location> {
    let native_input = v["native_path"] == true;
    let path = v["path"].as_str().context("存储路径无效。")?;
    ensure!(!path.contains('\0'), "存储路径无效。");
    if native_input {
        // A POSIX filename can contain a tab or newline. Convert the native
        // path before applying the text constraints on Rclone Standard paths.
        let native = resolve_path(rt, host, v, path, env, names)?;
        let display = super::project_path::translate(&rt.program()?, &native, true)?;
        ensure!(!display.bytes().any(|b| b < 32), "存储显示路径无效。");
        return resolve_path(rt, host, v, &display, env, names);
    }
    ensure!(!path.bytes().any(|b| b < 32), "存储路径无效。");
    resolve_path(rt, host, v, path, env, names)
}

fn resolve_path(
    rt: &Runtime,
    host: &impl Host,
    v: &Value,
    path: &str,
    env: &mut Env,
    names: &[String],
) -> Result<Location> {
    ensure!(v.is_object(), "请选择存储位置。");
    ensure!(
        v["path_error"].is_null() || v["path_error"] == "" || v["path_error"] == false,
        "此位置有多个同名项目，请先在存储服务中重命名，再打开或复制。"
    );
    let source = v["source"].as_str().context("存储路径无效。")?;
    if source == "local" {
        let p = local_path(path);
        ensure!(p.is_absolute(), "请输入本机的绝对路径。");
        return Ok(Location {
            source: source.into(),
            path: p.to_string_lossy().into(),
            argument: p.to_string_lossy().into(),
            name: p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            parent: p.parent().unwrap_or(&p).to_string_lossy().into(),
            peer: None,
        });
    }
    let (kind, key) = source.split_once('/').context("找不到这个存储位置。")?;
    let mut path = path.to_owned();
    let mut peer = None;
    let alias = match kind {
        "remote" if rclone::valid_remote(key) => {
            ensure!(names.iter().any(|n| n == key), "找不到这个 Rclone 远端。");
            if let Some(revision)=v.get("cloud_revision") {
                rt.check_cloud_revision(&rt.program()?,revision.as_str().context("云盘配置代次无效。")?)?;
            }
            key.to_owned()
        }
        "peer"
            if key.len() == 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            let p = host
                .peers()?
                .into_iter()
                .find(|p| p.endpoint == key)
                .context("本机尚未配置此设备的访问授权。")?;
            if let Some(connection) = v.get("connection") {
                ensure!(
                    connection == &p.connection,
                    "存储连接已变更，请重新浏览并选择文件。"
                );
            }
            let alias = format!("wevia_{}_{}", rt.alias_prefix()?, key);
            let prefix = format!("RCLONE_CONFIG_{}_", alias.to_ascii_uppercase());
            if !env.contains_key(&format!("{prefix}TYPE")) {
                let mut ssh = host.ssh(key, &p.connection)?;
                let dest = ssh.pop().context("缺少 SSH 目标。")?;
                ensure!(ssh.pop().as_deref() == Some("-tt"), "SSH 参数无效。");
                ssh.extend([
                    "-T".into(),
                    "-o".into(),
                    "StrictHostKeyChecking=yes".into(),
                    dest,
                ]);
                env.insert(format!("{prefix}TYPE"), "sftp".into());
                env.insert(
                    format!("{prefix}SSH"),
                    ssh.iter()
                        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
                        .collect::<Vec<_>>()
                        .join(" "),
                );
                env.insert(
                    format!("{prefix}SHELL_TYPE"),
                    if p.platform == "windows" {
                        "powershell"
                    } else {
                        "unix"
                    }
                    .into(),
                );
                env.insert(format!("{prefix}DISABLE_HASHCHECK"), "true".into());
            }
            if p.platform == "windows" {
                path = path.replace('\\', "/");
                if let Some((d, rest)) = drive(&path) {
                    path = format!("/{d}:/{rest}");
                }
            }
            peer = Some(p);
            alias
        }
        _ => bail!("找不到这个存储位置。"),
    };
    path = posix_normal(&path);
    let drive_root = peer.as_ref().is_some_and(|p| p.platform == "windows")
        && drive(&path).is_some_and(|(_, s)| s.is_empty());
    if drive_root {
        path = format!("{}/", path.trim_end_matches('/'));
    }
    let trim = path.trim_end_matches('/');
    let name = if drive_root {
        ""
    } else {
        trim.rsplit('/').next().unwrap_or("")
    };
    let parent = if drive_root {
        path.as_str()
    } else if let Some((p, _)) = trim.rsplit_once('/') {
        if p.is_empty() {
            "/"
        } else {
            p
        }
    } else if peer.is_some() && (path.is_empty() || path.starts_with('/')) {
        "/"
    } else {
        ""
    };
    Ok(Location {
        source: source.into(),
        name: name.into(),
        parent: parent.into(),
        argument: format!("{alias}:{path}"),
        path,
        peer,
    })
}

pub(super) fn roots() -> Vec<String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
        let mask = unsafe { GetLogicalDrives() };
        (0..26)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| format!("{}:\\", (b'A' + i) as char))
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec!["/".into()]
    }
}

#[cfg(target_os = "linux")]
fn xdg_directory(value: &str, home: &Path) -> PathBuf {
    let suffix = if value == "$HOME" {
        return home.to_owned();
    } else {
        value.strip_prefix("$HOME/")
    };
    let mut decoded = String::new();
    let mut chars = suffix.unwrap_or(value).chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
            decoded.push(chars.next().unwrap());
        } else {
            decoded.push(c);
        }
    }
    if suffix.is_some() {
        home.join(decoded.trim_start_matches('/'))
    } else {
        PathBuf::from(decoded)
    }
}

#[cfg(windows)]
fn shell_directory(value: &[u16]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    if !value.contains(&0) {
        return None;
    }
    let mut expanded = vec![0; 32768];
    let n = unsafe {
        ExpandEnvironmentStringsW(value.as_ptr(), expanded.as_mut_ptr(), expanded.len() as u32)
    } as usize;
    if n == 0 || n > expanded.len() {
        return None;
    }
    Some(std::ffi::OsString::from_wide(&expanded[..n - 1]).into())
}

pub(super) fn shortcuts(home: &Path) -> Vec<Value> {
    let mut values = [
        ("desktop", "桌面", home.join("Desktop")),
        ("documents", "文档", home.join("Documents")),
        ("downloads", "下载", home.join("Downloads")),
    ];
    #[cfg(target_os = "linux")]
    {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("user-dirs.dirs");
        for line in std::fs::read_to_string(config).unwrap_or_default().lines() {
            let Some((key, value)) = line.trim().split_once('=') else {
                continue;
            };
            let Some(value) = value.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                continue;
            };
            let i = match key {
                "XDG_DESKTOP_DIR" => 0,
                "XDG_DOCUMENTS_DIR" => 1,
                "XDG_DOWNLOAD_DIR" => 2,
                _ => continue,
            };
            values[i].2 = xdg_directory(value, home);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            RegGetValueW, HKEY_CURRENT_USER, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
        };
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders");
        for (i, name) in [
            "Desktop",
            "Personal",
            "{374DE290-123F-4565-9164-39C4925E467B}",
        ]
        .into_iter()
        .enumerate()
        {
            let mut data = vec![0u16; 32768];
            let mut bytes = (data.len() * 2) as u32;
            if unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    wide(name).as_ptr(),
                    RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                    std::ptr::null_mut(),
                    data.as_mut_ptr().cast(),
                    &mut bytes,
                )
            } == 0
            {
                if let Some(path) = shell_directory(&data) {
                    values[i].2 = path;
                }
            }
        }
    }
    let mut result = vec![json!({"id":"home","name":"主目录","path":home})];
    for (id, name, path) in values {
        if path != home && path.is_absolute() && path.is_dir() {
            result.push(json!({"id":id,"name":name,"path":path}));
        }
    }
    result
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_shortcuts_expand_only_an_unescaped_home_prefix() {
        let home = Path::new("/fixture-home");
        assert_eq!(xdg_directory("$HOME", home), home);
        assert_eq!(
            xdg_directory(r"$HOME/Project\$box", home),
            home.join("Project$box")
        );
        assert_eq!(
            xdg_directory(r"\$HOME/Documents", home),
            Path::new("$HOME/Documents")
        );
    }

    #[cfg(windows)]
    #[test]
    fn shell_shortcut_expands_a_plain_registry_string() {
        let value = r"%SYSTEMROOT%\Documents"
            .encode_utf16()
            .chain([0])
            .collect::<Vec<_>>();
        let path = PathBuf::from(std::env::var_os("SYSTEMROOT").unwrap()).join("Documents");
        assert_eq!(shell_directory(&value).as_deref(), Some(path.as_path()));
    }
}
