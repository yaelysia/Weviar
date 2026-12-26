//! Detached regular Rclone transfer worker sharing node receipts with older installations.
use crate::node;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn launcher(app: &Path) -> Result<PathBuf> {
    let path = node::launcher(app).context("安装目录无效。")?;
    Ok(if path.is_file() { path } else { std::env::current_exe()? })
}

impl super::runtime::Runtime {
    /// The caller has already published the running receipt under the admission lock.
    /// Always reap a spawned worker, including a failed handoff on stdin.
    pub(super) fn launch_transfer(&self, job: &Path, mut row: Value, env: &super::rclone::Env,
                                 request: Value, publishing: Option<File>) -> Result<()> {
        let native = request.get("native").is_some();
        let start = launcher(&self.app).and_then(|program| {
            let mut cmd = std::process::Command::new(program);
            cmd.arg("__storage-transfer").arg(job).envs(env);
            cmd.env("RCLONE_LOG_FILE", "").env("RCLONE_SYSLOG", "false").env("RCLONE_LOG_SYSTEMD", "false");
            cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
            node::detached(&mut cmd);
            Ok(cmd.spawn()?)
        });
        let error = match start {
            Err(error) => error,
            Ok(mut child) => {
                // The worker locks the attempt before reading. Release the
                // publisher's lock before a large message can fill the pipe.
                drop(publishing);
                let result = child.stdin.take().context("复制工作进程缺少输入。")
                    .and_then(|pipe| node::json_to(pipe, &request));
                if let Err(error) = result {
                    self.wait_for_transfer(child, row.clone());
                    error
                } else {
                    self.invalidate(&row);
                    self.wait_for_transfer(child, row);
                    return Ok(());
                }
            }
        };
        row["phase"] = json!("error");
        row["failure"] = json!({"code":"transfer_failed","message":error.to_string()});
        let path = job.join("job.json");
        if native {
            super::lifetime::persist(&path, &row)?;
        } else {
            row["error"] = row["failure"]["message"].clone();
            node::write_json(&path, &row)?;
        }
        Err(error)
    }
}

fn local_directory_ready(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        && super::copy::canonical(path).is_ok_and(|canonical| canonical == path)
}

pub fn run(commands: &[Vec<String>], folder: &Path, log: &File,
    mkdir_if_missing: Option<&Path>) -> Result<&'static str> {
    run_copy(commands, folder, log, mkdir_if_missing, false)
}

fn run_copy(commands: &[Vec<String>], folder: &Path, log: &File,
    mkdir_if_missing: Option<&Path>, upload: bool) -> Result<&'static str> {
    let marker = folder.join("cancel");
    if marker.exists() {
        return Ok("cancelled");
    }
    for (index, args) in commands.iter().enumerate() {
        let (program, args) = args.split_first().context("Rclone 命令为空。")?;
        if marker.exists() {
            return Ok("cancelled");
        }
        if index == 1 && commands.len() == 2
            && commands[0].get(1).is_some_and(|v| v == "copy")
            && args.first().is_some_and(|v| v == "mkdir")
            && mkdir_if_missing.is_some_and(local_directory_ready) {
            continue;
        }
        let mut launch = super::lifetime::Launch::new(folder, "copy", program, false)?;
        if upload { launch.command().env("WEVIAR_UPLOAD","1"); }
        launch.command().args(args).env("WEVIAR_TRAFFIC", "bulk").stderr(log.try_clone()?);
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

// Constructed only by the ordinary copy admission for a bounded internal
// member read. No public copy request can select this path.
pub(super) struct InlineRead {
    pub(super) folder: PathBuf,
    pub(super) row: Value,
    pub(super) lock: File,
    pub(super) args: Vec<String>,
    pub(super) env: super::rclone::Env,
    pub(super) limit: u64,
    pub(super) expected: u64,
}

fn check_read_size(bytes: &[u8], limit: u64, expected: u64) -> Result<()> {
    ensure!(bytes.len() as u64 <= limit, "文件超过 1 MiB，无法直接读取正文。");
    ensure!(bytes.len() as u64 == expected, "读取期间来源文件大小已变化，请从头读取。");
    Ok(())
}

fn capture(plan: &InlineRead, timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let marker = plan.folder.join("cancel");
    let (program, args) = plan.args.split_first().context("Rclone 命令为空。")?;
    let log = super::lifetime::log_file(&plan.folder.join("transfer.log"))?;
    let mut launch = super::lifetime::Launch::new(&plan.folder, "bounded-read", program, false)?;
    launch.command().args(args).envs(&plan.env)
        .env("RCLONE_LOG_FILE", "").env("RCLONE_SYSLOG", "false").env("RCLONE_LOG_SYSTEMD", "false")
        .stdout(Stdio::piped());
    // The existing durable start gate and inherited writer lease remain.
    // No detached transfer controller or intermediate body file is needed.
    let mut writer = launch.spawn(super::lifetime::Lease::Log(&log))?;
    let output = writer.stdout().context("缺少正文读取管道。")?;
    let (send, receive) = mpsc::sync_channel(1);
    let limit = plan.limit;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = output.take(limit.saturating_add(1)).read_to_end(&mut bytes).map(|_| bytes);
        let _ = send.send(result);
    });
    let mut writer = Some(writer);
    let result = (|| -> Result<Vec<u8>> {
        let mut bytes = None;
        loop {
            ensure!(!marker.exists(), "织域文件读取已取消。");
            if bytes.is_none() {
                match receive.try_recv() {
                    Ok(result) => {
                        let result = result?;
                        ensure!(result.len() as u64 <= plan.limit, "文件超过 1 MiB，无法直接读取正文。");
                        bytes = Some(result);
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => bail!("正文读取管道已中断。"),
                }
            }
            if let Some(child) = writer.as_mut() {
                if let Some(status) = child.poll()? {
                    drop(writer.take());
                    ensure!(status.success(), "{}", failure(&plan.folder.join("transfer.log"))["message"]
                        .as_str().unwrap_or("织域正文读取失败。"));
                }
            }
            if writer.is_none() && bytes.is_some() {
                let bytes = bytes.take().unwrap();
                check_read_size(&bytes, plan.limit, plan.expected)?;
                ensure!(!marker.exists(), "织域文件读取已取消。");
                return Ok(bytes);
            }
            ensure!(Instant::now() < deadline, "织域文件读取超时，已停止临时传输。");
            thread::sleep(Duration::from_millis(10));
        }
    })();
    // Close the group before joining the pipe reader on every exit path.
    drop(writer);
    reader.join().map_err(|_| anyhow::anyhow!("正文读取线程异常退出。"))?;
    result
}

impl InlineRead {
    pub(super) fn run(mut self, timeout: Duration) -> Result<Vec<u8>> {
        let _activity = super::segmented::Activity::start(&self.folder);
        let path = self.folder.join("job.json");
        self.row["started"] = json!(true);
        super::lifetime::persist(&path, &self.row)?;
        let result = capture(&self, timeout);
        self.row["phase"] = json!(if self.folder.join("cancel").exists() { "cancelled" }
            else if result.is_ok() { "complete" } else { "error" });
        if self.row["phase"] != "cancelled" {
            if let Err(error) = &result {
                self.row["failure"] = json!({"code":"transfer_failed","message":error.to_string()});
                self.row["error"] = json!(error.to_string());
            }
        }
        let active = super::lifetime::recover(&self.folder, &mut self.row)?;
        super::lifetime::persist(&path, &self.row)?;
        drop(self.lock);
        ensure!(!active, "正文读取进程尚未确认停止。");
        ensure!(self.row["phase"] != "cancelled", "织域文件读取已取消。");
        result
    }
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

// Also recognized when reading older receipts that stored only the message.
pub(super) const CONFLICT: &str = "目标已有同名文件，原文件已保留。可改用其他目标目录。";
pub(super) const HOST_KEY: &str = "无法确认 SSH 主机密钥。请在设备页核对目标设备的连接身份后重试。";
pub(super) const UNSUPPORTED: &str = "此 Rclone 版本缺少复制所需的临时写入支持。请使用节点随包的 Rclone 或升级 PATH 中的版本。";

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
        ("unsupported_version", UNSUPPORTED)
    } else if reason.contains("immutable file modified") {
        ("conflict", CONFLICT)
    } else if reason.contains("host key verification failed")
        || reason.contains("remote host identification has changed")
    {
        ("host_key", HOST_KEY)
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
    let _lock = node::exclusive_lock(folder.join("worker.lock"))?;
    let path = folder.join("job.json");
    let mut row = node::json_file(&path)?;
    if row["phase"] != "running" {
        return Ok(());
    }
    let log_path = folder.join("transfer.log");
    let outcome = (|| -> Result<&str> {
        let mut request: Value = serde_json::from_reader(std::io::BufReader::new(input))?;
        if request["native"].is_object() && request["native"]["attempt"] != row["attempt"] {
            // This delayed process belongs to an earlier launch. Never use
            // its plan to execute or finalize the current attempt.
            return Ok("superseded");
        }
        // Older installations supply the command list directly.
        let commands = if request.is_array() {
            request.take()
        } else {
            request.get_mut("commands").map(Value::take).unwrap_or_default()
        };
        let commands: Vec<Vec<String>> = serde_json::from_value(commands)?;
        row["started"] = json!(true);
        row["lifetime_version"] = json!(1);
        row["lifecycle"] = json!("active");
        super::lifetime::persist(&path, &row)?;
        let mut log = super::lifetime::log_file(&log_path)?;
        // Local work always has priority over forwarding optional ranges.
        let activity = super::segmented::Activity::start(folder);
        if request["native"].is_object() {
            return super::native_transfer::run(&request["native"], folder, &log);
        }
        if request["segments"].is_object() {
            let plan = serde_json::from_value(request["segments"].take())?;
            let Some(assisted) = super::segmented::receive(&plan, folder, &log, activity.as_ref())? else {
                return Ok("cancelled");
            };
            if assisted > 0 { row["assisted_bytes"] = json!(assisted); }
            return Ok("complete");
        }
        if let Some(plan) = request.get("peer").filter(|p| p.is_object()) {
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
        let mkdir_if_missing = request["mkdir_if_missing"].as_str().map(Path::new);
        let upload = row["target_identity"][0].as_str().is_some_and(|id| id.starts_with("sftp:"));
        run_copy(&commands, folder, &log, mkdir_if_missing, upload)
    })();
    let error = match outcome {
        Ok("superseded") => return Ok(()),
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
    super::lifetime::persist(&path, &row)?;
    // Until completion is durable a late cancellation can still require
    // this snapshot on resume. Cleanup must not invalidate a delivered job.
    if row["mode"] == "native" && row["phase"] == "complete" && row["cloud_source"].is_object() {
        let _ = std::fs::remove_dir_all(folder.join("cloud-source"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn mkdir_is_only_redundant_for_an_existing_canonical_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = super::super::copy::canonical(tmp.path()).unwrap();
        let target = root.join("target");
        assert!(!local_directory_ready(&target));
        std::fs::write(&target, b"file").unwrap();
        assert!(!local_directory_ready(&target));
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir(&target).unwrap();
        let target = super::super::copy::canonical(&target).unwrap();
        assert!(local_directory_ready(&target));
        #[cfg(unix)] {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&target, &alias).unwrap();
            assert!(!local_directory_ready(&alias));
        }
    }

    #[test]
    fn bounded_read_rejects_overflow_and_partial_content() {
        assert!(check_read_size(b"", 3, 0).is_ok());
        assert!(check_read_size(b"abc", 3, 3).is_ok());
        assert!(check_read_size(b"abcd", 3, 3).is_err());
        assert!(check_read_size(b"ab", 3, 3).is_err());
        assert!(check_read_size(b"abc", 4, 2).is_err());
    }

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
        assert_eq!(std::fs::OpenOptions::new().write(true).open(&path).unwrap_err().raw_os_error(), Some(32));
        drop(log);
        #[cfg(windows)]
        assert_eq!(std::fs::OpenOptions::new().write(true).open(&path).unwrap_err().raw_os_error(), Some(32));
        drop(inherited);
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_ok());
    }
}
