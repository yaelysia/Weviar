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

fn request(input: &mut impl Write, path: &str, id: u32) -> Option<()> {
    let mut request = vec![16];
    request.extend(id.to_be_bytes());
    request.extend(u32::try_from(path.len()).ok()?.to_be_bytes());
    request.extend(path.as_bytes());
    frame(input, &request).ok()
}
fn name(packet: &[u8]) -> Option<Result<String, ()>> {
    match packet[0] {
        104 if packet.get(5..9)? == 1u32.to_be_bytes() => {
            let len=u32::from_be_bytes(packet.get(9..13)?.try_into().ok()?) as usize;
            let value=std::str::from_utf8(packet.get(13..13usize.checked_add(len)?)?).ok()?;
            (value.starts_with('/') && !value.contains('\0')).then(||Ok(value.into()))
        }
        101 if packet.get(5..9)? == 2u32.to_be_bytes() => Some(Err(())),
        _ => None,
    }
}
fn canonical_many(input: &mut impl Write, output: &mut impl Read, paths: &[String]) -> Vec<Option<String>> {
    let mut result=vec![None;paths.len()];
    let run=(||->Option<()> {
        frame(input,&[1,0,0,0,3]).ok()?;
        if reply(output)?.get(..5)? != [2,0,0,0,3] {return None;}
        // Send all read-only requests before waiting; servers may answer them
        // out of order. This is one preflight, never a cross-operation cache.
        for (i,path) in paths.iter().enumerate(){request(input,path,i as u32+1)?;}
        let mut seen=vec![false;paths.len()];
        let mut parents=Vec::new();
        for _ in paths {
            let packet=reply(output)?;
            let id=u32::from_be_bytes(packet.get(1..5)?.try_into().ok()?) as usize;
            if id==0 || id>paths.len() || seen[id-1] {return None;}
            seen[id-1]=true;
            match name(&packet) {
                Some(Ok(path))=>result[id-1]=Some(path),
                Some(Err(()))=>{
                    let (parent,child)=match paths[id-1].rsplit_once('/') {
                        Some(("",name))=>("/",name),Some(pair)=>pair,None=>(".",paths[id-1].as_str())};
                    if !matches!(child,""|"."|"..") {parents.push((id-1,parent.to_owned(),child.to_owned()));}
                }
                None=>{}
            }
        }
        for (i,(_,parent,_)) in parents.iter().enumerate(){request(input,parent,paths.len() as u32+i as u32+1)?;}
        let mut seen=vec![false;parents.len()];
        for _ in &parents {
            let packet=reply(output)?;
            let id=u32::from_be_bytes(packet.get(1..5)?.try_into().ok()?) as usize;
            let i=id.checked_sub(paths.len()+1)?;
            if i>=parents.len() || seen[i] {return None;}
            seen[i]=true;
            if let Some(Ok(parent))=name(&packet) {
                let (target,_,child)=&parents[i];
                result[*target]=Some(super::locations::join(&parent,child,false));
            }
        }
        Some(())
    })();
    let _=run;
    result
}
#[cfg(test)]
fn canonical(input: &mut impl Write, output: &mut impl Read, path: &str) -> Option<String> {
    canonical_many(input,output,&[path.into()]).pop().flatten()
}

pub(super) fn resolve(ssh: &[String], path: &str) -> Option<String> {
    resolve_many(ssh,&[path.to_owned()]).pop().flatten()
}
pub(super) fn resolve_many(ssh: &[String], paths: &[String]) -> Vec<Option<String>> {
    let fallback=vec![None;paths.len()];
    if paths.is_empty() || paths.len()>2 || paths.iter().any(|p|p.len()>32768) || ssh.len()<3 || ssh[ssh.len()-2]!="-tt" {return fallback;}
    resolve_session(ssh,paths).unwrap_or(fallback)
}
fn resolve_session(ssh: &[String], paths: &[String]) -> Option<Vec<Option<String>>> {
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
    let paths = paths.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = canonical_many(&mut input, &mut output, &paths);
        drop(input);
        let _ = tx.send(result);
    });
    let timeout = Duration::from_secs(crate::node::mesh_gateway::SSH_PROBE_TIMEOUT_SECS);
    let result = rx.recv_timeout(timeout).ok()?;
    // Closing stdin ends a healthy SFTP session. ChildGroup terminates a
    // stalled ssh process and its ProxyCommand at the deadline.
    let _ = child.wait_for(Duration::from_millis(250));
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(id: u32, path: &str) -> Vec<u8> {
        let mut packet = vec![104];
        packet.extend(id.to_be_bytes());
        packet.extend(1u32.to_be_bytes());
        packet.extend((path.len() as u32).to_be_bytes());
        packet.extend(path.as_bytes());
        packet
    }

    #[test]
    fn batch_accepts_out_of_order_replies_and_resolves_absent_parent_once() {
        let mut output=Vec::new();
        frame(&mut output,&[2,0,0,0,3]).unwrap();
        let mut absent=vec![101];absent.extend(2u32.to_be_bytes());absent.extend(2u32.to_be_bytes());
        frame(&mut output,&absent).unwrap();
        frame(&mut output,&named(1,"/actual/source")).unwrap();
        frame(&mut output,&named(3,"/actual/parent")).unwrap();
        let mut input=Vec::new();
        assert_eq!(canonical_many(&mut input,&mut output.as_slice(),&["/link/source".into(),"/link/target".into()]),
            vec![Some("/actual/source".into()),Some("/actual/parent/target".into())]);
        let mut packets=input.as_slice();
        assert_eq!(reply(&mut packets).unwrap(),[1,0,0,0,3]);
        assert_eq!(&reply(&mut packets).unwrap()[1..5],1u32.to_be_bytes());
        assert_eq!(&reply(&mut packets).unwrap()[1..5],2u32.to_be_bytes());
        assert_eq!(&reply(&mut packets).unwrap()[1..5],3u32.to_be_bytes());
        assert!(packets.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn slow_ssh_start_still_resolves_the_file() -> io::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let temp = tempfile::tempdir()?;
        let ssh = temp.path().join("ssh");
        let mut response = Vec::new();
        frame(&mut response, &named(1, "/actual/file"))?;
        fs::write(ssh.with_extension("reply"), response)?;
        fs::write(&ssh, r#"#!/bin/sh
dd bs=1 count=9 of=/dev/null 2>/dev/null
sleep 6
printf '\000\000\000\005\002\000\000\000\003'
dd bs=1 count=18 of=/dev/null 2>/dev/null
cat "$0.reply"
"#)?;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
        let args = [ssh.to_string_lossy().into_owned(), "-tt".into(), "peer".into()];
        assert_eq!(resolve(&args, "/file").as_deref(), Some("/actual/file"));
        Ok(())
    }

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
