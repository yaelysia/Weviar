use super::{
    locations, native,
    rclone::{self, Env},
    runtime::{receipt, Host, Runtime},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path, thread, time::{Duration, Instant}};

const MAX_BYTES: u64 = 1024 * 1024;

fn require_peer_connection(location: &Value) -> Result<()> {
    if location["source"].as_str().is_some_and(|source| source.starts_with("peer/")) {
        ensure!(location["connection"].as_str().is_some_and(|value| !value.is_empty()),
            "请保留浏览结果中的设备连接代次。");
    }
    Ok(())
}

fn wait_for_copy(job: &Path, timeout: Duration) -> Result<Option<Value>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(row) = receipt(job)? {
            if row["phase"] != "running" {
                return Ok(Some(row));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(150));
    }
}

impl Runtime {
    pub(super) fn file_info(&self, host: &impl Host, location: &Value) -> Result<Value> {
        require_peer_connection(location)?;
        let exe = self.program()?;
        let mut env = Env::new();
        let configured = location["source"].as_str().is_some_and(|source| source.starts_with("remote/"));
        let remotes = if configured { self.remotes(&exe, false)? } else { Vec::new() };
        let config = configured.then(|| rclone::config_key(&exe, &env));
        let resolved = locations::resolve(self, host, location, &mut env, &remotes)?;
        let stat = match native::source_stat(&resolved, &env, &exe)? {
            Some(row) => row,
            None => self.rclone_stat(&exe, &env, &resolved)?,
        };
        ensure!(stat["IsDir"] == false, "请选择单个文件。");
        if let Some(id) = location.get("object_id") {
            ensure!(*id == stat["ID"], "来源项目已变化，请刷新后重新选择。");
        }
        if let Some(config) = config {
            ensure!(config == rclone::config_key(&exe, &Env::new()), "云盘配置已变化，请重新浏览。");
        }
        if let Some(peer) = &resolved.peer {
            host.ssh(&peer.endpoint, &peer.connection)?;
        }
        Ok(json!({ "location": location, "name": resolved.name, "size": stat["Size"], "modified": stat["ModTime"] }))
    }

    pub(super) fn read_text(&self, host: &impl Host, request: &Value) -> Result<Value> {
        let location = &request["location"];
        require_peer_connection(location)?;
        let stage = tempfile::Builder::new().prefix("storage-read-").tempdir_in(&self.state)?;
        let path = stage.path().to_str().context("本机读取暂存路径无效。")?;
        let copy = self.copy_with_limit(host, &json!({
            "source": location, "directory": false, "destination": { "source": "local", "path": path },
        }), Some(MAX_BYTES))?;
        let job = self.job(&copy["job"])?;
        let completed = match wait_for_copy(&job, Duration::from_secs(15)) {
            Ok(Some(row)) => row,
            result => {
                let _ = fs::OpenOptions::new().append(true).create(true).open(job.join("cancel"));
                thread::spawn(move || { let _stage = stage; let _ = wait_for_copy(&job, Duration::from_secs(60)); });
                result?;
                bail!("织域文件读取超时，已请求停止临时传输。");
            }
        };
        ensure!(completed["phase"] == "complete", "{}", completed["failure"]["message"].as_str().unwrap_or("织域未完成临时传输。"));
        let mut entries = fs::read_dir(stage.path())?;
        let entry = entries.next().transpose()?.context("源文件未传入暂存目录，可能已超过 1 MiB。")?;
        ensure!(entry.file_type()?.is_file() && entries.next().is_none(), "读取结果不是单个普通文件。");
        let mut bytes = Vec::new();
        fs::File::open(entry.path())?.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_BYTES, "文件超过 1 MiB，无法直接读取正文。");
        let mut result = text_page(&bytes, request)?;
        result["location"] = location.clone();
        Ok(result)
    }
}

fn text_page(bytes: &[u8], request: &Value) -> Result<Value> {
    let revision = format!("{:x}", Sha256::digest(bytes));
    if let Some(expected) = request["revision"].as_str() {
        ensure!(expected == revision, "文件内容已变化，请从头读取。");
    }
    let (text, encoding) = match bytes {
        [0xff, 0xfe, rest @ ..] | [0xfe, 0xff, rest @ ..] => {
            ensure!(rest.len() % 2 == 0, "UTF-16 文件在字符中途结束。");
            let little = bytes[0] == 0xff;
            let units = rest.chunks_exact(2).map(|pair| {
                if little { u16::from_le_bytes([pair[0], pair[1]]) } else { u16::from_be_bytes([pair[0], pair[1]]) }
            });
            let text = char::decode_utf16(units).collect::<Result<String, _>>().context("文件包含无效的 UTF-16 字符。")?;
            (text, if little { "utf-16le" } else { "utf-16be" })
        }
        _ => (std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))
            .context("此文件无法解码为 UTF-8 或带 BOM 的 UTF-16 文本。")?.to_owned(), "utf-8"),
    };
    ensure!(!text.chars().any(|c| c <= '\u{1f}' && !matches!(c, '\t' | '\n' | '\r' | '\u{c}')),
        "此文件含有二进制控制字符，无法作为正文读取。");
    let offset = request["offset"].as_u64().unwrap_or(0) as usize;
    let limit = request["limit"].as_u64().unwrap_or(8_000) as usize;
    let total = text.chars().count();
    ensure!(offset <= total, "读取位置超出文件末尾。");
    let end = offset.saturating_add(limit).min(total);
    Ok(json!({ "size": bytes.len(), "encoding": encoding, "revision": revision, "offset": offset,
        "next_offset": (end < total).then_some(end), "text": text.chars().skip(offset).take(end - offset).collect::<String>() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_pages_preserve_unicode_and_require_matching_revision() {
        let input = "织域🙂\n第二行".as_bytes();
        let first = text_page(input, &json!({"limit":3})).unwrap();
        assert_eq!(first["text"], "织域🙂");
        assert_eq!(first["next_offset"], 3);
        let request = json!({"offset":first["next_offset"], "revision":first["revision"]});
        assert_eq!(text_page(input, &request).unwrap()["text"], "\n第二行");
        assert!(text_page(b"changed", &request).is_err());
        assert!(text_page(b"abc\0", &json!({})).is_err());
        assert_eq!(text_page(&[0xff, 0xfe, 0x2d, 0x4e], &json!({})).unwrap()["text"], "中");
    }
}
