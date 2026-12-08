//! Local lsjson rows for the existing directory index and copy preflight.
use super::{batch, locations::Location, rclone};
use chrono::{DateTime, Local, SecondsFormat};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{self, BufWriter, Seek, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[derive(Debug)]
pub(super) enum ReadError {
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

pub(super) fn try_local<T>(
    loc: &Location,
    env: &rclone::Env,
    read: impl FnOnce(&Path) -> Result<T, ReadError>,
) -> anyhow::Result<Option<T>> {
    if loc.source != "local" || !rclone::pool_allowed(env) {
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

fn row(name: &str, info: &Metadata, directory_stat: bool) -> io::Result<Option<Value>> {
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
    Ok(Some(
        json!({"Name":name, "IsDir":info.is_dir(), "Size":size,
        "ModTime":time.to_rfc3339_opts(SecondsFormat::Nanos, false)}),
    ))
}

pub(super) fn stat(path: &Path) -> Result<Value, ReadError> {
    let changed = || ReadError::Reject(anyhow::anyhow!("来源项目已变化，请刷新后重新选择。"));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(changed)?;
    let info = fs::symlink_metadata(path).map_err(|err| path_error(path, err))?;
    row(name, &info, true)?.ok_or_else(changed)
}

pub(super) fn listing(path: &Path, budget: usize) -> Result<File, ReadError> {
    let entries = fs::read_dir(path).map_err(|err| path_error(path, err))?;
    list_names(
        path,
        entries.map(|item| item.map(|entry| entry.file_name())),
        budget,
    )
}

fn list_names(
    path: &Path,
    entries: impl Iterator<Item = io::Result<std::ffi::OsString>>,
    budget: usize,
) -> Result<File, ReadError> {
    let mut names = Vec::new();
    let mut bytes = 0usize;
    for item in entries {
        let Ok(name) = item?.into_string() else {
            continue;
        };
        bytes += name.capacity() + std::mem::size_of::<String>();
        if bytes > budget {
            // Rclone can spool a larger listing for the existing streaming pager.
            return Err(
                io::Error::new(io::ErrorKind::FileTooLarge, "本机目录名称超过内存预算").into(),
            );
        }
        names.push(name);
    }
    names.sort_unstable();
    let mut file = tempfile::tempfile()?;
    {
        let mut writer = BufWriter::new(&mut file);
        for name in names {
            let Ok(info) = fs::symlink_metadata(path.join(&name)) else {
                continue;
            };
            let Ok(Some(item)) = row(&name, &info, false) else {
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
        let interrupted = [Ok("file".into()), Err(io::ErrorKind::Interrupted.into())];
        assert!(select(None, || list_names(
            temp.path(),
            interrupted.into_iter(),
            usize::MAX
        ))?
        .is_none());
        // A directory too large to sort in memory can still use Rclone's streaming pager.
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
