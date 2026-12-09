//! Translate between the OS paths used by native sessions and Rclone Standard
//! paths used by the explorer. Use the installed backend for ambiguous names.
use super::{locations::Location, native, path_names, rclone, runtime::Runtime};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

fn peer_encoding(loc: &Location) -> String {
    let alias = loc
        .argument
        .split(':')
        .next()
        .unwrap_or_default()
        .to_uppercase();
    [
        format!("RCLONE_CONFIG_{alias}_ENCODING"),
        "RCLONE_SFTP_ENCODING".into(),
    ]
    .iter()
    .find_map(|k| std::env::var(k).ok().filter(|s| !s.is_empty()))
    .unwrap_or_else(|| "Slash,Dot".into())
}

fn translate_name(exe: &Path, loc: &Location, name: &str, to_display: bool) -> Result<String> {
    let path = Path::new(name);
    if path_names::stable_name(name.as_ref()) {
        return Ok(name.into());
    }
    let encoding = if loc.peer.is_some() {
        let encoding = peer_encoding(loc);
        if encoding == "Slash,Dot" && native::plain_local_path(path) {
            return Ok(name.into());
        }
        Some(encoding)
    } else {
        path_names::encoding(exe, "local").context("无法读取本机存储名称编码。")?
    };
    if encoding.is_none() && native::plain_local_path(path) {
        return Ok(name.into());
    }
    ensure!(
        matches!(path.components().collect::<Vec<_>>().as_slice(), [Component::Normal(n)] if *n == path.as_os_str()),
        "此名称不能映射为单个系统路径分量。"
    );
    if !to_display {
        let physical = path_names::local_with_encoding(exe, path, encoding)
            .context("无法解析存储显示名称。")?;
        let text = physical
            .to_str()
            .context("此目录的系统名称无法用文本表示。")?;
        return Ok(text.into());
    }
    let mapped = path_names::cached_mapping(exe, path, &encoding, true, || {
        encode_name(exe, name, encoding.as_deref())
    })?;
    mapped.into_os_string().into_string()
        .map_err(|_| anyhow::anyhow!("此目录的系统名称无法用文本表示。"))
}

fn encode_name(exe: &Path, name: &str, encoding: Option<&str>) -> Result<PathBuf> {
    // A private empty directory lets the same Rclone encoder list an actual
    // OS name without scanning or writing to any part of the user's project.
    let temp = tempfile::tempdir()?;
    let probe = temp.path().join("probe");
    std::fs::create_dir(&probe)?;
    std::fs::create_dir(probe.join(name))?;
    ensure!(
        std::fs::read_dir(&probe)?
            .next()
            .transpose()?
            .is_some_and(|e| e.file_name() == name),
        "系统改变了文件夹名称。"
    );
    let mut cmd = Command::new(exe);
    cmd.current_dir(temp.path())
        .env_remove("RCLONE_LOCAL_ENCODING")
        .env_remove("RCLONE_CONFIG_LOCAL_ENCODING")
        .args([
            "lsjson",
            "--dirs-only",
            "--config",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        ]);
    if let Some(enc) = encoding {
        cmd.args(["--local-encoding", enc]);
    }
    let output = crate::node::update::output(cmd.args(["--", "probe"]), 5, 65536)?;
    let rows: Vec<Value> = serde_json::from_slice(&output)?;
    let mapped = rows
        .first()
        .and_then(|r| r["Name"].as_str())
        .context("无法读取存储显示名称。")?;
    ensure!(
        rows.len() == 1
            && !mapped.is_empty()
            && !mapped.contains('/')
            && !matches!(mapped, "." | ".."),
        "无法唯一确定存储显示名称。"
    );
    Ok(PathBuf::from(mapped))
}

pub(super) fn translate(exe: &Path, loc: &Location, to_display: bool) -> Result<String> {
    if loc.peer.is_some() {
        let path = &loc.path;
        ensure!(path.starts_with('/'), "请选择设备上的绝对路径。");
        let mut parts = Vec::new();
        for (i, part) in path.split('/').enumerate() {
            let drive = loc.windows_peer()
                && i == 1
                && part.len() == 2
                && part.as_bytes()[0].is_ascii_alphabetic()
                && part.ends_with(':');
            parts.push(if part.is_empty() || drive {
                part.to_string()
            } else {
                translate_name(exe, loc, part, to_display)?
            });
        }
        let converted = parts.join("/");
        if loc.windows_peer() && !to_display {
            let bytes = converted.as_bytes();
            if bytes.get(1).is_some_and(u8::is_ascii_alphabetic) && bytes.get(2..4) == Some(b":/") {
                return Ok(converted[1..].replace('/', "\\"));
            }
            ensure!(
                converted.starts_with("//")
                    && converted[2..].split('/').filter(|s| !s.is_empty()).count() >= 2,
                "请选择 Windows 驱动器或共享中的目录。"
            );
            return Ok(converted.replace('/', "\\"));
        }
        return Ok(converted);
    }
    ensure!(loc.source == "local", "请选择设备上的目录。");
    let mut result = PathBuf::new();
    for part in Path::new(&loc.path).components() {
        if let Component::Normal(name) = part {
            result.push(translate_name(
                exe,
                loc,
                name.to_str().context("目录名称无效。")?,
                to_display,
            )?);
        } else {
            result.push(part.as_os_str());
        }
    }
    result
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("目录名称无法用文本表示。"))
}

pub(super) fn child_display(exe: &Path, loc: &Location, name: &str) -> Result<String> {
    translate_name(exe, loc, name, true)
}

pub(super) fn selected_directory(rt: &Runtime, exe: &Path, env: &rclone::Env, loc: &Location) -> Result<String> {
    let path = translate(exe, loc, false)?;
    if loc.peer.is_some() {
        let stat = rt.rclone_stat(exe, env, loc)?;
        ensure!(stat["IsDir"] == true, "请选择文件夹。");
    } else {
        ensure!(Path::new(&path).is_dir(), "请选择存在的文件夹。");
    }
    Ok(path)
}
