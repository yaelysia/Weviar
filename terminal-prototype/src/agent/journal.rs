//! Advance durable JSONL offsets only through complete records. Borrow the
//! stable OS file handle opened by the caller, including on file replacement.
use serde::Deserialize;
#[cfg(test)]
use serde_json::{json, Value};
use std::borrow::Cow;
use std::ffi::{c_char, CString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::panic::{catch_unwind, AssertUnwindSafe};

#[derive(Deserialize)]
struct Header<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    session_id: Option<Cow<'a, str>>,
}

pub struct Journal {
    input: BufReader<File>,
    offset: u64,
    end: u64,
    done: bool,
    session: Option<String>,
    buffer: Vec<u8>,
}
impl Journal {
    pub fn new(mut file: File, offset: u64, end: u64) -> io::Result<Self> {
        file.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            input: BufReader::new(file),
            offset,
            end,
            done: false,
            session: None,
            buffer: Vec::new(),
        })
    }
    fn activity_page(&mut self) -> io::Result<Vec<u8>> {
        let start = self.offset;
        let mut rows = Vec::new();
        rows.extend(b"{\"events\":[");
        let mut count = 0;
        while !self.done && self.offset < self.end {
            self.buffer.clear();
            let n = self.input.read_until(b'\n', &mut self.buffer)?;
            if n == 0 || !self.buffer.ends_with(b"\n") {
                self.done = true;
                break;
            }
            let at = self.offset;
            self.offset += n as u64;
            if let Ok(header) = serde_json::from_slice::<Header>(&self.buffer) {
                if let Some(id) = header.session_id.filter(|v| !v.is_empty()) {
                    if self.session.as_deref() != Some(&id) {
                        self.session = Some(id.into_owned());
                    }
                }
                if matches!(
                    header.kind.as_deref(),
                    Some("assistant" | "user" | "system" | "tool_progress" | "control_response")
                ) {
                    if count != 0 {
                        rows.push(b',');
                    }
                    count += 1;
                    rows.push(b'[');
                    serde_json::to_writer(&mut rows, &at)?;
                    rows.push(b',');
                    serde_json::to_writer(&mut rows, &self.session)?;
                    rows.push(b',');
                    rows.extend(&self.buffer[..n - 1]);
                    rows.push(b']');
                }
            }
            if count >= 128 || self.offset - start >= 1_048_576 {
                break;
            }
        }
        rows.extend(
            format!(
                "],\"offset\":{},\"done\":{}}}",
                self.offset,
                self.done || self.offset >= self.end
            )
            .as_bytes(),
        );
        Ok(rows)
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_journal_open(raw: usize, offset: u64, end: u64) -> *mut Journal {
    catch_unwind(|| {
        #[cfg(unix)]
        let file = {
            use std::os::fd::BorrowedFd;
            BorrowedFd::borrow_raw(raw as i32)
                .try_clone_to_owned()
                .map(File::from)
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::io::BorrowedHandle;
            BorrowedHandle::borrow_raw(raw as *mut _)
                .try_clone_to_owned()
                .map(File::from)
        };
        file.and_then(|f| Journal::new(f, offset, end))
            .ok()
            .map(|c| Box::into_raw(Box::new(c)))
            .unwrap_or(std::ptr::null_mut())
    })
    .unwrap_or(std::ptr::null_mut())
}
#[no_mangle]
pub unsafe extern "C" fn wevia_journal_activity(cursor: &mut Journal) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        cursor
            .activity_page()
            .ok()
            .and_then(|s| CString::new(s).ok())
            .map(CString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    }))
    .unwrap_or(std::ptr::null_mut())
}
#[no_mangle]
pub unsafe extern "C" fn wevia_journal_drop(cursor: *mut Journal) {
    if !cursor.is_null() {
        drop(Box::from_raw(cursor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn skips_delta_but_preserves_session_and_incomplete_cursor() {
        let mut f = tempfile::tempfile().unwrap();
        let skipped = b"{\"type\":\"stream_event\",\"session_id\":\"fixture\"}\nmalformed\n";
        f.write_all(skipped).unwrap();
        let row = b"{\"type\":\"tool_progress\",\"tool_use_id\":\"one\"}\n";
        f.write_all(row).unwrap();
        f.write_all(b"{\"type\":").unwrap();
        let end = f.metadata().unwrap().len();
        let mut cursor = Journal::new(f, 0, end).unwrap();
        let page: Value = serde_json::from_slice(&cursor.activity_page().unwrap()).unwrap();
        assert_eq!(page["offset"], (skipped.len() + row.len()) as u64);
        assert_eq!(page["done"], true);
        assert_eq!(
            page["events"],
            json!([[skipped.len(),"fixture",{"type":"tool_progress","tool_use_id":"one"}]])
        );
    }
}
