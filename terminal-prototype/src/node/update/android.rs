//! Only the official stable ARM64 asset can enter this cache. The phone
//! pulls its versioned ObjectRef over the ordinary authenticated data stream.
use super::*;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(crate) struct Provider(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    running: bool,
    completed: Option<(Instant, Result<Release, String>)>,
}

struct Release {
    info: Value,
    asset: Value,
    authenticated: bool,
    file: Option<PathBuf>,
}

fn select(data: &Value, authenticated: bool) -> Result<Release> {
    let version = release_version(data, None)?;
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

fn prepare(state: &Path, previous: Option<Release>, fetch: bool) -> Result<Release> {
    let mut package = match previous {
        Some(p) => p,
        None => {
            let (release, authenticated) = release("latest")?.context("没有正式发行版。")?;
            select(&release, authenticated)?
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
    // Never evict a file that another phone could still be downloading.
    for old in fs::read_dir(&dir)?.flatten() {
        if old.path() != path && old.path().extension().is_some_and(|e| e == "apk")
            && old.metadata()?.modified()?.elapsed().unwrap_or_default() > Duration::from_secs(86400) {
            let _ = fs::remove_file(old.path());
        }
    }
    package.file = Some(path);
    Ok(package)
}

impl Provider {
    pub(crate) fn query(&self, state: &Path, fetch: bool) -> Result<(Value, Option<PathBuf>)> {
        let mut job = self.0.lock().map_err(|_| anyhow::anyhow!("更新状态不可用。"))?;
        let waiting = || Ok((json!({"pending":true}), None));
        if job.running { return waiting(); }
        if let Some((at, result)) = &job.completed {
            match result {
                Err(reason) if at.elapsed() < Duration::from_secs(12) => bail!("{reason}"),
                Ok(package) if at.elapsed() < Duration::from_secs(300) &&
                    (!fetch || package.file.as_ref().is_some_and(|f| f.is_file())) =>
                    return Ok((package.info.clone(), package.file.clone())),
                _ => {}
            }
        }
        let previous = job.completed.take().and_then(|(at, r)|
            if at.elapsed() < Duration::from_secs(300) { r.ok() } else { None });
        let owner = self.0.clone();
        let state = state.to_path_buf();
        thread::Builder::new().name("android-release".into()).spawn(move || {
            let value = prepare(&state, previous, fetch).map_err(|_| "电脑无法获取或校验 Android 正式包，请检查网络和发行版本。".to_string());
            if let Ok(mut job) = owner.lock() {
                job.running = false;
                job.completed = Some((Instant::now(), value));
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
        let pkg = prepare(dir.path(), Some(select(&meta, false)?), true)?;
        assert_eq!(pkg.file.as_ref(), Some(&file));
        fs::write(&file, b"bad!")?;
        assert!(verify_archive(&pkg.asset, &file).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the public stable Android release and Internet access"]
    fn download_latest_android_release_and_reuse_verified_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let package = prepare(dir.path(), None, true)?;
        let path = package.file.clone().context("missing APK")?;
        let modified = path.metadata()?.modified()?;
        let reused = prepare(dir.path(), Some(package), true)?;
        assert_eq!(path.metadata()?.modified()?, modified);
        verify_archive(&reused.asset, &path)?;
        println!("{}", reused.info);
        Ok(())
    }

    #[test]
    fn only_complete_official_stable_apk_can_be_selected() {
        let mut data = json!({"tag_name":"v1.2.3","draft":false,"prerelease":false,
            "assets":[{"name":"weviar-android-1.2.3-arm64-v8a.apk","size":4,"state":"uploaded",
                       "digest":format!("sha256:{}", "a".repeat(64))}]});
        assert_eq!(select(&data,false).unwrap().info["version"], "1.2.3");
        for field in ["draft", "prerelease"] {
            data[field] = json!(true);
            assert!(select(&data,false).is_err());
            data[field] = json!(false);
        }
        for (field, value) in [("name",json!("other.apk")), ("size",json!(0)),
                               ("state",json!("starter")), ("digest",json!("bad"))] {
            let mut invalid = data.clone();
            invalid["assets"][0][field] = value;
            assert!(select(&invalid,false).is_err());
        }
    }
}
