//! Pigeons provides connectivity. OpenSSH remains responsible for authentication,
//! host keys and the remote account; a directory record never grants access.
use super::{json_file, private_directory, write_json};
use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

pub(super) mod broker;

const VERSION: &str = "v0.2.4";
pub const BUNDLED_VERSION: &str = "v0.2.4-weviar.1";

pub fn bundled_filename() -> String {
    format!("pigeons-{BUNDLED_VERSION}{}", std::env::consts::EXE_SUFFIX)
}
pub fn ssh_program(name: &str) -> String {
    if cfg!(windows) {
        PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()))
            .join("System32/OpenSSH")
            .join(format!("{name}.exe"))
            .to_string_lossy()
            .into_owned()
    } else {
        name.to_owned()
    }
}

#[cfg(windows)]
fn git_keyscan() -> Option<PathBuf> {
    let git = super::components::user_executable("git");
    git.iter().flat_map(|exe| exe.ancestors().skip(2).take(3))
        .map(|root| root.join("usr/bin/ssh-keyscan.exe"))
        .chain(["ProgramFiles", "ProgramW6432"].into_iter().filter_map(std::env::var_os)
            .map(|root| PathBuf::from(root).join("Git/usr/bin/ssh-keyscan.exe")))
        .chain(std::env::var_os("LOCALAPPDATA").map(|root|
            PathBuf::from(root).join("Programs/Git/usr/bin/ssh-keyscan.exe")))
        .find(|path| path.is_file())
}

pub(super) fn scan_local_host_keys(port: u16, timeout: u64) -> Result<Vec<u8>> {
    let port = port.to_string();
    let scan = |program: &std::ffi::OsStr| super::update::output(Command::new(program)
        .args(["-T", "3", "-p", &port, "127.0.0.1"]), timeout, 256 << 10);
    let system = ssh_program("ssh-keyscan");
    let result = scan(std::ffi::OsStr::new(&system));
    #[cfg(windows)]
    if result.is_err() {
        if let Some(program) = git_keyscan() {
            return scan(program.as_os_str()).context("Git 附带的 SSH 主机公钥探测也失败了。");
        }
    }
    result
}

pub fn quiet(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

pub fn atomic(path: &Path, data: &[u8], executable: bool) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("文件缺少父目录")?)?;
    tmp.write_all(data)?;
    tmp.flush()?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    let _ = executable;
    let end = Instant::now() + Duration::from_secs(1);
    loop {
        match tmp.persist(path) {
            Ok(_) => return Ok(()),
            Err(e)
                if cfg!(windows)
                    && matches!(e.error.raw_os_error(), Some(5 | 32 | 33))
                    && Instant::now() < end =>
            {
                tmp = e.file;
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.error.into()),
        }
    }
}

// Invitation import never authorizes a key by itself. This operation is only
// called after the local panel explicitly confirms the peer's public key.
pub(super) fn invitation_key(text:&str) -> Result<String> {
    use base64::Engine;
    ensure!(text.len()<=1024 && !text.contains(['\r','\n','\0']),"邀请公钥无效。");
    let mut fields=text.split_ascii_whitespace();
    ensure!(fields.next()==Some("ssh-ed25519"),"邀请必须使用 Ed25519 公钥。");
    let data=fields.next().context("邀请缺少公钥。")?;
    let raw=base64::engine::general_purpose::STANDARD.decode(data)?;
    ensure!(raw.len()==51 && raw.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20"),"邀请公钥格式无效。");
    Ok(format!("ssh-ed25519 {}",base64::engine::general_purpose::STANDARD.encode(raw)))
}

fn key_field(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start_matches(char::is_whitespace);
    if input.is_empty() { return None; }
    let mut quoted = false;
    let mut escape = false;
    for (i,c) in input.char_indices() {
        if escape { escape = false; continue; }
        match c {
            '\\' if quoted => escape = true,
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => return Some((&input[..i],&input[i..])),
            _ => {}
        }
    }
    (!quoted && !escape).then_some((input,""))
}

pub(super) fn authorized_key_blob(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if line.starts_with('#') { return None; }
    let (first, rest) = key_field(line)?;
    let data = if first == "ssh-ed25519" {
        rest
    } else {
        let (kind, rest) = key_field(rest)?;
        if kind != "ssh-ed25519" { return None; }
        rest
    };
    key_field(data).map(|(key, _)| key)
}

pub(super) fn contains_authorized_key(line: &str, expected: &str) -> bool {
    authorized_key_blob(line) == Some(expected)
}

fn append_key(path:&Path, key:&str, endpoint:&str, allow_create:bool) -> Result<bool> {
    // Preserve existing restrictions and comments; do not add an unrestricted
    // duplicate when the key is already present with authorized_keys options.
    static LOCK:Mutex<()>=Mutex::new(());
    let _guard=LOCK.lock().unwrap_or_else(|e|e.into_inner());
    let mut options=fs::OpenOptions::new();
    options.read(true).append(true).create(allow_create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file=options.open(path)?;
    ensure!(file.metadata()?.is_file(), "authorized_keys 不是普通文件。");
    file.try_lock().map_err(|e| anyhow::anyhow!("授权文件正在使用，请重试：{e}"))?;
    ensure!(same_file::Handle::from_file(file.try_clone()?)? == same_file::Handle::from_path(path)?, "授权文件已被替换，请重试。");
    let mut data=Vec::new();
    (&mut file).take(4*1024*1024+1).read_to_end(&mut data)?;
    ensure!(data.len()<=4*1024*1024,"authorized_keys 文件过大，请手动授权。");
    ensure!(!data.contains(&0) && !data.starts_with(&[0xef,0xbb,0xbf]),
        "授权文件编码不兼容，请手动处理后重试。");
    let expected=key.split_ascii_whitespace().nth(1).unwrap();
    if String::from_utf8_lossy(&data).lines().any(|line|contains_authorized_key(line,expected)) {
        return Ok(false);
    }
    let prefix=if !data.is_empty() && !data.ends_with(b"\n") {"\n"} else {""};
    file.write_all(format!("{prefix}{key} wevia-{endpoint}\n").as_bytes())?;
    file.flush()?;
    Ok(true)
}

pub fn authorize_invitation(state:&Path, endpoint:&str, text:&str, shared_admin:bool) -> Result<serde_json::Value> {
    ensure!(endpoint.len()==64 && endpoint.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "邀请设备 ID 无效。");
    let key=invitation_key(text)?;
    ensure!(!fs::read_to_string(state.join("ssh_ed25519.pub")).ok().and_then(|s|invitation_key(s.trim()).ok()).is_some_and(|own|own==key),
        "不能授权本机自己的登录公钥。");
    let home=std::env::home_dir().context("无法确定本机 SSH 账户目录。")?;
    let default_path=home.join(".ssh/authorized_keys");
    #[cfg(windows)]
    let (path,allow_create)= {
        // Windows OpenSSH's default administrator Match rule uses a shared
        // file. Never silently widen a per-account request to that file.
        let groups=super::update::output(Command::new("whoami.exe").args(["/groups","/fo","csv","/nh"]),5,1<<20)?;
        if String::from_utf8_lossy(&groups).contains("S-1-5-32-544") {
            let path=PathBuf::from(std::env::var_os("ProgramData").context("找不到 ProgramData。")?)
                .join("ssh/administrators_authorized_keys");
            if !shared_admin {
                return Ok(json!({"accepted":false,"requires_shared_admin":true,"path":path}));
            }
            // Do not create a shared administrator file with inherited ACLs.
            // Existing custom ACLs are left untouched.
            ensure!(path.is_file(),"管理员公钥文件尚不存在；请按 OpenSSH 要求创建并设置 ACL 后重试，或手动授权。");
            (path,false)
        } else {
            (default_path,true)
        }
    };
    #[cfg(not(windows))]
    let (path,allow_create)={let _=shared_admin;(default_path,true)};
    if allow_create { private_directory(path.parent().unwrap())?; }
    let added=append_key(&path,&key,endpoint,allow_create).context("无法写入当前 SSH 账户的授权文件，请检查权限或手动授权。")?;
    Ok(json!({"accepted":true,"added":added,"path":path}))
}

#[cfg(test)]
mod invitation_tests {
    use super::*;
    #[test]
    fn keys_are_validated_and_added_idempotently_without_overwriting() {
        use base64::Engine;
        let mut raw=b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        raw.extend([42u8;32]);
        let text=format!("ssh-ed25519 {} fixture",base64::engine::general_purpose::STANDARD.encode(raw));
        let key=invitation_key(&text).unwrap();
        assert!(invitation_key(&format!("{text}\n{key}")).is_err());
        assert!(invitation_key("ssh-ed25519 AAAA").is_err());
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("authorized_keys");
        assert!(append_key(&path,&key,&"a".repeat(64),false).is_err());
        assert!(!path.exists());
        fs::write(&path,format!("# existing\nrestrict {key} restricted")).unwrap();
        assert!(!append_key(&path,&key,&"a".repeat(64),true).unwrap());
        assert!(fs::read_to_string(&path).unwrap().ends_with("restricted"));
        fs::write(&path,"# existing").unwrap();
        assert!(append_key(&path,&key,&"a".repeat(64),true).unwrap());
        assert!(!append_key(&path,&key,&"a".repeat(64),true).unwrap());
        assert!(fs::read_to_string(&path).unwrap().starts_with("# existing\nssh-ed25519 "));
        let expected=key.split_ascii_whitespace().nth(1).unwrap();
        assert!(!contains_authorized_key(&format!("ssh-rsa AAAA comment {key}"),expected));
        assert!(!contains_authorized_key(&format!("command=\"echo {key}\" ssh-ed25519 AAAA"),expected));
        assert!(contains_authorized_key(&format!("command=\"echo hi\",restrict {key} comment"),expected));
        fs::write(&path,[0xff,0xfe,0x41,0]).unwrap();
        assert!(append_key(&path,&key,&"a".repeat(64),true).is_err());
        assert_eq!(fs::read(&path).unwrap(),[0xff,0xfe,0x41,0]);
    }
}

pub(crate) fn ssh_binding(local:&super::mesh::Profile,target:&super::mesh::Profile)->String {
    // All six components are validated fixed-width hex strings.
    let mut digest=Sha256::new();
    for profile in [local,target] {
        digest.update(&profile.endpoint);
        digest.update(&profile.member);
        digest.update(&profile.incarnation);
    }
    format!("{:x}",digest.finalize())
}

pub(crate) fn member_known_hosts(state: &Path, endpoint: &str, incarnation: &str) -> PathBuf {
    state.join("mesh").join(format!("hosts-{endpoint}-{incarnation}"))
}

// Keep the verified version across short-lived ProxyCommand processes, not
// just across calls on one Transport. The marker is scoped to this installed
// version and to the actual file identity/change stamp.
#[derive(serde::Serialize, serde::Deserialize)]
struct VerifiedPigeons {
    name: String,
    stamp: super::FileStamp,
}

fn pigeons_stamp(path: &Path) -> Option<super::FileStamp> {
    super::snapshot_stamp(&File::open(path).ok()?)
}

fn pigeons_marker(state: &Path) -> PathBuf {
    state.join(format!("pigeons-verified-{VERSION}.json"))
}

// Stable releases predating Alpha support recognize only numeric versions
// when reclaiming an inherited Windows receiver. Reuse the stable base name
// across Alpha iterations (the previous process is stopped before replacing it).
fn receiver_image_name(version: &str) -> Option<String> {
    super::update::version_key(version).ok()?;
    let stable = version.split_once("-alpha.").map_or(version, |(base, _)| base);
    if format!("v{stable}") == VERSION { return None; }
    Some(format!("pigeons-v{stable}.exe"))
}

fn cached_pigeons(state: &Path, binary: &Path, stamp: super::FileStamp) -> bool {
    let Some(name) = binary.file_name().and_then(|name| name.to_str()) else { return false; };
    let Ok(file) = File::open(pigeons_marker(state)) else { return false; };
    let mut bytes = Vec::new();
    if file.take(4097).read_to_end(&mut bytes).is_err() || bytes.len() > 4096 { return false; }
    serde_json::from_slice::<VerifiedPigeons>(&bytes).is_ok_and(|v| v.name == name && v.stamp == stamp)
}

fn remember_pigeons(state: &Path, binary: &Path, stamp: super::FileStamp) {
    if let Some(name) = binary.file_name().and_then(|name| name.to_str()) {
        if let Ok(bytes) = serde_json::to_vec(&VerifiedPigeons { name: name.into(), stamp }) {
            // This is only an optimization; inability to persist the marker
            // must not prevent a valid connection.
            let _ = atomic(&pigeons_marker(state), &bytes, false);
        }
    }
}

#[cfg(test)]
mod pigeons_cache_tests {
    use super::*;

    #[test]
    fn alpha_receiver_image_is_recognizable_by_stable_rollback() {
        for version in ["0.9.7-alpha.1", "0.9.7-alpha.12", "0.9.7"] {
            assert_eq!(receiver_image_name(version).as_deref(), Some("pigeons-v0.9.7.exe"));
        }
        for version in ["0.2.4", "0.2.4-alpha.1", "bad", "../0.9.7"] {
            assert!(receiver_image_name(version).is_none());
        }
    }

    #[test]
    fn marker_is_bound_to_file_identity_and_name() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let binary = temp.path().join("pigeons-test");
        fs::write(&binary, b"original")?;
        let stamp = pigeons_stamp(&binary).context("file stamp unavailable")?;
        remember_pigeons(temp.path(), &binary, stamp);
        assert!(cached_pigeons(temp.path(), &binary, stamp));
        assert!(!cached_pigeons(temp.path(), &temp.path().join("other"), stamp));
        atomic(&binary, b"replaced", true)?;
        let replaced = pigeons_stamp(&binary).context("file stamp unavailable")?;
        assert!(!cached_pigeons(temp.path(), &binary, replaced));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn separate_transport_instances_do_not_repeat_version_process() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let binary = temp.path().join("pigeons");
        let counter = temp.path().join("calls");
        let executable = format!("#!/bin/sh\necho check >> {}\necho 'pigeons {VERSION}'\n",
            shell_words::quote(&counter.to_string_lossy()));
        atomic(&binary, executable.as_bytes(), true)?;
        fs::write(temp.path().join("ssh_ed25519"), b"fixture")?;
        Transport::new(temp.path()).ensure()?;
        Transport::new(temp.path()).ensure()?;
        assert_eq!(fs::read_to_string(&counter)?, "check\n");
        atomic(&binary, executable.as_bytes(), true)?;
        Transport::new(temp.path()).ensure()?;
        assert_eq!(fs::read_to_string(&counter)?, "check\ncheck\n");
        Ok(())
    }
}

pub struct Transport {
    state: PathBuf,
    installed: Mutex<Option<(PathBuf, super::FileStamp)>>,
    native: Option<(PathBuf, String)>,
}

impl Transport {
    pub fn new(state: &Path) -> Self {
        Self {
            state: state.to_owned(),
            installed: Mutex::new(None),
            native: None,
        }
    }

    pub(super) fn for_app(state: &Path, app: &Path) -> Self {
        let mut transport = Self::new(state);
        let binary = app.join("tool-bin").join(super::arch())
            .join(format!("weviar-pigeons{}", std::env::consts::EXE_SUFFIX));
        if binary.is_file() {
            if let Ok(version) = super::version(app) {
                if receiver_image_name(&version).is_some() {
                    transport.native = Some((binary, version));
                }
            }
        }
        transport
    }

    fn native_receiver(&self) -> Result<Option<PathBuf>> {
        let Some((source, version)) = &self.native else { return Ok(None); };
        // Older Windows slots recognize a roost in the state directory
        // named pigeons-v<semver>.exe. Preserve their crash/rollback cleanup
        // without replacing the upstream Pigeons v0.2.4 binary.
        if cfg!(windows) {
            let target = self.state.join(receiver_image_name(version).context("接入组件版本无效。")?);
            let image = fs::read(source)?;
            if fs::read(&target).ok().as_deref() != Some(image.as_slice()) {
                atomic(&target, &image, true)?;
            }
            Ok(Some(target))
        } else {
            Ok(Some(source.clone()))
        }
    }

    pub fn ensure(&self) -> Result<PathBuf> {
        let mut guard = self.installed.lock().unwrap();
        let base = self
            .state
            .join(format!("pigeons{}", std::env::consts::EXE_SUFFIX));
        let win = self.state.join(format!("pigeons-{VERSION}.exe"));
        let bundled = self.state.join(bundled_filename());
        let use_bundled = bundled.is_file();
        ensure!(use_bundled || std::env::var_os("WEVIAR_RELAY_PROXY").is_none(),
            "WEVIAR_RELAY_PROXY 需要随包的 Pigeons 修订组件，请使用完整的新版安装包。");
        let expected = if use_bundled { BUNDLED_VERSION } else { VERSION };
        let mut binary = if use_bundled {
            bundled
        } else if cfg!(windows) && win.is_file() {
            win.clone()
        } else {
            base
        };
        let before = pigeons_stamp(&binary);
        let cached = before.is_some_and(|stamp| {
            guard.as_ref().is_some_and(|(path, old)| path == &binary && *old == stamp)
                || cached_pigeons(&self.state, &binary, stamp)
        });
        if !cached {
            let existing = binary.is_file()
                && super::update::output(quiet(Command::new(&binary).arg("version")), 5, 65536)
                    .ok()
                    .is_some_and(|v| {
                        String::from_utf8_lossy(&v).trim() == format!("pigeons {expected}")
                    });
            ensure!(!use_bundled || existing, "随包的 Pigeons 修订组件无效，请重新安装完整节点包。");
            if !existing {
                let (target, checksum) = match (std::env::consts::OS, std::env::consts::ARCH) {
                    ("windows", _) => (
                        "windows-x86_64",
                        "7ded7b7362e74d3c327596e9f8ad145d94bebfa9592fd0ce4de15014852e6b8b",
                    ),
                    ("linux", "x86_64") => (
                        "linux-x86_64",
                        "15c2fce476e5ecb79c8f2034033eac5cb136fee0ab5ca5a51881cf55658514be",
                    ),
                    ("linux", "aarch64") => (
                        "linux-aarch64",
                        "001ca075c06b94c80a358f942467438edbbb478ad708bb9506bff3e3d2f81d2a",
                    ),
                    ("macos", "x86_64") => (
                        "darwin-x86_64",
                        "82bffa68083e244890956f5270bb7c0c699190f0628159bc53e39249cbb9d8e4",
                    ),
                    ("macos", "aarch64") => (
                        "darwin-aarch64",
                        "c5a30c55a177e09ba563a615dee8aa8690852cc1cb968bc6ff6971fed99dec38",
                    ),
                    _ => bail!("此平台缺少 Pigeons 安装包。"),
                };
                let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
                let url = format!("https://github.com/n0-computer/pigeons/releases/download/{VERSION}/pigeons-{VERSION}-{target}.{ext}");
                let mut data = Vec::new();
                ureq::get(&url)
                    .timeout(Duration::from_secs(25))
                    .call()?
                    .into_reader()
                    .take((32 << 20) + 1)
                    .read_to_end(&mut data)?;
                ensure!(
                    format!("{:x}", Sha256::digest(&data)) == checksum,
                    "官方 Pigeons 安装包的 SHA-256 不一致。"
                );
                let mut image = Vec::new();
                if cfg!(windows) {
                    let mut zip = zip::ZipArchive::new(Cursor::new(data))?;
                    let names: Vec<_> = zip
                        .file_names()
                        .filter(|n| n.rsplit('/').next() == Some("pigeons.exe"))
                        .map(str::to_owned)
                        .collect();
                    ensure!(names.len() == 1, "找不到唯一的 Pigeons 程序。");
                    zip.by_name(&names[0])?.read_to_end(&mut image)?;
                    if binary.exists() {
                        binary = win;
                    }
                } else {
                    let mut tar =
                        tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(data)));
                    let mut n = 0;
                    for entry in tar.entries()? {
                        let mut entry = entry?;
                        if entry.header().entry_type().is_file()
                            && entry.path()?.file_name() == Some("pigeons".as_ref())
                        {
                            n += 1;
                            entry.read_to_end(&mut image)?;
                        }
                    }
                    ensure!(n == 1, "找不到唯一的 Pigeons 程序。");
                }
                atomic(&binary, &image, true)?;
            }
            let stamp = pigeons_stamp(&binary);
            // Existing binaries must still be the file we version-checked.
            // A freshly installed binary came from the checksum-verified archive.
            if existing && before.is_some() {
                ensure!(before == stamp, "Pigeons 在版本检查期间发生变化，请重试。");
            }
            if let Some(stamp) = stamp.filter(|_| !existing || before.is_some()) {
                remember_pigeons(&self.state, &binary, stamp);
                *guard = Some((binary.clone(), stamp));
            } else {
                *guard = None;
            }
        } else if let Some(stamp) = before {
            *guard = Some((binary.clone(), stamp));
        }
        Ok(binary)
    }

    // Account invitations and migration still use this key even when the
    // packaged receiver supplies the whole network transport.
    fn ensure_legacy_identity(&self) -> Result<()> {
        let _guard = self.installed.lock().unwrap();
        let identity = self.state.join("ssh_ed25519");
        if !identity.is_file() {
            super::update::output(
                Command::new(ssh_program("ssh-keygen"))
                    .args([
                        "-q",
                        "-t",
                        "ed25519",
                        "-N",
                        "",
                        "-C",
                        "Claude-Workbench",
                        "-f",
                    ])
                    .arg(identity),
                10,
                65536,
            )?;
        }
        Ok(())
    }

    pub fn ssh(&self, endpoint: &str, user: &str) -> Result<Vec<String>> {
        ensure!(
            endpoint.len() == 64
                && endpoint
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "请输入完整的 Pigeons 设备 ID。"
        );
        ensure!(
            !user.is_empty()
                && user.len() <= 64
                && user
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| b.is_ascii_alphanumeric()
                        || b == b'_'
                        || (i > 0 && (b == b'.' || b == b'-'))),
            "请输入有效的 SSH 用户名。"
        );
        let profiles = super::mesh::active(&self.state)?;
        let target = profiles.iter().find(|p| p.endpoint == endpoint);
        if super::mesh::domain(&self.state)?.is_some() {
            let local = super::mesh::current_profile(&self.state)?.context("本机缺少成员身份。")?;
            ensure!(profiles.contains(&local), "本机已退出织域。");
            if target.is_none() {
                // The standalone terminal launcher also calls this factory.
                // A raw SSH command is valid only for a still-pending legacy
                // account, never for a removed or arbitrary destination.
                ensure!(!super::mesh::known(&self.state, endpoint)?, "目标已退出织域。");
                let frozen = json_file(&self.state.join("mesh-legacy-candidates.json"))?;
                let pairs = json_file(&self.state.join("nodes.json"))?;
                ensure!(frozen.as_array().is_some_and(|rows| rows.iter().any(|id| id == endpoint))
                    && pairs.as_array().is_some_and(|rows| rows.iter().any(|p|
                        p["endpoint"] == endpoint && p["ssh_user"] == user)),
                    "目标不属于织域或原有待迁入连接。");
            }
        }
        let native = |p: &Path| {
            if cfg!(windows) {
                p.to_string_lossy().replace('\\', "/")
            } else {
                p.to_string_lossy().into_owned()
            }
        };
        let quote_arg = |path:&str| -> Result<String> {
            ensure!(!path.contains(['\r','\n','"','\0']), "状态目录无法表示为 SSH 配置。");
            let path = path.replace('%',"%%");
            Ok(if cfg!(windows) { format!("\"{path}\"") } else { shell_words::quote(&path).into_owned() })
        };
        let (config,command,identity,known,alias,policy) = if let Some(target) = target {
            let ssh = target.ssh()?;
            ensure!(ssh.user == user, "目标成员的 SSH 账户已变化。");
            let local = super::mesh::current_profile(&self.state)?.context("本机缺少成员身份。")?;
            let helper = native(&std::env::current_exe()?);
            let state = native(&self.state);
            local.ssh()?;
            let binding = ssh_binding(&local,target);
            let command = format!("{} __mesh-proxy {} {} {} {}",quote_arg(&helper)?,quote_arg(&state)?,
                endpoint,target.incarnation,binding);
            let config = self.state.join("mesh").join(format!("peer-{endpoint}-{}-{binding}.conf",target.incarnation));
            let alias = format!("weviar-{endpoint}-{}",target.incarnation);
            let known = member_known_hosts(&self.state, endpoint, &target.incarnation);
            let mut hosts = String::new();
            for key in &ssh.host_keys { hosts.push_str(&format!("{alias} {key}\n")); }
            if fs::read(&known).ok().as_deref() != Some(hosts.as_bytes()) { atomic(&known,hosts.as_bytes(),false)?; }
            (config,command, native(&super::mesh::identity_path(&self.state,&local.incarnation)?), native(&known),alias,
                "StrictHostKeyChecking yes\n    GlobalKnownHostsFile none\n    UpdateHostKeys no")
        } else {
            self.ensure_legacy_identity()?;
            let route = self.state.join("mesh").join(format!("legacy-route-{endpoint}"));
            let command = if route.try_exists()? {
                let from = json_file(&route)?;
                let from = from.as_str().filter(|id|id.len()==64 && id.bytes().all(|b|
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).context("原连接来源无效。")?;
                format!("{} __legacy-proxy {} {from} {endpoint}", quote_arg(&native(&std::env::current_exe()?))?,
                    quote_arg(&native(&self.state))?)
            } else {
                let proxy = quote_arg(&native(&self.ensure()?))?;
                format!("{proxy} fly --stdio {endpoint}")
            };
            (self.state.join(format!("peer-{endpoint}-{user}.conf")),
                command,native(&self.state.join("ssh_ed25519")),
                native(&self.state.join("known_hosts")),format!("pigeons-{endpoint}"),"StrictHostKeyChecking accept-new")
        };
        ensure!(![&identity,&known].iter().any(|s|s.contains(['\r','\n','"'])),
            "状态目录无法表示为 SSH 配置。");
        let identity=identity.replace('%',"%%");
        let known=known.replace('%',"%%");
        let connect_timeout = if target.is_some() { super::mesh_gateway::SSH_CONNECT_TIMEOUT_SECS } else { 22 };
        let body=format!("Host peer\n    HostName {endpoint}\n    HostKeyAlias {alias}\n    User {user}\n    ProxyCommand {command}\n    IdentityFile \"{identity}\"\n    UserKnownHostsFile \"{known}\"\n    IdentitiesOnly yes\n    BatchMode yes\n    {policy}\n    ConnectTimeout {connect_timeout}\n    ServerAliveInterval 15\n    ServerAliveCountMax 2\n");
        if fs::read(&config).ok().as_deref() != Some(body.as_bytes()) {
            atomic(&config, body.as_bytes(), false)?;
        }
        Ok(vec![
            ssh_program("ssh"),
            "-F".into(),
            config.to_string_lossy().into_owned(),
            "-tt".into(),
            "peer".into(),
        ])
    }
}

enum Process {
    Child(Child),
    #[cfg(windows)]
    Existing(windows_receiver::Existing),
}
impl Process {
    fn live(&mut self) -> bool {
        match self {
            Self::Child(child) => matches!(child.try_wait(), Ok(None)),
            #[cfg(windows)]
            Self::Existing(child) => child.live(),
        }
    }
    fn stop(&mut self) -> Result<()> {
        match self {
            Self::Child(child) => {
                if child.try_wait()?.is_none() {
                    child.kill()?;
                }
                child.wait()?;
                Ok(())
            }
            #[cfg(windows)]
            Self::Existing(child) => child.stop(),
        }
    }
}

pub struct Receiver {
    pub enabled: bool,
    pub port: u16,
    process: Option<Process>,
    endpoint: String,
    gateway_port: Option<u16>,
    broker: Option<PathBuf>,
}
impl Receiver {
    pub fn load(state: &Path) -> Self {
        let settings = json_file(&state.join("receiver.json")).unwrap_or_default();
        let port = receiver_port(&settings);
        #[cfg(windows)]
        let process = windows_receiver::Existing::open(state).map(Process::Existing);
        #[cfg(not(windows))]
        let process = None;
        Self {
            enabled: settings["enabled"] == true,
            port,
            process,
            endpoint: String::new(),
            // An inherited Windows roost has not been bound by this instance.
            gateway_port: None,
            broker: None,
        }
    }
    pub fn status(&mut self, state: &Path) -> (bool, String) {
        if !self.process.as_mut().is_some_and(Process::live) {
            self.endpoint.clear();
            return (false, String::new());
        }
        if self.endpoint.is_empty() {
            self.endpoint = logged_endpoint(state).unwrap_or_default();
        }
        (true, self.endpoint.clone())
    }
    pub fn start(&mut self, t: &Transport, port: u16) -> Result<()> {
        self.start_forward(t,port,None,true)
    }

    pub fn routes_gateway(&self, gateway_port:u16) -> bool {
        self.gateway_port == Some(gateway_port) && self.process.is_some() && !self.endpoint.is_empty()
    }

    pub fn set_ssh_enabled(&mut self,state:&Path,enabled:bool)->Result<()> {
        write_json(&state.join("receiver.json"),&json!({"enabled":enabled,"port":self.port,
            "member_gateway":self.gateway_port.is_some()}))?;
        self.enabled = enabled;
        Ok(())
    }

    pub fn pause_ssh(&mut self,state:&Path)->Result<()> {
        self.set_ssh_enabled(state,false)
    }

    pub fn start_gateway(&mut self,t:&Transport,ssh_port:u16,gateway_port:u16)->Result<()> {
        self.start_forward(t,ssh_port,Some(gateway_port),self.enabled)
    }

    fn start_forward(&mut self,t:&Transport,port:u16,gateway:Option<u16>,enabled:bool)->Result<()> {
        ensure!(port > 0, "SSH 端口无效。");
        let target = gateway.unwrap_or(port);
        if self.status(&t.state).0 {
            if self.gateway_port == gateway && self.port == port { return Ok(()); }
            if gateway.is_none() && self.gateway_port.is_none() {
                bail!("请先停止接入再更改 SSH 端口。");
            }
            // Windows may keep a roost from the previous slot with the same
            // endpoint but an obsolete forwarding port. Always rebind it.
            self.close()?;
        }
        TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, target)),
            Duration::from_secs(3),
        ).context("无法连接本机接入端口。")?;
        private_directory(&t.state)?;
        t.ensure_legacy_identity()?;
        let marker = broker::descriptor_path(&t.state);
        match fs::remove_file(&marker) {
            Ok(()) => {},
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(e.into()),
        }
        // The packaged gateway can start offline. Only raw SSH and old
        // packages require the upstream roost; fly is resolved on fallback.
        let native = if gateway.is_some() { t.native_receiver()? } else { None };
        let mut command = match &native {
            Some(binary) => Command::new(binary),
            None => Command::new(t.ensure()?),
        };
        command.arg("roost").arg("--ssh-port").arg(target.to_string());
        if native.is_some() { command.arg("--broker").arg(&marker); }
        let log = File::create(t.state.join("roost.out"))?;
        let child = quiet(&mut command)
            .stdin(Stdio::null()).stderr(log.try_clone()?).stdout(log).spawn()?;
        self.broker = native.is_some().then_some(marker);
        #[cfg(windows)]
        let pid = child.id();
        self.process = Some(Process::Child(child));
        #[cfg(windows)]
        if let Err(error) = atomic(&t.state.join("roost.pid"), pid.to_string().as_bytes(), false) {
            self.close()?;
            return Err(error);
        }
        let previous = self.port;
        self.gateway_port = gateway;
        self.port = port;
        self.endpoint.clear();
        for _ in 0..60 {
            let (live, id) = self.status(&t.state);
            if !id.is_empty() {
                if let Err(error) = self.set_ssh_enabled(&t.state,enabled) {
                    self.close()?;
                    self.port = previous;
                    return Err(error);
                }
                return Ok(());
            }
            if !live {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.close()?;
        self.port = previous;
        bail!("Pigeons 尚未报告节点 ID，请查看 roost.out。")
    }
    pub fn close(&mut self) -> Result<()> {
        if let Some(p) = self.process.as_mut() {
            p.stop()?;
        }
        self.process = None;
        if let Some(path) = self.broker.take() { let _ = fs::remove_file(path); }
        self.gateway_port = None;
        self.endpoint.clear();
        Ok(())
    }
    pub fn disable(&mut self, state: &Path) -> Result<()> {
        self.close()?;
        #[cfg(windows)]
        let _ = fs::remove_file(state.join("roost.pid"));
        write_json(
            &state.join("receiver.json"),
            &json!({"enabled":false,"port":self.port}),
        )?;
        self.enabled = false;
        Ok(())
    }
}

pub(super) fn receiver_port(settings: &serde_json::Value) -> u16 {
    settings["port"]
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|p| *p != 0)
        .unwrap_or(22)
}

pub(super) fn logged_endpoint(state: &Path) -> Option<String> {
    let bytes = fs::read(state.join("roost.out")).ok()?;
    roost_endpoint(&String::from_utf8_lossy(&bytes))
}

pub fn roost_endpoint(text: &str) -> Option<String> {
    let stripped = strip_ansi_escapes::strip_str(text);
    stripped
        .split("roost is running! id:")
        .skip(1)
        .filter_map(|tail| {
            let tail = tail.trim_start();
            let id = tail.get(..64)?;
            (id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && !tail[64..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
            .then(|| id.to_owned())
        })
        .last()
}

#[cfg(windows)]
mod windows_receiver {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::*;
    pub(super) struct Existing(OwnedHandle);
    impl Existing {
        pub fn open(state: &Path) -> Option<Self> {
            use std::os::windows::fs::MetadataExt;
            let path = state.join("roost.pid");
            let written = fs::metadata(&path).ok()?.last_write_time();
            let pid = fs::read_to_string(path)
                .ok()?
                .trim()
                .parse()
                .ok()?;
            unsafe {
                let h = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                    0,
                    pid,
                );
                if h.is_null() {
                    return None;
                }
                let handle = OwnedHandle::from_raw_handle(h.cast());
                // Stale PID files from earlier versions only contain a PID.
                // A different fly/roost instance of the same executable may
                // have reused it after the file was written.
                let (mut created, mut exited, mut kernel, mut user) = std::mem::zeroed();
                if GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) == 0 ||
                    ((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)) > written {
                    return None;
                }
                let mut buf = vec![0u16; 32768];
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) == 0 {
                    return None;
                }
                let image =
                    dunce::canonicalize(String::from_utf16_lossy(&buf[..len as usize])).ok()?;
                if !image
                    .parent()?
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&dunce::canonicalize(state).ok()?.to_string_lossy())
                {
                    return None;
                }
                let name = image.file_name()?.to_str()?.to_ascii_lowercase();
                if name != "pigeons.exe"
                    && name != super::bundled_filename()
                    && !name
                        .strip_prefix("pigeons-v")
                        .and_then(|s| s.strip_suffix(".exe"))
                        .is_some_and(|s| super::super::update::version_key(s).is_ok())
                {
                    return None;
                }
                let this = Self(handle);
                this.live().then_some(this)
            }
        }
        pub fn live(&self) -> bool {
            unsafe { WaitForSingleObject(self.0.as_raw_handle().cast(), 0) == 258 }
        }
        pub fn stop(&self) -> Result<()> {
            unsafe {
                let h = self.0.as_raw_handle().cast();
                if self.live() && TerminateProcess(h, 0) == 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                ensure!(WaitForSingleObject(h, 3000) == 0, "接入进程仍在退出。");
            }
            Ok(())
        }
    }
}
