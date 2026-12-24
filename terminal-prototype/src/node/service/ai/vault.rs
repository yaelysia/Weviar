//! The serialized profile contains a sealed credential, never its plaintext.
//! Bind the ciphertext to the profile and canonical URL, including on migration.
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow!("无法生成随机数"))?;
    Ok(bytes)
}

// The first 12 bytes are the fresh nonce. Both storage and transport use
// authenticated encryption with independent keys and different AAD.
pub(super) fn crypt(key: &[u8], aad: &[u8], data: &[u8], seal: bool) -> Result<Vec<u8>> {
    let cipher = LessSafeKey::new(
        UnboundKey::new(&aead::AES_256_GCM, key).map_err(|_| anyhow!("密钥长度无效"))?,
    );
    let aad = Aad::from(aad);
    if seal {
        let nonce = random::<12>()?;
        let mut bytes = data.to_vec();
        cipher
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), aad, &mut bytes)
            .map_err(|_| anyhow!("凭据加密失败"))?;
        Ok([nonce.as_slice(), &bytes].concat())
    } else {
        ensure!(data.len() >= 28, "加密数据不完整");
        let mut bytes = data[12..].to_vec();
        let nonce =
            Nonce::try_assume_unique_for_key(&data[..12]).map_err(|_| anyhow!("凭据无效"))?;
        Ok(cipher
            .open_in_place(nonce, aad, &mut bytes)
            .map_err(|_| anyhow!("凭据验证失败，请重新填写密钥"))?
            .to_vec())
    }
}

#[cfg(windows)]
fn dpapi(aad: &[u8], data: &[u8], seal: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    let blob = |s: &[u8]| CRYPT_INTEGER_BLOB {
        cbData: s.len() as u32,
        pbData: s.as_ptr().cast_mut(),
    };
    let mut out = blob(&[]);
    // DPAPI allocates the output on success. Do not use machine scope.
    unsafe {
        let ok = if seal {
            CryptProtectData(
                &blob(data),
                null(),
                &blob(aad),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &blob(data),
                null_mut(),
                &blob(aad),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        ensure!(
            ok != 0 && !out.pbData.is_null(),
            "当前 Windows 账户无法访问中控凭据"
        );
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(bytes)
    }
}

#[cfg(unix)]
fn linux_key(kind: &str, create: bool) -> Result<Vec<u8>> {
    use crate::agent::transport::ChildGroup;
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
    };
    let path = crate::node::data_home()?.join("ai-credentials");
    crate::node::private_directory(&path)?;
    crate::terminal_client::check_directory(&path)?;
    // A random locator prevents collisions between accounts sharing a session bus.
    let locator = path.join(if kind == "service" {
        "service"
    } else {
        "wrapping-key"
    });
    let read = || -> Result<String> {
        let v = crate::console::read_private(&locator)?;
        Ok(v["value"].as_str().context("账户凭据无效")?.to_owned())
    };
    let tool = |op: &str, id: &str, body: Option<&str>| -> Result<String> {
        let mut cmd = Command::new("/usr/bin/secret-tool");
        cmd.arg(op);
        if body.is_some() {
            cmd.arg("--label=Weviar AI");
        }
        cmd.args(["application", "weviar-ai", "account", id]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = ChildGroup::spawn(&mut cmd)?;
        if let Some(value) = body {
            child
                .inner()
                .stdin
                .take()
                .context("无法写入密钥环")?
                .write_all(value.as_bytes())?;
        }
        drop(child.inner().stdin.take());
        ensure!(
            child
                .wait_for(std::time::Duration::from_secs(12))?
                .is_some_and(|s| s.success()),
            "系统密钥环不可用，请解锁后重试"
        );
        let mut text = String::new();
        child
            .inner()
            .stdout
            .take()
            .context("无法读取密钥环")?
            .take(128)
            .read_to_string(&mut text)?;
        Ok(text.trim().to_owned())
    };
    if create && !locator.try_exists()? {
        let key = STANDARD.encode(random::<32>()?);
        let value = if kind == "service" {
            let id = super::settings::nonce()?;
            tool("store", &id, Some(&key))?;
            ensure!(tool("lookup", &id, None)? == key, "系统密钥环未保存凭据");
            id
        } else {
            key
        };
        let mut temp = tempfile::NamedTempFile::new_in(&path)?;
        serde_json::to_writer(&mut temp, &serde_json::json!({"value":value}))?;
        temp.as_file().sync_all()?;
        if let Err(e) = temp.persist_noclobber(&locator) {
            if e.error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e.error.into());
            }
        }
    }
    let value = read().context("缺少本机账户凭据，请重新填写 API Key")?;
    let key = if kind == "service" {
        tool("lookup", &value, None)?
    } else {
        value
    };
    Ok(STANDARD.decode(key)?)
}

pub(super) fn seal(aad: &[u8], key: &str) -> Result<String> {
    #[cfg(windows)]
    let (kind, bytes) = ("dpapi", dpapi(aad, key.as_bytes(), true)?);
    #[cfg(unix)]
    let (kind, bytes) = {
        let kind = if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            && std::path::Path::new("/usr/bin/secret-tool").is_file()
        {
            "service"
        } else {
            "file"
        };
        (
            kind,
            crypt(&linux_key(kind, true)?, aad, key.as_bytes(), true)?,
        )
    };
    Ok(format!("{kind}:{}", STANDARD.encode(bytes)))
}
pub(super) fn open(aad: &[u8], data: &str) -> Result<String> {
    let (kind, b64) = data.split_once(':').context("密钥格式无效")?;
    let bytes = STANDARD.decode(b64)?;
    let plain = match kind {
        #[cfg(windows)]
        "dpapi" => dpapi(aad, &bytes, false)?,
        #[cfg(unix)]
        "service" | "file" => crypt(&linux_key(kind, false)?, aad, &bytes, false)?,
        _ => return Err(anyhow!("此密钥不属于当前平台")),
    };
    String::from_utf8(plain).context("密钥数据无效")
}
