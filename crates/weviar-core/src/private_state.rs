//! Private native identity, membership and receipt files. The existing
//! format is preserved, including create-only publication of node identity.
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{fs, io::{BufWriter, Read, Write}, path::Path};

pub(crate) fn read<T: DeserializeOwned>(path: &Path, limit: usize, error: &str) -> Result<Option<T>> {
    let size = match fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(size <= limit as u64, "{error}");
    let mut bytes = Vec::with_capacity(size as usize);
    fs::File::open(path)?.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "{error}");
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(crate) fn persist(path: &Path, value: &impl Serialize, create: bool) -> Result<()> {
    let parent = path.parent().context("状态目录无效。")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        file.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let mut writer = BufWriter::new(file.as_file_mut());
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    drop(writer);
    file.as_file().sync_all()?;
    if create { file.persist_noclobber(path)?; } else { file.persist(path)?; }
    // Android/Linux must persist the rename too before acknowledging an
    // identity or signed roster update.
    #[cfg(unix)] fs::File::open(parent)?.sync_all()?;
    Ok(())
}
