//! Existing task directory format shared by the dashboard and Rust workers.
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::{fs, io};

pub fn read(path: &Path) -> io::Result<Value> {
    read_file(File::open(path)?)
}

pub(super) fn read_file(file: File) -> io::Result<Value> {
    use io::BufRead;
    let mut input = io::BufReader::new(file);
    if input.fill_buf()?.starts_with(&[0xef, 0xbb, 0xbf]) {
        input.consume(3);
    }
    serde_json::from_reader(input).map_err(io::Error::other)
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
