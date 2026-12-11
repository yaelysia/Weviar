//! Detached regular Rclone transfer worker sharing node receipts with older installations.
use crate::node;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::thread;
use std::time::Duration;

pub fn run(commands: &[Vec<String>], folder: &Path, log: &File) -> Result<&'static str> {
    let marker = folder.join("cancel");
    if marker.exists() {
        return Ok("cancelled");
    }
    for args in commands {
        let (program, args) = args.split_first().context("Rclone 命令为空。")?;
        if marker.exists() {
            return Ok("cancelled");
        }
        let mut launch = super::lifetime::Launch::new(folder, "copy", program, false)?;
        launch.command().args(args).stderr(log.try_clone()?);
        let mut child = launch.spawn(super::lifetime::Lease::Stdout)?;
        loop {
            if let Some(status) = child.poll()? {
                if !status.success() {
                    return Ok("error");
                }
                break;
            }
            if marker.exists() {
                child.cancel()?;
                return Ok("cancelled");
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    Ok("complete")
}

fn failure(log: &Path) -> Value {
    let mut bytes = Vec::new();
    if let Ok(mut file) = File::open(log) {
        if let Ok(len) = file.seek(SeekFrom::End(0)) {
            let _ = file.seek(SeekFrom::Start(len.saturating_sub(32768)));
            let _ = file.take(32768).read_to_end(&mut bytes);
        }
    }
    failure_bytes(&bytes)
}

pub(super) fn failure_bytes(bytes: &[u8]) -> Value {
    let mut messages = Vec::new();
    for line in String::from_utf8_lossy(bytes).lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            messages.push(line.to_owned());
            continue;
        };
        if let Some(err) = row["stats"]["lastError"].as_str().filter(|s| !s.is_empty()) {
            messages.push(err.to_owned());
        }
        let msg = row["msg"].as_str().unwrap_or_default();
        if matches!(row["level"].as_str(), Some("error" | "critical" | "fatal"))
            || msg.starts_with("Failed to copy:")
        {
            messages.push(msg.to_owned());
        }
    }
    let reason = messages.join("\n").to_lowercase();
    let (code, message) = if reason.contains("max transfer limit reached") {
        (
            "cloud_quota",
            "已达到本次复制的流量额度，已完成的文件保留。",
        )
    } else if reason.contains("unknown flag: --inplace") {
        ("unsupported_version", "此 Rclone 版本缺少复制所需的临时写入支持。请使用节点随包的 Rclone 或升级 PATH 中的版本。")
    } else if reason.contains("immutable file modified") {
        (
            "conflict",
            "目标已有同名文件，原文件已保留。可改用其他目标目录。",
        )
    } else if reason.contains("host key verification failed")
        || reason.contains("remote host identification has changed")
    {
        (
            "host_key",
            "无法确认 SSH 主机密钥。请在设备页核对目标设备的连接身份后重试。",
        )
    } else {
        (
            "transfer_failed",
            messages
                .last()
                .map(String::as_str)
                .unwrap_or("Rclone 执行失败。"),
        )
    };
    json!({"code":code, "message":message.chars().take(800).collect::<String>()})
}

fn reset_log(log: &mut File, length: u64) -> Result<()> {
    log.set_len(length)?;
    // Truncating does not move the shared cursor. Windows needs the cursor
    // restored before this same handle is inherited by the fallback writer.
    log.seek(SeekFrom::End(0))?;
    Ok(())
}

pub fn worker(folder: &Path, input: impl Read) -> Result<()> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("worker.lock"))?;
    lock.lock()?;
    let path = folder.join("job.json");
    let mut row = node::json_file(&path)?;
    if row["phase"] != "running" {
        return Ok(());
    }
    let log_path = folder.join("transfer.log");
    let outcome = (|| -> Result<&str> {
        let request: Value = serde_json::from_reader(input)?;
        let peer = request.get("peer").filter(|p| p.is_object());
        let commands = if request.is_array() {
            request.clone()
        } else {
            request["commands"].clone()
        };
        let commands: Vec<Vec<String>> = serde_json::from_value(commands)?;
        row["started"] = json!(true);
        row["lifetime_version"] = json!(1);
        row["lifecycle"] = json!("active");
        super::lifetime::persist(&path, &row)?;
        let mut log = super::lifetime::log_file(&log_path)?;
        if request["native"].is_object() {
            return super::native_transfer::run(&request["native"], folder, &log);
        }
        if request["segments"].is_object() {
            let plan = serde_json::from_value(request["segments"].clone())?;
            return super::segmented::receive(&plan, folder, &log);
        }
        if let Some(plan) = peer {
            let start = log.metadata()?.len();
            if let Some(phase) = super::controller::run(plan, folder, &mut log)? {
                return Ok(phase);
            }
            // Handshake declined before any copy. Keep fallback receipts independent.
            reset_log(&mut log, start)?;
            let _ = std::fs::remove_file(folder.join("archive.sent"));
            if plan["proof_notice"] == true {
                File::create(folder.join("proofs.done"))?;
            }
        }
        run(&commands, folder, &log)
    })();
    let error = match outcome {
        Ok("error") => Some(failure(&log_path)),
        Ok(phase) => {
            row["phase"] = json!(phase);
            None
        }
        Err(err) => Some(json!({"code":"transfer_failed","message":err.to_string()})),
    };
    if let Some(error) = error {
        row["phase"] = json!("error");
        row["error"] = error["message"].clone();
        row["failure"] = error;
    }
    if super::lifetime::recover(folder, &mut row)? {
        return super::lifetime::persist(&path, &row);
    }
    // A gate can reject GO, or the writer can exit, before our polling loop
    // observes cancellation. Only after every writer is gone may that exit
    // be published as cancellation instead of a spurious transfer failure.
    if folder.join("cancel").exists() {
        row["phase"] = json!("cancelled");
        if let Some(fields) = row.as_object_mut() {
            fields.remove("error");
            fields.remove("failure");
        }
    }
    if row["cloud_month"].as_str().is_some_and(|s| !s.is_empty()) {
        let count = File::open(log_path)
            .and_then(|file| super::traffic::scan(file, 0, None, 0.0, 0.0, true))
            .ok()
            .and_then(|r| r.count);
        row["cloud_bytes"] = json!(count);
    }
    super::lifetime::persist(&path, &row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn fallback_log_preserves_receipts_and_shared_append_cursor() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("transfer.log");
        std::fs::write(&path, b"previous receipt\n").unwrap();
        let mut log = super::super::lifetime::log_file(&path).unwrap();
        let start = log.metadata().unwrap().len();
        let mut inherited = log.try_clone().unwrap();
        inherited.write_all(b"declined helper diagnostic\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"previous receipt\ndeclined helper diagnostic\n");
        reset_log(&mut log, start).unwrap();
        inherited.write_all(b"fallback\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"previous receipt\nfallback\n");
        #[cfg(windows)]
        assert_eq!(OpenOptions::new().write(true).open(&path).unwrap_err().raw_os_error(), Some(32));
        drop(log);
        #[cfg(windows)]
        assert_eq!(OpenOptions::new().write(true).open(&path).unwrap_err().raw_os_error(), Some(32));
        drop(inherited);
        assert!(OpenOptions::new().write(true).open(&path).is_ok());
    }
}
