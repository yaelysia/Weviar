//! Resolve a reservation in the same authenticated SFTP filesystem Rclone uses.
use crate::agent::transport::ChildGroup;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

// SFTP v3, as used by OpenSSH. Only INIT and the read-only REALPATH operation.
fn frame(input: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    input.write_all(&(payload.len() as u32).to_be_bytes())?;
    input.write_all(payload)?;
    input.flush()
}

fn reply(output: &mut impl Read) -> Option<Vec<u8>> {
    let mut length = [0; 4];
    output.read_exact(&mut length).ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if !(5..=65536).contains(&length) {
        return None;
    }
    let mut packet = vec![0; length];
    output.read_exact(&mut packet).ok()?;
    Some(packet)
}

fn lookup(
    input: &mut impl Write,
    output: &mut impl Read,
    path: &str,
    id: u32,
) -> Option<Result<String, ()>> {
    let mut request = vec![16]; // SSH_FXP_REALPATH
    request.extend(id.to_be_bytes());
    request.extend(u32::try_from(path.len()).ok()?.to_be_bytes());
    request.extend(path.as_bytes());
    frame(input, &request).ok()?;
    let packet = reply(output)?;
    if packet.get(1..5)? != id.to_be_bytes() {
        return None;
    }
    match packet[0] {
        104 if packet.get(5..9)? == 1u32.to_be_bytes() => {
            // SSH_FXP_NAME
            let len = u32::from_be_bytes(packet.get(9..13)?.try_into().ok()?) as usize;
            let value = std::str::from_utf8(packet.get(13..13usize.checked_add(len)?)?).ok()?;
            (value.starts_with('/') && !value.contains('\0')).then(|| Ok(value.to_owned()))
        }
        101 if packet.get(5..9)? == 2u32.to_be_bytes() => Some(Err(())), // no such file
        _ => None,
    }
}

fn canonical(input: &mut impl Write, output: &mut impl Read, path: &str) -> Option<String> {
    frame(input, &[1, 0, 0, 0, 3]).ok()?;
    if reply(output)?.get(..5)? != [2, 0, 0, 0, 3] {
        return None;
    }
    if let Ok(value) = lookup(input, output, path, 1)? {
        return Some(value);
    }
    // The worker commonly reserves an absent destination. Resolve its existing
    // parent in the same session; more deeply missing paths stay unverified.
    let (parent, name) = match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some(pair) => pair,
        None => (".", path),
    };
    if matches!(name, "" | "." | "..") {
        return None;
    }
    let parent = lookup(input, output, parent, 2)?.ok()?;
    Some(super::locations::join(&parent, name, false))
}

pub(super) fn resolve(ssh: &[String], path: &str) -> Option<String> {
    if path.len() > 32768 || ssh.len() < 3 || ssh[ssh.len() - 2] != "-tt" {
        return None;
    }
    let mut command = Command::new(ssh.first()?);
    command.args(&ssh[1..ssh.len() - 2]).args([
        "-T",
        "-o",
        "StrictHostKeyChecking=yes",
        "-s",
        ssh.last()?,
        "sftp",
    ]);
    let mut child = ChildGroup::spawn(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .ok()?;
    let mut input = child.inner().stdin.take()?;
    let mut output = child.inner().stdout.take()?;
    let path = path.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = canonical(&mut input, &mut output, &path);
        drop(input);
        let _ = tx.send(result);
    });
    let result = rx.recv_timeout(Duration::from_secs(5)).ok()?;
    // Closing stdin ends a healthy SFTP session. ChildGroup terminates a
    // stalled ssh process and its ProxyCommand at the deadline.
    let _ = child.wait_for(Duration::from_millis(250));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_ssh_or_an_invalid_reply_leaves_the_path_unverified() {
        let temp = tempfile::tempdir().unwrap();
        let ssh = [
            temp.path()
                .join("missing-ssh")
                .to_string_lossy()
                .into_owned(),
            "-tt".into(),
            "peer".into(),
        ];
        assert!(resolve(&ssh, "/ordinary").is_none());
        assert!(reply(&mut u32::MAX.to_be_bytes().as_slice()).is_none());
        assert!(canonical(
            &mut Vec::new(),
            &mut [0, 0, 0, 5, 2, 0, 0, 0, 1].as_slice(),
            "/ordinary"
        )
        .is_none());
    }
}
