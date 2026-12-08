//! Sender side of the protocol-2 copy optimizer. Only an explicit pre-write
//! decline can switch back to SFTP once START has been sent.
use super::{batch, copy, helper};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const HANDSHAKE: Duration = Duration::from_secs(25);
fn command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    c
}
fn probe(args: &[String], cancel: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    let mut output = tempfile::tempfile()?;
    let mut child = command(&args[0])
        .args(&args[1..])
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + HANDSHAKE;
    loop {
        if let Some(s) = child.try_wait()? {
            if !s.success() || output.metadata()?.len() > limit {
                return Ok(None);
            }
            output.rewind()?;
            let mut data = Vec::new();
            output.take(limit).read_to_end(&mut data)?;
            return Ok(Some(data));
        }
        if cancel.exists() || Instant::now() > deadline || output.metadata()?.len() > limit {
            super::transfer::cancel(&mut child)?;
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
    args.extend(copy::flags(false).into_iter().map(str::to_owned));
    args.extend(["--".into(), sample.to_string_lossy().into_owned(), target]);
    Ok(probe(&args, cancel, 0)?.is_some())
}

fn pack(plan: &Value, archive: &Path, cancel: &Path) -> Result<bool> {
    let exe = plan["rclone"].as_str().context("缺少 Rclone")?;
    let mut child = command(exe)
        .args([
            "archive",
            "create",
            "--format",
            "zip",
            "--ask-password=false",
            "--",
            plan["source"].as_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let mut file = File::create_new(archive)?;
    let (tx, rx) = mpsc::channel();
    let writer = thread::spawn(move || {
        let result = (|| -> io::Result<bool> {
            let copied = io::copy(&mut (&mut stdout).take(96 * 1024 * 1024), &mut file)?;
            Ok(copied < 96 * 1024 * 1024 || stdout.read(&mut [0])? == 0)
        })();
        let _ = tx.send(result.as_ref().is_ok_and(|ok| *ok));
        result
    });
    let result = loop {
        if let Some(status) = child.try_wait()? {
            break status.success();
        }
        if cancel.exists() || rx.try_recv() == Ok(false) {
            super::transfer::cancel(&mut child)?;
            break false;
        }
        thread::sleep(Duration::from_millis(40));
    };
    Ok(writer.join().unwrap_or(Ok(false))? && result && !cancel.exists())
}

struct Session {
    child: Child,
    input: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
}
impl Session {
    fn open(plan: &Value, folder: &Path, log: &File) -> Result<Self> {
        let args: Vec<String> = serde_json::from_value(plan["ssh"].clone())?;
        let (p, args) = args.split_first().context("缺少 SSH 程序。")?;
        let mut child = command(p)
            .args(args)
            .arg(helper::helper_command(
                plan["platform"].as_str().unwrap_or(""),
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log.try_clone()?)
            .spawn()?;
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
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
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = super::transfer::cancel(&mut self.child);
    }
}

pub(super) fn run(plan: &Value, folder: &Path, log: &mut File) -> Result<Option<&'static str>> {
    let cancel = folder.join("cancel");
    let mut started = false;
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
        let mut request = json!({"op":plan["op"],"directory":plan["directory"],"source":plan["source"],
            "folder":plan["folder"],"target":plan["target"],"sourceStat":plan["sourceStat"]});
        if plan["proof_notice"] == true {
            request["proof_notice"] = json!(true);
        }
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
        if hello["protocol"] != 2 || !verify(plan, &hello, &cancel)? {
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
            if let Some(status) = ssh.child.try_wait()? {
                let reply = ssh
                    .rx
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap_or(Value::Null);
                if let Some(join) = sender.take() {
                    let _ = join.join();
                }
                if status.code() == Some(2) && reply == json!({"declined":true}) {
                    return Ok(None);
                }
                if status.success() && reply == json!({"complete":true}) {
                    return Ok(Some("complete"));
                }
                return Ok(Some("error"));
            }
            if cancel.exists() {
                ssh.input.take();
                if sender.is_some() {
                    super::transfer::cancel(&mut ssh.child)?;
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
