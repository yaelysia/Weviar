//! Compact, reusable indexes over Rclone's depth-one lsjson stream.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::io::{self, BufRead};
use std::mem::size_of;
use std::sync::OnceLock;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RcloneEntry {
    name: String,
    is_dir: bool,
    size: i64,
    mod_time: Option<String>,
    #[serde(rename = "ID")]
    id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Entry {
    pub name: String,
    pub folded: String,
    pub directory: bool,
    pub extension: String,
    pub size: i64,
    pub modified: Option<String>,
    pub object_id: String,
    pub ambiguous: bool,
    #[serde(skip)]
    pub(super) modified_key: OnceLock<Option<Box<str>>>,
}

impl Entry {
    pub(super) fn modification_key(&self) -> Option<&str> {
        let Some(stamp) = &self.modified else {
            return Some("");
        };
        self.modified_key
            .get_or_init(|| {
                DateTime::parse_from_rfc3339(stamp).ok().map(|d| {
                    d.with_timezone(&Utc)
                        .format("%Y-%m-%dT%H:%M:%S%9f")
                        .to_string()
                        .into_boxed_str()
                })
            })
            .as_deref()
    }
}

fn folded(value: &str) -> String {
    caseless::default_case_fold_str(value)
}

fn entry(row: RcloneEntry) -> Option<Entry> {
    let name = row.name;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.bytes().any(|b| b < 32)
    {
        return None;
    }
    // posixpath.splitext skips a run of leading dots before the first stem.
    let extension = name
        .rsplit_once('.')
        .filter(|(stem, _)| !row.is_dir && !stem.trim_start_matches('.').is_empty())
        .map(|(_, ext)| folded(ext))
        .unwrap_or_default();
    let modified = row
        .mod_time
        .filter(|s| !s.is_empty() && !s.starts_with("0001-01-01"));
    Some(Entry {
        folded: folded(&name),
        name,
        directory: row.is_dir,
        extension,
        size: row.size,
        modified,
        modified_key: OnceLock::new(),
        object_id: row.id.unwrap_or_default(),
        ambiguous: false,
    })
}

pub(super) fn read_entries(mut reader: impl BufRead) -> impl Iterator<Item = io::Result<Entry>> {
    let mut line = String::new();
    let mut pending: Option<Entry> = None;
    std::iter::from_fn(move || loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return pending.take().map(Ok),
            Err(error) => return Some(Err(error)),
            Ok(_) => {}
        }
        let raw = line.trim();
        if matches!(raw, "" | "[" | "]" | "[]") {
            continue;
        }
        let row = match serde_json::from_str::<RcloneEntry>(raw.trim_end_matches(',')) {
            Ok(row) => row,
            Err(error) => return Some(Err(error.into())),
        };
        let Some(mut row) = entry(row) else { continue };
        let mut previous = pending.take();
        if let Some(prev) = &mut previous {
            if prev.name == row.name {
                prev.ambiguous = true;
                row.ambiguous = true;
            }
        }
        pending = Some(row);
        if let Some(prev) = previous {
            return Some(Ok(prev));
        }
    })
}

pub struct MemoryIndex {
    entries: Vec<Entry>,
}

impl MemoryIndex {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Charge retained capacities and space for both cached sorted views.
    /// An unavailable reservation drops the partial index and allows streaming.
    pub fn load(
        reader: impl BufRead,
        budget: usize,
        mut reserve: impl FnMut(usize) -> bool,
    ) -> io::Result<Option<Self>> {
        let mut rows: Vec<Entry> = Vec::new();
        let mut charge = 1024usize;
        let mut reserved = 0;
        for row in read_entries(reader) {
            let row = row?;
            charge += row.name.capacity()
                + row.folded.capacity()
                + row.extension.capacity()
                + row.object_id.capacity()
                + row.modified.as_ref().map_or(0, String::capacity)
                + if row.modified.is_some() { 32 } else { 0 }
                + 2 * size_of::<usize>();
            if rows.len() == rows.capacity() {
                // Grow in blocks so small directories don't reserve the largest
                // cache line and a very large scan doesn't repeatedly copy rows.
                let grow = rows.capacity().clamp(8, 2048);
                if charge + grow * size_of::<Entry>() > budget {
                    return Ok(None);
                }
                let old = rows.capacity();
                rows.reserve_exact(grow);
                charge += (rows.capacity() - old) * size_of::<Entry>();
            }
            if charge > budget {
                return Ok(None);
            }
            if charge - reserved >= 256 * 1024 {
                if !reserve(charge - reserved) {
                    return Ok(None);
                }
                reserved = charge;
            }
            rows.push(row);
        }
        if charge > budget || !reserve(charge - reserved) {
            return Ok(None);
        }
        Ok(Some(Self { entries: rows }))
    }

    pub fn view(&self, query: &str, column: Column, descending: bool) -> io::Result<MemoryView> {
        let mut rows: Vec<usize> = if query.is_empty() {
            (0..self.len()).collect()
        } else {
            self.entries.iter().enumerate()
                .filter_map(|(i, e)| e.folded.contains(query).then_some(i))
                .collect()
        };
        if column == Column::Modified
            && rows
                .iter()
                .any(|&i| self.entries[i].modification_key().is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid modification timestamp",
            ));
        }
        rows.sort_unstable_by(|&a, &b| {
            let (x, y) = (&self.entries[a], &self.entries[b]);
            column.compare(x, y, descending).then(a.cmp(&b))
        });
        Ok(MemoryView {
            rows,
            column,
            descending,
        })
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Column {
    Name,
    Type,
    Size,
    Modified,
}

impl Column {
    pub(super) fn text(self, entry: &Entry) -> &str {
        match self {
            Self::Modified => entry.modification_key().unwrap_or(""),
            Self::Type => &entry.extension,
            _ => &entry.folded,
        }
    }

    fn compare(self, x: &Entry, y: &Entry, descending: bool) -> Ordering {
        if x.directory != y.directory {
            return y.directory.cmp(&x.directory);
        }
        let order = match self {
            Self::Size => x.size.cmp(&y.size),
            Self::Name => Ordering::Equal,
            _ => self.text(x).cmp(self.text(y)),
        }
        .then_with(|| x.folded.cmp(&y.folded))
        .then_with(|| x.name.cmp(&y.name))
        .then_with(|| x.object_id.cmp(&y.object_id));
        if descending { order.reverse() } else { order }
    }

    pub(super) fn compare_boundary(self, e: &Entry, key: &Boundary, descending: bool) -> Ordering {
        let order = match self {
            Self::Size => {
                if let Some(n) = key.value.as_i64() {
                    e.size.cmp(&n)
                } else if key.value.as_f64().is_some_and(|v| v.is_sign_negative()) {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            _ => self.text(e).cmp(key.value.as_str().unwrap_or("")),
        }
        .then_with(|| e.folded.cmp(&key.folded))
        .then_with(|| e.name.cmp(&key.name))
        .then_with(|| {
            key.id
                .as_ref()
                .map_or(Ordering::Equal, |id| e.object_id.cmp(id))
        });
        key.directory
            .cmp(&e.directory)
            .then(if descending { order.reverse() } else { order })
    }
}

pub struct MemoryView {
    rows: Vec<usize>,
    column: Column,
    descending: bool,
}

#[derive(Deserialize)]
pub struct Boundary {
    pub directory: bool,
    pub value: Value,
    pub folded: String,
    pub name: String,
    pub id: Option<String>,
}

impl MemoryView {
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn page<'a>(
        &self,
        index: &'a MemoryIndex,
        after: Option<&Boundary>,
        consumed: usize,
        limit: usize,
    ) -> Vec<&'a Entry> {
        let start = after.map_or(0, |key| {
            let compare = |&i: &usize| {
                self.column
                    .compare_boundary(&index.entries[i], key, self.descending)
            };
            let end = self
                .rows
                .partition_point(|i| compare(i) != Ordering::Greater);
            if consumed == 0 {
                return end;
            }
            self.rows
                .partition_point(|i| compare(i) == Ordering::Less)
                .saturating_add(consumed)
                .min(end)
        });
        self.rows[start..]
            .iter()
            .take(limit)
            .map(|&i| &index.entries[i])
            .collect()
    }
}

#[derive(Serialize)]
pub struct Page {
    pub total: usize,
    pub matched: usize,
    pub entries: Vec<Entry>,
}

/// Count a complete uncacheable directory and hold at most two pages of
/// candidates. Sequence numbers preserve provider order for equal, ID-less keys.
pub fn stream_page(
    reader: impl BufRead,
    query: &str,
    column: Column,
    descending: bool,
    after: Option<&Boundary>,
    consumed: usize,
    limit: usize,
) -> io::Result<Page> {
    stream_entries(read_entries(reader),query,column,descending,after,consumed,limit)
}

pub(super) fn stream_entries(
    entries: impl IntoIterator<Item=io::Result<Entry>>, query: &str, column: Column, descending: bool,
    after: Option<&Boundary>, consumed: usize, limit: usize,
) -> io::Result<Page> {
    let mut candidates = Vec::new();
    let (mut total, mut matched, mut equal) = (0, 0, 0);
    let compare = |(i, a): &(usize, Entry), (j, b): &(usize, Entry)| {
        column.compare(a, b, descending).then(i.cmp(j))
    };
    for item in entries {
        let item = item?;
        total += 1;
        if !item.folded.contains(query) {
            continue;
        }
        matched += 1;
        if column == Column::Modified && item.modification_key().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid modification timestamp",
            ));
        }
        if let Some(key) = after {
            match column.compare_boundary(&item, key, descending) {
                Ordering::Less => continue,
                Ordering::Equal => {
                    equal += 1;
                    if consumed == 0 || equal <= consumed {
                        continue;
                    }
                }
                Ordering::Greater => {}
            }
        }
        if limit == 0 {
            continue;
        }
        candidates.push((total, item));
        if candidates.len() >= limit.saturating_mul(2) {
            candidates.select_nth_unstable_by(limit, compare);
            candidates.truncate(limit);
        }
    }
    candidates.sort_unstable_by(compare);
    let entries = candidates
        .into_iter()
        .take(limit)
        .map(|(_, entry)| entry)
        .collect();
    Ok(Page {
        total,
        matched,
        entries,
    })
}


/// The opaque C handle retains its ABI while either backend owns its storage.
pub enum Index { Memory(MemoryIndex), Disk(super::disk_listing::Index) }
pub enum View { Memory(MemoryView), Disk(super::disk_listing::View) }
/// HTTP and FFI serialize while the index is live. Only disk pages own rows.
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum PageRows<'a> {
    Memory(Vec<&'a Entry>),
    Disk(Vec<Entry>),
}

impl PageRows<'_> {
    pub(super) fn references(&self) -> std::borrow::Cow<'_, [&Entry]> {
        match self {
            Self::Memory(rows) => std::borrow::Cow::Borrowed(rows),
            Self::Disk(rows) => std::borrow::Cow::Owned(rows.iter().collect()),
        }
    }
}
impl Index {
    pub fn load(reader: impl BufRead,budget:usize,reserve:impl FnMut(usize)->bool)->io::Result<Option<Self>> {
        Ok(MemoryIndex::load(reader,budget,reserve)?.map(Self::Memory))
    }
    pub fn disk(reader: impl BufRead)->io::Result<Option<Self>> {
        Ok(super::disk_listing::Index::load(reader)?.map(Self::Disk))
    }
    pub fn len(&self)->usize{match self{Self::Memory(i)=>i.len(),Self::Disk(i)=>i.len()}}
    pub fn is_empty(&self)->bool{self.len()==0}
    pub(super) fn is_disk(&self)->bool { matches!(self,Self::Disk(_)) }
    pub fn view(&self,query:&str,column:Column,descending:bool)->io::Result<View>{
        match self{Self::Memory(i)=>i.view(query,column,descending).map(View::Memory),Self::Disk(i)=>i.view(query,column,descending).map(View::Disk)}
    }
}
impl View {
    pub fn len(&self)->usize{match self{Self::Memory(v)=>v.len(),Self::Disk(v)=>v.len()}}
    pub fn is_empty(&self)->bool{self.len()==0}
    pub(super) fn rows<'a>(&self, index: &'a Index, after: Option<&Boundary>, consumed: usize, limit: usize) -> io::Result<PageRows<'a>> {
        match (self, index) {
            (Self::Memory(v), Index::Memory(i)) => Ok(PageRows::Memory(v.page(i, after, consumed, limit))),
            (Self::Disk(v), Index::Disk(_)) => v.page(after, consumed, limit).map(PageRows::Disk),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    pub fn page(&self, index: &Index, after: Option<&Boundary>, consumed: usize, limit: usize) -> io::Result<Vec<Entry>> {
        Ok(match self.rows(index, after, consumed, limit)? {
            PageRows::Memory(rows) => rows.into_iter().cloned().collect(),
            PageRows::Disk(rows) => rows,
        })
    }
}
