//! Sender side of the protocol-2 copy optimizer. Only an explicit pre-write
//! decline can switch back to SFTP once START has been sent.
use super::{batch, copy, helper};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::path::Path;
use std::process::{ChildStdin, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const HANDSHAKE: Duration = Duration::from_secs(25);
fn probe(args: &[String], cancel: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    let mut output = tempfile::tempfile()?;
    let mut launch = super::lifetime::Launch::new(cancel.parent().unwrap(), "probe", &args[0], false)?;
    launch.command().args(&args[1..]).stdout(output.try_clone()?);
    let mut child = launch.spawn(super::lifetime::Lease::Stderr)?;
    let deadline = Instant::now() + HANDSHAKE;
    loop {
        if let Some(s) = child.poll()? {
            if !s.success() || output.metadata()?.len() > limit {
                return Ok(None);
            }
            output.rewind()?;
            let mut data = Vec::new();
            output.take(limit).read_to_end(&mut data)?;
            return Ok(Some(data));
        }
        if cancel.exists() || Instant::now() > deadline || output.metadata()?.len() > limit {
            child.cancel()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(25));
    }
}
fn verify(plan: &Value, hello: &Value, cancel: &Path) -> Result<bool> {
    let dirs = helper::proof_dirs(plan);
    let proofs = hello["proofs"]
        .as_array()
        .filter(|v| v.len() == dirs.len())
        .context("路径证明无效。")?;
    let exe = plan["rclone"].as_str().context("缺少 Rclone")?;
    let remote = format!("{}:", plan["remote"].as_str().context("缺少远端")?);
    let make_cat = || {
        vec![
            exe.into(),
            "cat".into(),
            "--ask-password=false".into(),
            "--retries=1".into(),
        ]
    };
    for (proof, dir) in proofs.iter().zip(&dirs) {
        ensure!(
            proof.as_array().is_some_and(|p| p.len() == 2),
            "路径证明无效。"
        );
        let name = proof[0].as_str().context("路径证明无效。")?;
        let suffix = name
            .strip_prefix(".wevia-path-")
            .context("路径证明无效。")?;
        ensure!(
            (1..=64).contains(&suffix.len())
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "路径证明无效。"
        );
        let token = proof[1]
            .as_str()
            .filter(|t| {
                t.len() == 48
                    && t.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .context("路径证明无效。")?;
        let mut cat = make_cat();
        cat.extend([
            "--count=49".into(),
            "--".into(),
            remote.clone() + &super::locations::join(dir, name, false),
        ]);
        if probe(&cat, cancel, 49)?.as_deref() != Some(token.as_bytes()) {
            return Ok(false);
        }
    }
    if hello["overlap"] == true {
        return Ok(true);
    }
    if plan["op"] == "copy" {
        let n = hello["sourceRead"]
            .as_u64()
            .filter(|n| *n <= 4096)
            .context("来源证明无效。")?;
        let mut cat = make_cat();
        cat.extend(
            [
                "--tail=1",
                "--sftp-disable-concurrent-reads",
                "--buffer-size=0",
                "--separator=:",
                "--",
            ]
            .map(str::to_owned),
        );
        cat.push(remote.clone() + plan["source"].as_str().context("缺少来源")?);
        if !probe(&cat, cancel, n)?.is_some_and(|b| b.len() as u64 == n) {
            return Ok(false);
        }
    }
    let proof = &proofs[0];
    let name = proof[0].as_str().unwrap();
    let token = proof[1].as_str().unwrap();
    let target = remote
        + &super::locations::join(
            plan["folder"].as_str().unwrap(),
            &helper::challenge(name, plan["directory"] == true),
            false,
        );
    let staging = tempfile::tempdir_in(cancel.parent().unwrap())?;
    let sample = staging.path().join("check");
    fs::write(&sample, token.chars().rev().collect::<String>())?;
    let mut args = vec![exe.into(), "copyto".into(), "--ask-password=false".into()];
    args.extend(copy::flags(false).into_iter().filter(|f|plan["managed_ticket"].is_null()||*f!="--inplace=false").map(str::to_owned));
    if plan["managed_ticket"].is_string(){args.push("--inplace".into());}
    args.extend(["--".into(), sample.to_string_lossy().into_owned(), target]);
    Ok(probe(&args, cancel, 0)?.is_some())
}

fn pack(plan: &Value, archive: &Path, cancel: &Path) -> Result<bool> {
    let exe = plan["rclone"].as_str().context("缺少 Rclone")?;
    let mut launch = super::lifetime::Launch::new(cancel.parent().unwrap(), "archive", exe, false)?;
    launch.command().args([
            "archive",
            "create",
            "--format",
            "zip",
            "--ask-password=false",
            "--",
            plan["source"].as_str().unwrap(),
        ])
        .stdout(Stdio::piped());
    let mut child = launch.spawn(super::lifetime::Lease::Stderr)?;
    let mut stdout = child.stdout().unwrap();
    let mut file = File::create_new(archive)?;
    let (tx, rx) = mpsc::channel();
    let writer = thread::spawn(move || {
        let result = (|| -> io::Result<bool> {
            let copied = io::copy(&mut (&mut stdout).take(96 * 1024 * 1024), &mut file)?;
            Ok(copied < 96 * 1024 * 1024 || stdout.read(&mut [0u8;1])? == 0)
        })();
        let _ = tx.send(result.as_ref().is_ok_and(|ok| *ok));
        result
    });
    let result = loop {
        if let Some(status) = child.poll()? {
            break status.success();
        }
        if cancel.exists() || rx.try_recv() == Ok(false) {
            child.cancel()?;
            break false;
        }
        thread::sleep(Duration::from_millis(40));
    };
    Ok(writer.join().unwrap_or(Ok(false))? && result && !cancel.exists())
}

struct Session {
    child: super::lifetime::Writer,
    input: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
}
impl Session {
    fn open(plan: &Value, folder: &Path, log: &File) -> Result<Self> {
        let args: Vec<String> = serde_json::from_value(plan["ssh"].clone())?;
        let mut launch=if let Some(ticket)=plan["managed_ticket"].as_str(){
            if let Some(port)=plan["managed_stream_port"].as_u64().and_then(|n|u16::try_from(n).ok()){
                let mut launch=super::lifetime::Launch::new(folder,"helper",std::env::current_exe()?,true)?;
                launch.command().arg("__storage-archive-ssh")
                    .arg(super::reservation::archive_stream_config(&args,ticket,port,
                        Path::new(plan["managed_executor_state"].as_str().context("缺少执行节点状态目录。")?),
                        plan["managed_owner_member"].as_str().context("缺少资源所属成员身份。")?)?);
                launch
            }else{
                let (p,argv)=args.split_first().context("缺少 SSH 程序。")?;
                ensure!(plan["platform"]!="windows"&&ticket.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'-'|b'_')),
                    "归档受管连接参数无效。");
                let mut launch=super::lifetime::Launch::new(folder,"helper",p,true)?;
                launch.command().args(argv).arg(format!(r#"exec "$HOME/.local/share/claude-workbench/storage-helper.sh" --resource-archive {ticket}"#));
                launch
            }
        }else{
            let (p,argv)=args.split_first().context("缺少 SSH 程序。")?;
            let mut launch=super::lifetime::Launch::new(folder,"helper",p,true)?;
            launch.command().args(argv).arg(helper::helper_command(plan["platform"].as_str().unwrap_or(""),plan["native_helper"]==true));
            launch
        };
        launch.command().stdout(Stdio::piped());
        let mut child = launch.spawn(super::lifetime::Lease::Log(log))?;
        let input = child.input.take();
        let stdout = child.stdout().unwrap();
        let notice = (plan["proof_notice"] == true).then(|| folder.join("proofs.done"));
        let (tx, rx) = mpsc::sync_channel(2);
        thread::spawn(move || {
            let mut stream = BufReader::new(stdout);
            for index in 0..(2 + usize::from(notice.is_some())) {
                let mut bytes = Vec::new();
                if (&mut stream)
                    .take(4096)
                    .read_until(b'\n', &mut bytes)
                    .unwrap_or(0)
                    == 0
                {
                    break;
                }
                let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                if let Some(path) = notice
                    .as_ref()
                    .filter(|_| index == 1 && value == json!({"proofs_released":true}))
                {
                    let _ = File::create(path);
                    continue;
                }
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, input, rx })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.input.take();
        let end = Instant::now() + Duration::from_secs(4);
        while Instant::now() < end {
            if self.child.poll().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.cancel();
    }
}

pub(super) fn run(plan: &Value, folder: &Path, log: &mut File) -> Result<Option<&'static str>> {
    let cancel = folder.join("cancel");
    let mut started = false;
    let nonce = super::rclone::token()?;
    let helper_path = folder.join("helper.json");
    let mut receipt = json!({"nonce":nonce,"endpoint":plan["endpoint"],"connection":plan["connection"],"platform":plan["platform"],"started":false,"terminal":false});
    let result = (|| -> Result<Option<&'static str>> {
        let mut packed = None;
        let entries = if plan["op"] == "upload" {
            let source = Path::new(plan["source"].as_str().context("缺少来源")?);
            if dunce::canonicalize(folder)?.starts_with(dunce::canonicalize(source)?) {
                return Ok(None);
            }
            let Some(entries) = batch::source_manifest(source, &cancel, Default::default())? else {
                return Ok(None);
            };
            Some(entries)
        } else {
            None
        };
        if cancel.exists() {
            return Ok(Some("cancelled"));
        }
        let mut ssh = Session::open(plan, folder, log)?;
        let mut request = json!({"lifetime_nonce":nonce,"op":plan["op"],"directory":plan["directory"],"source":plan["source"],
            "folder":plan["folder"],"target":plan["target"],"sourceStat":plan["sourceStat"]});
        if plan["proof_notice"] == true {
            request["proof_notice"] = json!(true);
        }
        // Recovery is necessary only after we may have delivered the nonce.
        // Small directories and failed process launches have no remote receipt.
        super::lifetime::persist(&helper_path, &receipt)?;
        helper::send(ssh.input.as_mut().unwrap(), &request)?;
        let deadline = Instant::now() + HANDSHAKE;
        let hello = loop {
            if cancel.exists() {
                return Ok(Some("cancelled"));
            }
            if Instant::now() > deadline {
                return Ok(None);
            }
            match ssh.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) => break v,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Ok(None),
            }
        };
        if hello["protocol"] != 2 || hello["lifetime_receipt"] != 1 {
            // A legacy helper cannot provide this nonce's receipt. Do not
            // schedule an endless unsupported recovery probe after fallback.
            fs::remove_file(&helper_path)?;
            return Ok(None);
        }
        if hello["lifetime_nonce"] != nonce || !verify(plan, &hello, &cancel)? {
            return Ok(None);
        }
        if plan["proof_notice"] == true && hello["proof_notice"] != true {
            File::create(folder.join("proofs.legacy"))?;
        }
        if hello["overlap"] == true {
            helper::send(
                log,
                &json!({"level":"error","msg":"源和目标重叠，请选择其他目录。"}),
            )?;
            return Ok(Some("error"));
        }
        if let Some(entries) = entries {
            let dir = tempfile::tempdir_in(folder)?;
            let path = dir.path().join("files.zip");
            if !pack(plan, &path, &cancel)?
                || batch::archive_manifest(File::open(&path)?, Default::default())
                    .ok()
                    .as_ref()
                    != Some(&entries)
            {
                return Ok(None);
            }
            packed = Some((dir, path));
        }
        if cancel.exists() {
            return Ok(Some("cancelled"));
        }
        let size = packed
            .as_ref()
            .map(|(_, p)| p.metadata().map(|m| m.len()))
            .transpose()?
            .unwrap_or(0);
        receipt["started"] = json!(true);
        super::lifetime::persist(&helper_path, &receipt)?;
        started = true;
        helper::send(
            ssh.input.as_mut().unwrap(),
            &json!({"start":true,"size":size}),
        )?;
        let mut sender = None;
        if let Some((dir, path)) = packed {
            let mut input = ssh.input.take().unwrap();
            let mut progress = log.try_clone()?;
            let marker = folder.join("archive.sent");
            sender = Some(thread::spawn(move || -> Result<ChildStdin> {
                let _dir = dir;
                let mut file = File::open(path)?;
                let mut buffer = vec![0; 256 * 1024];
                let mut sent = 0;
                let report = |out: &mut File, n| {
                    helper::send(
                        out,
                        &json!({"stats":{"bytes":n,"totalBytes":size},"weviaStage":"upload"}),
                    )
                };
                report(&mut progress, 0)?;
                let mut last = Instant::now();
                loop {
                    let n = file.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    input.write_all(&buffer[..n])?;
                    sent += n as u64;
                    if last.elapsed() >= Duration::from_secs(1) {
                        report(&mut progress, sent)?;
                        last = Instant::now();
                    }
                }
                input.flush()?;
                report(&mut progress, sent)?;
                File::create(marker)?;
                helper::send(
                    &mut progress,
                    &json!({"stats":{"bytes":0,"totalBytes":0},"weviaStage":"materialize"}),
                )?;
                Ok(input)
            }));
        }
        loop {
            if let Some(status) = ssh.child.poll()? {
                let reply = ssh
                    .rx
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap_or(Value::Null);
                let sent=sender.take().is_none_or(|join|join.join().is_ok_and(|r|r.is_ok()));
                if reply==json!({"declined":true}){
                    // The helper sends this frame only before arming or
                    // materializing the target. Any ambiguous disconnect
                    // after START remains an error and never falls back.
                    receipt["terminal"]=json!(true);
                    receipt["phase"]=json!("declined");
                    super::lifetime::persist(&helper_path,&receipt)?;
                    return Ok(None);
                }
                if status.success() && sent && reply == json!({"complete":true}) {
                    receipt["terminal"] = json!(true);
                    receipt["phase"] = json!("complete");
                    super::lifetime::persist(&helper_path, &receipt)?;
                    return Ok(Some("complete"));
                }
                return Ok(Some("error"));
            }
            if cancel.exists() {
                ssh.input.take();
                if sender.is_some() {
                    ssh.child.cancel()?;
                }
                if let Some(join) = sender.take() {
                    let _ = join.join();
                }
                return Ok(Some("cancelled"));
            }
            thread::sleep(Duration::from_millis(60));
        }
    })();
    if cancel.exists() {
        return Ok(Some("cancelled"));
    }
    match result {
        Ok(v) => Ok(v),
        Err(e) if started => {
            helper::send(log, &json!({"level":"error","msg":e.to_string()}))?;
            Ok(Some("error"))
        }
        Err(_) => Ok(None),
    }
}

/// One authenticated recovery exchange; it never resends START or copy data.
pub(super) fn recover(folder: &Path, args: &[String], expected: &Value, native_helper: bool) -> Result<()> {
    use crate::agent::transport::ChildGroup;
    let journal = folder.join("job.json");
    let job = crate::node::json_file(&journal)?;
    let ack = expected["terminal"] == true && job["phase"] != "running";
    let op = if ack { "lifetime-ack" } else if folder.join("cancel").exists() { "lifetime-cancel" } else { "lifetime-status" };
    let (program, args) = args.split_first().context("缺少 SSH 程序。")?;
    let mut output = tempfile::tempfile()?;
    let mut command = std::process::Command::new(program);
    command.args(args).arg(helper::helper_command(expected["platform"].as_str().unwrap_or(""),native_helper))
        .stdin(Stdio::piped()).stdout(output.try_clone()?).stderr(Stdio::null());
    let mut child = ChildGroup::spawn(&mut command)?;
    helper::send(child.inner().stdin.as_mut().unwrap(), &json!({"op":op,"nonce":expected["nonce"]}))?;
    child.inner().stdin.take();
    ensure!(child.wait_for(Duration::from_secs(5))?.is_some_and(|s|s.success()), "接收设备的复制回执暂不可读。");
    drop(child);
    ensure!(output.metadata()?.len() <= 4096, "接收设备的复制回执过大。");
    output.rewind()?;
    let reply: Value = serde_json::from_reader(output)?;
    ensure!(reply["nonce"] == expected["nonce"] && reply["terminal"].is_boolean(), "接收设备的复制回执无效。");
    // Authorization was resolved before I/O. Merge only into the unchanged
    // nonce and while no live worker can publish over this recovery result.
    let lock = fs::OpenOptions::new().read(true).write(true).open(folder.join("worker.lock"))?;
    lock.try_lock().map_err(|_| anyhow::anyhow!("复制进程仍在发布状态。"))?;
    let path = folder.join("helper.json");
    let mut current = crate::node::json_file(&path)?;
    ensure!(current["nonce"] == expected["nonce"], "复制恢复身份已变化。");
    if ack && reply["terminal"] == true {
        fs::remove_file(path)?;
    } else {
        current["terminal"] = reply["terminal"].clone();
        current["phase"] = reply["phase"].clone();
        super::lifetime::persist(&path, &current)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_directory_fallback_has_no_remote_recovery_work() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let source=tmp.path().join("source");
        let transfer=tmp.path().join("transfer");
        fs::create_dir(&source)?;
        fs::create_dir(&transfer)?;
        fs::write(source.join("file"),b"hello")?;
        let mut log=super::super::lifetime::log_file(&transfer.join("transfer.log"))?;
        assert_eq!(run(&json!({"op":"upload","source":source}), &transfer, &mut log)?,None);
        assert!(!transfer.join("helper.json").exists());
        Ok(())
    }
}
