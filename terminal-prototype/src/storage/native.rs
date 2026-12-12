//! Local lsjson rows for the existing directory index and copy preflight.
use super::{batch, listing, locations::Location, rclone};
use anyhow::Context;
use chrono::{DateTime, Local, SecondsFormat};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, BufWriter, Seek, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[derive(Debug)]
pub(super) enum ReadError {
    UseRclone,
    Reject(anyhow::Error),
    Fallback(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Fallback(error)
    }
}

fn path_error(path: &Path, error: io::Error) -> ReadError {
    match error.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::PermissionDenied => ReadError::Reject(anyhow::anyhow!(
            "无法访问本机路径 {}：{error}",
            path.display()
        )),
        _ => error.into(),
    }
}

pub(super) fn default_local_options(env: &rclone::Env) -> bool {
    let local_option = |key: &str| key.to_ascii_uppercase().starts_with("RCLONE_CONFIG_LOCAL_");
    rclone::pool_allowed(env)
        && !env.keys().any(|key| local_option(key))
        && !std::env::vars_os().any(|(key, _)| local_option(&key.to_string_lossy()))
}

pub(super) fn standard_local(exe: &Path, env: &rclone::Env) -> bool {
    default_local_options(env) && super::path_names::default_local_config(exe)
}

pub(super) fn local_without_rclone(env: &rclone::Env) -> bool {
    // Bare paths also inherit [local] options from Rclone's config. Without
    // the executable we cannot decode a nonempty (possibly encrypted) config.
    default_local_options(env) && rclone::no_config_without_program(env)
}

fn try_local<T>(
    loc: &Location,
    standard: bool,
    read: impl FnOnce(&Path) -> Result<T, ReadError>,
) -> anyhow::Result<Option<T>> {
    if !standard {
        return Ok(None);
    }
    select(std::env::var_os("WEVIA_LOCAL_LISTING").as_deref(), || {
        read(Path::new(&loc.path))
    })
}

fn select<T>(
    mode: Option<&std::ffi::OsStr>,
    read: impl FnOnce() -> Result<T, ReadError>,
) -> anyhow::Result<Option<T>> {
    if mode == Some("rclone".as_ref()) {
        return Ok(None);
    }
    match read() {
        Ok(value) => Ok(Some(value)),
        Err(ReadError::UseRclone) => Ok(None),
        Err(ReadError::Reject(error)) => Err(error),
        Err(ReadError::Fallback(error)) => {
            static WARNED: OnceLock<Mutex<HashSet<io::ErrorKind>>> = OnceLock::new();
            if WARNED
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(error.kind())
            {
                eprintln!("本机读取失败，回退到 Rclone：{error}");
            }
            Ok(None)
        }
    }
}

// Rclone's Standard display encoding differs from its local backend encoding.
// Let Rclone translate exceptional names, including its quote and control pictures.
fn plain_name(name: &str) -> bool {
    if name
        .chars()
        .any(|c| c.is_ascii_control() || matches!(c, '‛' | '␀'..='␡' | '／' | '．'))
    {
        return false;
    }
    #[cfg(windows)]
    if name.ends_with([' ', '.'])
        || name.contains([
            '<', '>', ':', '"', '|', '?', '*', '＜', '＞', '：', '＂', '＼', '｜', '？', '＊',
        ])
    {
        return false;
    }
    true
}

pub(super) fn plain_local_path(path: &Path) -> bool {
    path.components().all(|part| match part {
        std::path::Component::Normal(name) => name.to_str().is_some_and(plain_name),
        _ => true,
    })
}

// JSON replaces malformed bytes with U+FFFD, making such names
// indistinguishable from a real replacement character. lsf preserves the
// original bytes. Its default name encoding escapes tabs and newlines.
fn backend_listing(exe: &Path, env: &rclone::Env, path: &str) -> anyhow::Result<File> {
    let flags = ["--no-mimetype", "--max-depth=1"];
    let mut listing = rclone::query(exe, env, "lsjson", &[path], &flags)?;
    // Most fallbacks, including very large directories, need just this one
    // Rclone read. Inspect raw names only if JSON could have replaced a byte.
    let mut replaced = false;
    for line in BufReader::new(&listing).lines() {
        let line = line?;
        if line.contains('�') || line.contains("\\ufffd") || line.contains("\\uFFFD") {
            replaced = true;
            break;
        }
    }
    listing.rewind()?;
    if !replaced {
        return Ok(listing);
    }
    let names = rclone::query(
        exe,
        env,
        "lsf",
        &[path],
        &["--format=p", "--dir-slash=true", "--max-depth=1"],
    )?;
    let mut allowed = tempfile::NamedTempFile::new()?;
    let mut invalid = false;
    {
        let mut writer = BufWriter::new(allowed.as_file_mut());
        for line in BufReader::new(names).split(b'\n') {
            let line = line?;
            if std::str::from_utf8(&line).is_err() {
                invalid = true;
                continue;
            }
            writer.write_all(&line)?;
            if line.ends_with(b"/") {
                // --files-from includes directory ancestors of its file entries.
                // With max-depth=1 this also keeps an empty directory.
                writer.write_all(b"child")?;
            }
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
    }
    if invalid {
        let path_arg = allowed.path().to_str().context("临时筛选文件路径无效。")?;
        rclone::query(
            exe,
            env,
            "lsjson",
            &[path],
            &[flags[0], flags[1], "--files-from-raw", path_arg],
        )
    } else {
        Ok(listing)
    }
}

pub(super) fn local_listing(
    loc: &Location,
    env: &rclone::Env,
    exe: &Path,
    budget: usize,
    standard: bool,
) -> anyhow::Result<Option<File>> {
    let mut attempted = false;
    let result = try_local(loc, standard, |path| {
        attempted = true;
        listing(path, budget)
    })?;
    if attempted && result.is_none() {
        return backend_listing(exe, env, &loc.argument).map(Some);
    }
    Ok(result)
}

const UNADDRESSABLE: &str = "Rclone 无法按此名称读取项目，请在本机重命名。";

pub(super) fn mark_unaddressable(
    loc: &Location,
    env: &rclone::Env,
    exe: &Path,
    rows: &mut [Value],
    standard: bool,
) -> anyhow::Result<()> {
    if !standard || std::env::var_os("WEVIA_LOCAL_LISTING").as_deref() == Some("rclone".as_ref()) {
        return Ok(());
    }
    let mut files = Vec::new();
    for (i, row) in rows.iter_mut().enumerate() {
        if !row["path_error"].is_null() {
            continue;
        }
        let name = row["name"].as_str().unwrap_or_default();
        // A Windows prefix or separator in a display name cannot identify a
        // single child through the OS path used by locations::join.
        if Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name) {
            row["path_error"] = json!(UNADDRESSABLE);
            continue;
        }
        // A bare Rclone quoting character stored on disk is not necessarily a
        // canonical local name. Rclone can list it but fail to open it by name.
        if !name.contains("‛‛") && !(cfg!(windows) && name.ends_with([' ', '.'])) {
            continue;
        }
        if row["directory"] == true {
            let path = row["path"].as_str().unwrap_or_default();
            if backend_stat(exe, env, path).is_none_or(|actual| actual["IsDir"] != true) {
                row["path_error"] = json!(UNADDRESSABLE);
            }
        } else {
            files.push(i);
        }
    }
    if !files.is_empty() {
        // Direct lookup, batched for all suspect files on this page. A
        // directory scan would simply repeat the unreachable display name.
        let mut names = tempfile::NamedTempFile::new()?;
        for &i in &files {
            writeln!(names, "{}", rows[i]["name"].as_str().unwrap())?;
        }
        let list = names.path().to_str().context("临时筛选文件路径无效。")?;
        let found = rclone::query(
            exe,
            env,
            "lsf",
            &[&loc.argument],
            &[
                "--no-traverse",
                "--files-from-raw",
                list,
                "--files-only",
                "--format=p",
                "--max-depth=1",
            ],
        )?;
        let available = BufReader::new(found)
            .lines()
            .collect::<io::Result<HashSet<_>>>()?;
        for i in files {
            if !available.contains(rows[i]["name"].as_str().unwrap()) {
                rows[i]["path_error"] = json!(UNADDRESSABLE);
            }
        }
    }
    Ok(())
}

fn backend_stat(exe: &Path, env: &rclone::Env, path: &str) -> Option<Value> {
    let row = rclone::query(exe, env, "lsjson", &[path], &["--stat", "--no-mimetype"]).ok()?;
    serde_json::from_reader(row).ok()
}

pub(super) fn source_stat(
    loc: &Location,
    env: &rclone::Env,
    exe: &Path,
) -> anyhow::Result<Option<Value>> {
    let standard = loc.source == "local" && standard_local(exe, env);
    try_local(loc, standard, |path| {
        if plain_local_path(path) {
            return stat(path);
        }
        // A direct Rclone --stat follows directory links named as the root. A
        // parent listing uses Rclone's actual name translation and skips links.
        let rows = backend_listing(exe, env, &loc.parent).map_err(ReadError::Reject)?;
        for row in listing::read_entries(BufReader::new(rows)) {
            let row = row.map_err(|e| ReadError::Reject(e.into()))?;
            if row.name == loc.name && !row.ambiguous {
                let actual = backend_stat(exe, env, &loc.argument)
                    .filter(|v| {
                        v["IsDir"] == row.directory
                            && (row.directory || v["Size"] == row.size)
                            && v["ModTime"].as_str() == row.modified.as_deref()
                    })
                    .ok_or_else(|| ReadError::Reject(anyhow::anyhow!(UNADDRESSABLE)))?;
                return Ok(actual);
            }
        }
        Err(ReadError::Reject(anyhow::anyhow!(
            "来源项目已变化，请刷新后重新选择。"
        )))
    })
}

#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LocalRow<'a> {
    name: &'a str,
    is_dir: bool,
    size: i64,
    mod_time: String,
}

fn row<'a>(name: &'a str, info: &Metadata, directory_stat: bool) -> io::Result<Option<LocalRow<'a>>> {
    if info.is_symlink()
        || (info.is_dir() && !batch::ordinary(info))
        || !(info.is_file() || info.is_dir())
    {
        return Ok(None);
    }
    let time: DateTime<Local> = info.modified()?.into();
    // Rclone's local listing reports the filesystem entry size for directories.
    // Only its synthetic --stat root reports -1.
    let size = if directory_stat && info.is_dir() {
        -1
    } else {
        info.len() as i64
    };
    Ok(Some(LocalRow {
        name,
        is_dir: info.is_dir(),
        size,
        mod_time: time.to_rfc3339_opts(SecondsFormat::Nanos, false),
    }))
}

pub(super) fn stat(path: &Path) -> Result<Value, ReadError> {
    let changed = || ReadError::Reject(anyhow::anyhow!("来源项目已变化，请刷新后重新选择。"));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(changed)?;
    let info = fs::symlink_metadata(path).map_err(|err| path_error(path, err))?;
    let item = row(name, &info, true)?.ok_or_else(changed)?;
    Ok(serde_json::to_value(item).map_err(io::Error::from)?)
}

pub(super) fn listing(path: &Path, budget: usize) -> Result<File, ReadError> {
    if !plain_local_path(path) {
        return Err(ReadError::UseRclone);
    }
    let entries = fs::read_dir(path).map_err(|err| path_error(path, err))?;
    // DirEntry already carries the file metadata on Windows. The directory
    // index handles all user-visible sorting, including folded names.
    list_entries(entries.map(|item| item.map(|e| (e.file_name(), e.metadata()))), budget)
}

fn list_entries(
    entries: impl Iterator<Item = io::Result<(std::ffi::OsString, io::Result<Metadata>)>>,
    budget: usize,
) -> Result<File, ReadError> {
    let mut file = tempfile::tempfile()?;
    {
        let mut writer = BufWriter::new(&mut file);
        let mut bytes = 0usize;
        for item in entries {
            let (name, metadata) = item?;
            let Ok(name) = name.into_string() else { continue };
            bytes = bytes.saturating_add(name.len() + std::mem::size_of::<String>());
            if bytes > budget || !plain_name(&name) {
                return Err(ReadError::UseRclone);
            }
            let info = match metadata {
                Ok(info) => info,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e.into()),
            };
            let Some(item) = row(&name, &info, false)? else {
                continue;
            };
            serde_json::to_writer(&mut writer, &item).map_err(io::Error::from)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
    }
    file.rewind()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forced_rclone_skips_native_reads() {
        let output = select::<()>(Some("rclone".as_ref()), || panic!("native read")).unwrap();
        assert!(output.is_none());
    }

    #[test]
    fn native_listing_preserves_stat_fields_and_directory_first_order() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("A-测试.txt");
        fs::write(&file, "abc")?;
        fs::create_dir(temp.path().join("z"))?;
        let stat = stat(&file).unwrap();
        let data = listing(temp.path(), usize::MAX).unwrap();
        let index = listing::Index::load(BufReader::new(data), usize::MAX, |_| true)?.unwrap();
        let view = index.view("", listing::Column::Name, false)?;
        let page = view.rows(&index, None, 0, 2)?;
        let rows = page.references();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].directory && rows[0].name == "z");
        assert_eq!(rows[1].name, "A-测试.txt");
        assert_eq!(rows[1].size, 3);
        assert_eq!(rows[1].modified.as_deref(), stat["ModTime"].as_str());
        assert_eq!(serde_json::to_value(&page)?, serde_json::to_value(view.page(&index, None, 0, 2)?)?);
        Ok(())
    }

    #[test]
    fn root_errors_are_reported_and_interrupted_listings_fall_back() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("file");
        assert!(select(None, || listing(&path, usize::MAX)).is_err());
        File::create(&path)?;
        assert!(select(None, || listing(&path, usize::MAX)).is_err());
        assert!(select::<()>(None, || Err(path_error(
            &path,
            io::ErrorKind::PermissionDenied.into()
        )))
        .is_err());
        let interrupted = [Ok(("file".into(), fs::symlink_metadata(&path))), Err(io::ErrorKind::Interrupted.into())];
        assert!(select(None, || list_entries(
            interrupted.into_iter(),
            usize::MAX
        ))?
        .is_none());
        // The opened directory can be replaced by a file during the scan.
        // Its children then fail with ENOTDIR; publishing an empty view is wrong.
        #[cfg(unix)]
        assert!(select(None, || list_entries(
            [Ok(("child".into(), fs::symlink_metadata(path.join("child"))))].into_iter(),
            usize::MAX
        ))?
        .is_none());
        // Over-budget native scans still fall back to Rclone's streaming pager.
        assert!(select(None, || listing(temp.path(), 1))?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_names_and_links_cannot_be_selected() -> anyhow::Result<()> {
        use std::ffi::OsString;
        use std::io::{BufRead, BufReader};
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let invalid = temp.path().join(OsString::from_vec(vec![0xff]));
        let link = temp.path().join("link");
        // APFS rejects malformed names at creation. Linux filesystems may store
        // the same raw bytes, in which case the real listing must skip them.
        match File::create(&invalid) {
            Ok(_) => (),
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => (),
            Err(e) => return Err(e.into()),
        }
        symlink(temp.path(), &link)?;
        assert!(matches!(stat(&invalid), Err(ReadError::Reject(_))));
        assert!(matches!(stat(&link), Err(ReadError::Reject(_))));
        let file = select(None, || listing(temp.path(), usize::MAX))?.unwrap();
        assert_eq!(BufReader::new(file).lines().count(), 0);
        Ok(())
    }
}
