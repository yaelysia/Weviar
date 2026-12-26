//! Only the official stable or explicitly selected Alpha ARM64 asset can enter this cache. The phone
//! pulls its versioned ObjectRef over the ordinary authenticated data stream.
use super::*;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(crate) struct Provider(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    running: bool,
    completed: std::collections::HashMap<Option<String>, (Instant, Result<Release, String>)>,
}

struct Release {
    info: Value,
    asset: Value,
    authenticated: bool,
    file: Option<PathBuf>,
}

fn select(data: &Value, authenticated: bool, alpha: Option<&str>) -> Result<Release> {
    let version = release_version(data, alpha)?;
    let config = json!({"archives":{"arm64":"weviar-android-{version}-arm64-v8a.apk"}});
    let asset = release_asset(data, &config, "arm64", version)?;
    ensure!(asset["state"] == "uploaded", "Android 安装包尚未上传完成。");
    Ok(Release {
        info: json!({"version":version,"size":asset["size"],"digest":asset["digest"]}),
        asset: asset.clone(),
        authenticated,
        file: None,
    })
}

fn prepare(state: &Path, previous: Option<Release>, fetch: bool, alpha: Option<&str>) -> Result<Release> {
    let mut package = match previous {
        Some(p) => p,
        None => {
            let reference = alpha.map(|v| format!("tags/v{v}")).unwrap_or_else(|| "latest".into());
            let (release, authenticated) = release(&reference)?.context("找不到所选发行版。")?;
            select(&release, authenticated, alpha)?
        }
    };
    if !fetch { return Ok(package); }
    let dir = state.join("updates/android");
    private_directory(&dir)?;
    let version = package.info["version"].as_str().context("版本缺失")?;
    let path = dir.join(format!("{}.apk", &package.info["digest"].as_str().context("摘要缺失")?[7..]));
    if verify_archive(&package.asset, &path).is_err() {
        let temp = tempfile::Builder::new().prefix("fetch-").tempdir_in(&dir)?;
        let partial = temp.path().join("package.apk");
        download(version, &package.asset, &partial, package.authenticated)?;
        OpenOptions::new().write(true).open(&partial)?.sync_all()?;
        if path.exists() { fs::remove_file(&path)?; }
        fs::rename(partial, &path)?;
    }
    package.file = Some(path);
    Ok(package)
}

// The APK's own mtime participates in its ObjectRef version. Renew a separate
// lease on every issued reference, including a cache hit for an older release.
// Hold the same provider mutex for lease renewal and eviction.
fn lease(path:&Path)->Result<()> {
    fs::write(path.with_extension("lease"), b"")?;
    Ok(())
}

fn evict_old(current:&Path) {
    let Some(dir)=current.parent() else {return};
    let Ok(entries)=fs::read_dir(dir) else {return};
    for old in entries.flatten() {
        let path=old.path();
        if path==current || !path.extension().is_some_and(|e|e=="apk") {continue;}
        let lease=path.with_extension("lease");
        let metadata=match fs::metadata(&lease) {
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>old.metadata(),
            result=>result,
        };
        if metadata.and_then(|m|m.modified()).is_ok_and(|t|t.elapsed().unwrap_or_default()>Duration::from_secs(86400))
            && fs::remove_file(path).is_ok() {
            let _=fs::remove_file(lease);
        }
    }
}

impl Provider {
    pub(crate) fn query(&self, state: &Path, fetch: bool, alpha: Option<String>) -> Result<(Value, Option<PathBuf>)> {
        if let Some(v) = &alpha {
            ensure!(version_key(v)?[3] != u32::MAX, "请指定有效的 Alpha 版本。");
        }
        let mut job = self.0.lock().map_err(|_| anyhow::anyhow!("更新状态不可用。"))?;
        let waiting = || Ok((json!({"pending":true}), None));
        if let Some((at, result)) = job.completed.get(&alpha) {
            match result {
                Err(reason) if at.elapsed() < Duration::from_secs(12) => bail!("{reason}"),
                Ok(package) if at.elapsed() < Duration::from_secs(300) &&
                    (!fetch || package.file.as_ref().is_some_and(|f| f.is_file())) =>
                    {
                        if let Some(file)=&package.file {lease(file)?;}
                        return Ok((package.info.clone(), package.file.clone()));
                    }
                _ => {}
            }
        }
        if job.running { return waiting(); }
        let previous = job.completed.remove(&alpha).and_then(|(at, r)|
            if at.elapsed() < Duration::from_secs(300) { r.ok() } else { None });
        let owner = self.0.clone();
        let state = state.to_path_buf();
        thread::Builder::new().name("android-release".into()).spawn(move || {
            let value = prepare(&state, previous, fetch, alpha.as_deref()).map_err(|_| "电脑无法获取或校验 Android 发行包，请检查网络和发行版本。".to_string());
            if let Ok(mut job) = owner.lock() {
                if let Ok(package)=&value {
                    if let Some(path)=&package.file {evict_old(path);}
                }
                job.running = false;
                if job.completed.len() >= 8 {
                    if let Some(old) = job.completed.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                        job.completed.remove(&old);
                    }
                }
                job.completed.insert(alpha, (Instant::now(), value));
            }
        })?;
        job.running = true;
        waiting()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reissued_old_apk_survives_other_downloads_without_changing_its_version()->Result<()> {
        let temp=tempfile::tempdir()?;
        let folder=temp.path();
        let old=folder.join("one.apk");
        let next=folder.join("two.apk");
        fs::write(&old,b"one")?;
        fs::write(&next,b"two")?;
        let stale=std::time::SystemTime::now()-Duration::from_secs(2*86400);
        OpenOptions::new().write(true).open(&old)?.set_modified(stale)?;
        let prior=old.metadata()?.modified()?;
        let provider=Provider::default();
        let cached=Release{info:json!({}),asset:json!({}),authenticated:false,file:Some(old.clone())};
        provider.0.lock().unwrap().completed.insert(None,(Instant::now(),Ok(cached)));
        let (_,first)=provider.query(folder,true,None)?;
        evict_old(&next);
        assert_eq!(fs::read(first.unwrap())?,b"one");
        assert_eq!(old.metadata()?.modified()?,prior);
        OpenOptions::new().write(true).open(old.with_extension("lease"))?.set_modified(stale)?;
        evict_old(&next);
        assert!(!old.exists() && !old.with_extension("lease").exists());
        Ok(())
    }

    #[test]
    fn cached_apk_is_bound_to_size_and_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let digest = format!("{:x}", Sha256::digest(b"test"));
        let asset = json!({"name":"weviar-android-1.2.3-arm64-v8a.apk",
            "state":"uploaded","digest":format!("sha256:{digest}"),"size":4});
        let meta = json!({"tag_name":"v1.2.3","assets":[asset]});
        let cache = dir.path().join("updates/android");
        fs::create_dir_all(&cache)?;
        let file = cache.join(format!("{digest}.apk"));
        fs::write(&file, b"test")?;
        let pkg = prepare(dir.path(), Some(select(&meta, false, None)?), true, None)?;
        assert_eq!(pkg.file.as_ref(), Some(&file));
        fs::write(&file, b"bad!")?;
        assert!(verify_archive(&pkg.asset, &file).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the public stable Android release and Internet access"]
    fn download_latest_android_release_and_reuse_verified_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let package = prepare(dir.path(), None, true, None)?;
        let path = package.file.clone().context("missing APK")?;
        let modified = path.metadata()?.modified()?;
        let reused = prepare(dir.path(), Some(package), true, None)?;
        assert_eq!(path.metadata()?.modified()?, modified);
        verify_archive(&reused.asset, &path)?;
        println!("{}", reused.info);
        Ok(())
    }

    #[test]
    fn alpha_requires_an_exact_opt_in_and_separate_cache() -> Result<()> {
        let version = "1.2.1-alpha.5";
        let data = json!({"tag_name":format!("v{version}"),"draft":false,"prerelease":true,
            "assets":[{"name":format!("weviar-android-{version}-arm64-v8a.apk"),"size":4,
                "state":"uploaded","digest":format!("sha256:{}", "a".repeat(64))}]});
        assert!(select(&data,false,None).is_err());
        assert!(select(&data,false,Some("1.2.1-alpha.4")).is_err());
        let provider = Provider::default();
        let dir = tempfile::tempdir()?;
        for bad in ["1.2.1","../latest","1.2.1-alpha.0"] {
            assert!(provider.query(dir.path(),false,Some(bad.into())).is_err());
        }
        let key = Some(version.to_owned());
        let mut job = provider.0.lock().unwrap();
        job.completed.insert(key.clone(), (Instant::now(), Ok(select(&data,false,Some(version))?)));
        job.running = true;
        drop(job);
        assert_eq!(provider.query(dir.path(),false,None)?.0["pending"],true);
        assert_eq!(provider.query(dir.path(),false,key)?.0["version"],version);
        Ok(())
    }

    #[test]
    fn only_complete_official_stable_apk_can_be_selected() {
        let mut data = json!({"tag_name":"v1.2.3","draft":false,"prerelease":false,
            "assets":[{"name":"weviar-android-1.2.3-arm64-v8a.apk","size":4,"state":"uploaded",
                       "digest":format!("sha256:{}", "a".repeat(64))}]});
        assert_eq!(select(&data,false,None).unwrap().info["version"], "1.2.3");
        for field in ["draft", "prerelease"] {
            data[field] = json!(true);
            assert!(select(&data,false,None).is_err());
            data[field] = json!(false);
        }
        for (field, value) in [("name",json!("other.apk")), ("size",json!(0)),
                               ("state",json!("starter")), ("digest",json!("bad"))] {
            let mut invalid = data.clone();
            invalid["assets"][0][field] = value;
            assert!(select(&invalid,false,None).is_err());
        }
    }
}
