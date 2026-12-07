//! Existing task directory format shared by the dashboard and Rust workers.
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::{fs, io};

pub fn read(path: &Path) -> io::Result<Value> {
    serde_json::from_reader(io::BufReader::new(File::open(path)?)).map_err(io::Error::other)
}

pub fn save(path: &Path, value: &Value) -> io::Result<()> {
    crate::node::write_json(path, value).map_err(io::Error::other)
}

pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn lock(path: &Path, blocking: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    if blocking {
        file.lock()?;
    } else {
        file.try_lock()?;
    }
    Ok(file)
}
