use super::*;
use sha2::{Digest, Sha256};
use super::super::runtime::Peer;
#[cfg(unix)]
use super::super::cloud;

fn text_page(bytes: &[u8], request: &Value) -> Result<Value> {
    Snapshot::capture(bytes.to_vec(), Value::Null, 0.0)?.page(request)
}

fn no_rclone_command(test: &str, marker: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test]).env("PATH", "").env(marker, "1").env_remove("WEVIA_LOCAL_LISTING");
    for (key, _) in std::env::vars_os().filter(|(key, _)| key.to_string_lossy().starts_with("RCLONE_")) {
        cmd.env_remove(key);
    }
    cmd.env("RCLONE_CONFIG", "");
    cmd
}

#[derive(Default)]
struct TestHost {
    peer: Mutex<Option<Peer>>,
    account: Mutex<String>,
}

impl Host for TestHost {
    fn device(&self) -> Value { json!({"endpoint":"a".repeat(64),"name":"fixture"}) }
    fn peers(&self) -> Result<Vec<Peer>> { Ok(self.peer.lock().unwrap().clone().into_iter().collect()) }
    fn ssh(&self, endpoint: &str, connection: &str) -> Result<Vec<String>> {
        let peers = self.peers()?;
        ensure!(peers.iter().any(|p| p.endpoint == endpoint && p.connection == connection), "fixture: stale connection");
        Ok(vec!["false".into(), "-tt".into(), format!("{}@fixture", self.account.lock().unwrap())])
    }
    fn mkdir_on_peer(&self, _: &str, _: &str, _: &str, _: &str) -> Result<()> { bail!("unused") }
    fn authorize_copy(&self, bindings: &[(String, String)], start: impl FnOnce() -> Result<Value>) -> Result<Value> {
        for (endpoint, connection) in bindings { self.ssh(endpoint, connection)?; }
        start()
    }
}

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

#[test]
fn decoded_snapshots_keep_source_revision_and_unicode_offsets() {
    for little in [true, false] {
        let mut bytes = if little { vec![0xff, 0xfe] } else { vec![0xfe, 0xff] };
        for unit in "中🙂\nabc".encode_utf16() {
            bytes.extend(if little { unit.to_le_bytes() } else { unit.to_be_bytes() });
        }
        let size = bytes.len();
        let revision = format!("{:x}", Sha256::digest(&bytes));
        let snapshot = Snapshot::capture(bytes, Value::Null, 0.0).unwrap();
        let first = snapshot.page(&json!({"limit":2})).unwrap();
        assert_eq!(first["text"], "中🙂");
        assert_eq!(first["size"], size);
        assert_eq!(first["revision"], revision);
        let rest = snapshot.page(&json!({"offset":first["next_offset"],"revision":revision})).unwrap();
        assert_eq!(rest["text"], "\nabc");
        assert!(rest["next_offset"].is_null());
        assert!(snapshot.page(&json!({"offset":7})).is_err());
    }
    let bytes = b"\xef\xbb\xbftext";
    let page = text_page(bytes, &json!({})).unwrap();
    assert_eq!(page["text"], "text");
    assert_eq!(page["size"], bytes.len());
    assert_eq!(page["revision"], format!("{:x}", Sha256::digest(bytes)));
    assert!(text_page(&[0xff,0xfe,0x00,0xd8], &json!({})).is_err());
}

#[test]
fn snapshot_budget_counts_utf16_expansion() {
    let bytes: Vec<_> = [0xff,0xfe].into_iter()
        .chain(std::iter::repeat_n([0x2d,0x4e], MAX_BYTES as usize / 2 - 1).flatten()).collect();
    let snapshot = Arc::new(Snapshot::capture(bytes, Value::Null, 0.0).unwrap());
    assert_eq!(snapshot.size, MAX_BYTES as usize);
    assert!(snapshot.text.len() > snapshot.size);
    let cache = Cache::default();
    for i in 0..16 {
        cache.insert(Key { source:"local".into(), path:i.to_string(), authority:"native".into() },
            Arc::clone(&snapshot), 0).unwrap();
    }
    let entries = cache.entries.lock().unwrap();
    assert_eq!(entries.len(), CACHE_BYTES / snapshot.text.len());
    assert!(entries.iter().map(|(_, snapshot, _)| snapshot.text.len()).sum::<usize>() <= CACHE_BYTES);
}

#[cfg(windows)]
#[test]
#[ignore = "requires a local WSL temporary directory and a packaged Wevia worker"]
fn wsl_storage_owner_browses_and_copies_both_directions() -> Result<()> {
    let temp=tempfile::tempdir()?;
    let wsl=tempfile::tempdir_in(std::env::var("WEVIA_TEST_WSL_TEMP")?)?;
    let runtime=Runtime::new(PathBuf::from(std::env::var("WEVIA_TEST_APP")?),temp.path().join("state"));
    let host=TestHost::default();
    let local=temp.path().join("local");
    fs::create_dir(&local)?;
    fs::write(wsl.path().join("样本.txt"),"from WSL")?;
    fs::write(local.join("fixture.txt"),"to WSL")?;
    let location=|path:&Path|json!({"source":"local","path":path,"native_path":true});
    let before=rclone::stamp(wsl.path())?;
    let page=runtime.operate(&host,&json!({"action":"storage-browse","location":location(wsl.path()),"project_directory":true}))
        .with_context(||format!("WSL directory stamp {before} -> {:?}",rclone::stamp(wsl.path())))?;
    assert_eq!(page["native_path"],json!(wsl.path()));
    assert_eq!(page["entries"][0]["name"],"样本.txt");
    let file=location(&wsl.path().join("样本.txt"));
    let first=runtime.operate(&host,&json!({"action":"storage-file-read","location":file,"limit":4}))?;
    let next=json!({"action":"storage-file-read","location":file,"offset":first["next_offset"],"revision":first["revision"]});
    assert_eq!(first["text"],"from");
    assert_eq!(runtime.operate(&host,&next)?["text"]," WSL");
    for (src,dest,expected) in [(wsl.path().join("样本.txt"),local.as_path(),"from WSL"),
                               (local.join("fixture.txt"),wsl.path(),"to WSL")] {
        let job=runtime.operate(&host,&json!({"action":"storage-copy","source":location(&src),
            "destination":location(dest),"directory":false}))?;
        let end=std::time::Instant::now()+std::time::Duration::from_secs(30);
        loop {
            let status=runtime.status()?;
            let row=status["jobs"].as_array().unwrap().iter().find(|r|r["id"]==job["job"]).unwrap();
            if row["phase"]!="running" {
                assert_eq!(row["phase"],"complete","{row}");
                break;
            }
            assert!(std::time::Instant::now()<end,"{row}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(fs::read_to_string(dest.join(src.file_name().unwrap()))?,expected);
    }
    fs::write(wsl.path().join("样本.txt"),"different")?;
    assert!(runtime.operate(&host,&next).is_err());
    Ok(())
}

#[test]
fn local_read_and_info_work_without_rclone() {
    if std::env::var_os("WEVIA_TEST_READ_NO_RCLONE").is_none() {
        let result = no_rclone_command("storage::file_read::tests::local_read_and_info_work_without_rclone",
            "WEVIA_TEST_READ_NO_RCLONE").output().unwrap();
        assert!(result.status.success(), "{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("text.txt");
    fs::write(&path, "织域🙂\n第二行").unwrap();
    let runtime = Runtime::new(tmp.path().join("app"), tmp.path().into());
    let host = TestHost::default();
    assert!(rclone::program(&runtime.app).is_none());
    let mkdir = json!({"location":{"source":"local","path":tmp.path()},"name":"新目录"});
    let created = runtime.mkdir(&host, &mkdir).unwrap();
    assert_eq!(created["location"]["path"], tmp.path().join("新目录").to_str().unwrap());
    assert!(tmp.path().join("新目录").is_dir());
    assert!(runtime.mkdir(&host, &mkdir).is_err());
    for name in ["child/grandchild", "..", "．"] {
        let mut invalid = mkdir.clone();
        invalid["name"] = json!(name);
        assert!(runtime.mkdir(&host, &invalid).is_err());
    }
    assert!(!tmp.path().join("．").exists());
    let location = json!({"source":"local","path":path});
    assert_eq!(runtime.file_info(&host, &location).unwrap()["size"], path.metadata().unwrap().len());
    let first = runtime.read_text(&host, &json!({"location":location,"limit":3})).unwrap();
    let request = json!({"location":location,"offset":first["next_offset"],"revision":first["revision"]});
    assert_eq!(first["text"], "织域🙂");
    assert_eq!(first["consistency"], "snapshot");
    assert!(first["sampled_at"].as_f64().unwrap() > 0.0);
    let second = runtime.read_text(&host, &request).unwrap();
    assert_eq!(second["text"], "\n第二行");
    assert_eq!(second["sampled_at"], first["sampled_at"]);
    assert!(!runtime.folder().exists());
    assert!(runtime.read_text(&host, &json!({"location":location,"offset":1})).is_err());
    fs::write(&path, "replacement").unwrap();
    assert!(runtime.read_text(&host, &request).unwrap_err().to_string().contains("变化"));
    fs::write(&path, vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
    assert!(runtime.file_info(&host, &location).is_ok());
    assert!(runtime.read_text(&host, &json!({"location":location})).is_err());
    let mut ambiguous = location.clone();
    ambiguous["path_error"] = json!("ambiguous");
    assert!(runtime.file_info(&host, &ambiguous).is_err());
    #[cfg(unix)] {
        let link = tmp.path().join("link.txt");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(runtime.file_info(&host, &json!({"source":"local","path":link})).is_err());
    }
}

#[test]
fn native_operations_without_rclone_reject_unresolved_file_configuration() {
    if std::env::var_os("WEVIA_TEST_READ_CONFIG").is_none() {
        for mode in ["explicit", "default", "disabled"] {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("rclone/rclone.conf");
            fs::create_dir(config.parent().unwrap()).unwrap();
            let mut cmd = no_rclone_command(
                "storage::file_read::tests::native_operations_without_rclone_reject_unresolved_file_configuration",
                "WEVIA_TEST_READ_CONFIG");
            cmd.env("WEVIA_TEST_CONFIG_FILE", &config)
                .env("XDG_CONFIG_HOME", tmp.path()).env("APPDATA", tmp.path());
            if mode == "explicit" { cmd.env("RCLONE_CONFIG", &config); }
            if mode == "default" {
                // Only this isolated child searches defaults; do not inspect
                // or modify the developer's actual configuration directories.
                cmd.env_remove("RCLONE_CONFIG").env("HOME", tmp.path())
                    .env("USERPROFILE", tmp.path()).current_dir(tmp.path());
            }
            let result = cmd.output().unwrap();
            assert!(result.status.success(), "{mode}: {}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        }
        return;
    }
    let config = PathBuf::from(std::env::var_os("WEVIA_TEST_CONFIG_FILE").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(tmp.path().join("app"), tmp.path().into());
    let host = TestHost::default();
    assert!(rclone::program(&runtime.app).is_none());
    let literal = tmp.path().join("token;leaf");
    fs::write(&literal, b"literal path").unwrap();
    fs::write(tmp.path().join("token；leaf"), b"custom encoded path").unwrap();
    let location = json!({"source":"local","path":literal});
    let read = json!({"location":location});
    let mkdir = json!({"location":{"source":"local","path":tmp.path()},"name":"child"});
    if std::env::var_os("RCLONE_CONFIG").is_some_and(|value| value.is_empty()) {
        // Rclone's explicit empty config disables the default file altogether.
        fs::write(&config, b"[local]\ntype = local\nencoding = Slash,Dot,Semicolon\n").unwrap();
        assert_eq!(runtime.read_text(&host, &read).unwrap()["text"], "literal path");
        assert!(runtime.mkdir(&host, &mkdir).is_ok());
        return;
    }
    // An explicit missing or empty config has no local encoding to resolve.
    assert_eq!(runtime.read_text(&host, &read).unwrap()["text"], "literal path");
    fs::write(&config, b"").unwrap();
    assert!(runtime.file_info(&host, &location).is_ok());
    assert!(runtime.mkdir(&host, &mkdir).is_ok());
    fs::remove_dir(tmp.path().join("child")).unwrap();
    fs::write(&config, b"[local]\ntype = local\nencoding = Slash,Dot,Semicolon\n").unwrap();
    assert!(runtime.file_info(&host, &location).is_err());
    assert!(runtime.read_text(&host, &read).is_err());
    assert!(runtime.mkdir(&host, &mkdir).is_err());
    assert!(!tmp.path().join("child").exists());
    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    assert!(runtime.mkdir(&host, &mkdir).is_err());
    fs::remove_dir(&config).unwrap();
    assert!(runtime.mkdir(&host, &mkdir).is_ok());
}

#[test]
fn snapshots_are_bounded_expire_and_are_revoked_without_content_fallback() {
    let cache = Cache::default();
    let key = |i| Key { source:"peer/fixture".into(), path:format!("file{i}"), authority:"account-a".into() };
    let value = || Arc::new(Snapshot { text:"x".repeat(MAX_BYTES as usize).into_boxed_str(),
        encoding:"utf-8", characters:MAX_BYTES as usize, size:MAX_BYTES as usize, revision:"same-content".into(),
        metadata:json!({}), sampled_at:1.0 });
    for i in 0..17 { cache.insert(key(i), value(), 0).unwrap(); }
    assert_eq!(cache.entries.lock().unwrap().len(), 16);
    assert!(cache.get(&key(0), "same-content").is_err());
    let mut changed_account = key(16);
    changed_account.authority = "account-b".into();
    assert!(cache.get(&changed_account, "same-content").is_err());
    cache.entries.lock().unwrap().back_mut().unwrap().2 = Instant::now() - CACHE_TTL;
    assert!(cache.get(&key(16), "same-content").err().unwrap().to_string().contains("过期"));
    cache.forget("peer/fixture");
    assert!(cache.get(&key(15), "same-content").is_err());
    assert!(cache.insert(key(18), value(), 0).is_err());
}

#[cfg(unix)]
struct Fixture {
    tmp: tempfile::TempDir,
    runtime: Runtime,
    host: TestHost,
}

#[cfg(unix)]
impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        let bin = app.join("tool-bin").join(crate::node::arch());
        fs::create_dir_all(&bin).unwrap();
        let state = tmp.path().join("state");
        fs::create_dir(&state).unwrap();
        for (path, script) in [
            (bin.join("rclone"), include_str!("../../../tests/fixtures/storage_read_rclone.py")),
            (tmp.path().join("wevia"), include_str!("../../../tests/fixtures/storage_read_worker.py")),
        ] {
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(tmp.path().join("payload"), b"abcdefgh").unwrap();
        fs::write(tmp.path().join("object-id"), b"original").unwrap();
        fs::write(state.join("ssh_ed25519"), b"fixture-key").unwrap();
        fs::write(state.join("known_hosts"), b"fixture-host").unwrap();
        Self { runtime:Runtime::new(app, state), tmp, host:TestHost::default() }
    }
    fn location(&self) -> Value { json!({"source":"remote/fixture","path":"notes.txt","object_id":"original"}) }
    fn downloads(&self) -> Vec<Value> {
        fs::read_to_string(self.tmp.path().join("downloads")).unwrap_or_default()
            .lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }
    fn bytes(&self) -> u64 {
        self.runtime.ledger.lock().unwrap().summary(&["fixture".into()], &records(&self.runtime.folder()).unwrap(),
            &self.runtime.folder(), now()).unwrap()["remotes"][0]["usage"]["download"]["bytes"].as_u64().unwrap()
    }
    fn peer(&self) -> Value {
        let endpoint = "b".repeat(64);
        *self.host.peer.lock().unwrap() = Some(Peer { endpoint:endpoint.clone(), name:"peer".into(),
            platform:"linux".into(), status:"online".into(), connection:"generation-one".into(),
            can_transfer:false, native_helper:false, mesh_member:None, mesh_incarnation:None });
        *self.host.account.lock().unwrap() = "alice".into();
        json!({"source":format!("peer/{endpoint}"),"path":"/notes.txt","connection":"generation-one"})
    }
}

#[cfg(unix)]
#[test]
fn remote_pages_share_one_snapshot_preserve_history_and_account_download_once() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    for i in 0..12 {
        let folder = runtime.folder().join(format!("{i:032x}"));
        fs::create_dir_all(&folder).unwrap();
        crate::node::write_json(&folder.join("job.json"), &json!({"created":now()-100.0-i as f64,"phase":"complete"})).unwrap();
    }
    let mut policy = cloud::default_policy();
    policy["download_limit"] = json!(8);
    policy["download_rate"] = json!(64);
    runtime.ledger.lock().unwrap().save("fixture", &policy).unwrap();
    let location = fixture.location();
    let first = runtime.read_text(&fixture.host, &json!({"location":location,"limit":3})).unwrap();
    assert_eq!(first["text"], "abc");
    let mut request = json!({"location":location,"offset":first["next_offset"],"revision":first["revision"],"limit":3});
    let second = runtime.read_text(&fixture.host, &request).unwrap();
    request["offset"] = second["next_offset"].clone();
    assert_eq!(runtime.read_text(&fixture.host, &request).unwrap()["text"], "gh");
    let commands = fixture.downloads();
    assert_eq!(commands.len(), 1);
    let args = commands[0].as_array().unwrap();
    assert!(args.windows(2).any(|pair| pair == [json!("--bwlimit"),json!("64B")]));
    assert!(args.windows(2).any(|pair| pair == [json!("--max-transfer"),json!("8B")]));
    assert_eq!(fixture.bytes(), 8);
    assert_eq!(runtime.status().unwrap()["jobs"].as_array().unwrap().len(), 12);
    runtime.reap_transfers(Duration::ZERO).unwrap();
    assert_eq!(records(&runtime.folder()).unwrap().len(), 12);
    assert!(runtime.read_text(&fixture.host, &json!({"location":location})).unwrap_err().to_string().contains("额度"));
    assert_eq!(fixture.downloads().len(), 1);
}

#[cfg(unix)]
#[test]
fn failed_partial_read_is_settled_before_receipt_cleanup_and_survives_restart() {
    let fixture = Fixture::new();
    fs::write(fixture.tmp.path().join("fail-download"), b"fail").unwrap();
    let error = fixture.runtime.read_text(&fixture.host, &json!({"location":fixture.location()})).unwrap_err();
    assert!(error.to_string().contains("fixture download failed"));
    assert_eq!(fixture.bytes(), 3);
    fixture.runtime.reap_transfers(Duration::ZERO).unwrap();
    assert!(records(&fixture.runtime.folder()).unwrap().is_empty());
    let mut reopened = cloud::Ledger::new(&fixture.runtime.state);
    let result = reopened.summary(&["fixture".into()], &[], &fixture.runtime.folder(), now()).unwrap();
    assert_eq!(result["remotes"][0]["usage"]["download"]["bytes"], 3);
    assert_eq!(fixture.bytes(), 3);
}

#[cfg(unix)]
#[test]
fn remote_revision_identifies_captured_bytes_and_current_object_identity_is_required() {
    let fixture = Fixture::new();
    let location = fixture.location();
    let first = fixture.runtime.read_text(&fixture.host, &json!({"location":location,"limit":3})).unwrap();
    let request = json!({"location":location,"offset":3,"revision":first["revision"]});
    // Same size/mtime is deliberately undetectable to metadata. The remaining
    // page must come from captured bytes, never splice in a new download.
    fs::write(fixture.tmp.path().join("payload"), b"ABCDEFGH").unwrap();
    assert_eq!(fixture.runtime.read_text(&fixture.host, &request).unwrap()["text"], "defgh");
    assert_eq!(fixture.downloads().len(), 1);
    let fresh = fixture.runtime.read_text(&fixture.host, &json!({"location":location})).unwrap();
    assert_eq!(fresh["text"], "ABCDEFGH");
    assert_ne!(fresh["revision"], first["revision"]);
    fs::write(fixture.tmp.path().join("object-id"), b"replacement").unwrap();
    assert!(fixture.runtime.read_text(&fixture.host, &request).is_err());
    assert_eq!(fixture.downloads().len(), 2);
}

#[cfg(unix)]
#[test]
fn peer_pages_recheck_account_connection_membership_and_host_identity() {
    let fixture = Fixture::new();
    let location = fixture.peer();
    let first = fixture.runtime.read_text(&fixture.host, &json!({"location":location,"limit":3})).unwrap();
    let request = json!({"location":location,"offset":3,"revision":first["revision"]});
    *fixture.host.account.lock().unwrap() = "bob".into();
    assert!(fixture.runtime.read_text(&fixture.host, &request).is_err());
    *fixture.host.account.lock().unwrap() = "alice".into();
    fs::write(fixture.runtime.state.join("known_hosts"), b"new host identity").unwrap();
    assert!(fixture.runtime.read_text(&fixture.host, &request).is_err());
    fixture.host.peer.lock().unwrap().as_mut().unwrap().connection = "generation-two".into();
    assert!(fixture.runtime.read_text(&fixture.host, &request).is_err());
    *fixture.host.peer.lock().unwrap() = None;
    assert!(fixture.runtime.read_text(&fixture.host, &request).is_err());
    assert_eq!(fixture.downloads().len(), 1);
}

#[cfg(unix)]
#[test]
fn cloud_config_replacement_revokes_cached_pages() {
    let fixture = Fixture::new();
    let location = fixture.location();
    let first = fixture.runtime.read_text(&fixture.host, &json!({"location":location,"limit":3})).unwrap();
    let exe = fixture.runtime.program().unwrap();
    fs::write(exe.with_file_name("rclone.conf"), b"[fixture]\ntype = memory\n").unwrap();
    let request = json!({"location":location,"offset":3,"revision":first["revision"]});
    assert!(fixture.runtime.read_text(&fixture.host, &request).is_err());
    assert_eq!(fixture.downloads().len(), 1);
}

#[cfg(unix)]
#[test]
fn first_remote_read_obeys_the_existing_same_cloud_admission() {
    let fixture = Fixture::new();
    let job = fixture.runtime.folder().join("e".repeat(32));
    fs::create_dir_all(&job).unwrap();
    crate::node::write_json(&job.join("job.json"), &json!({"phase":"running","created":now(),
        "source":{"source":"remote/fixture"},"destination":{"source":"local"}})).unwrap();
    let error = fixture.runtime.read_text(&fixture.host, &json!({"location":fixture.location()})).unwrap_err();
    assert!(error.to_string().contains("已有复制任务"));
    assert!(fixture.downloads().is_empty());
}
