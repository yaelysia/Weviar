//! Compact, reusable indexes over Rclone's depth-one lsjson stream.
use super::path_names::casefold;
use chrono::{DateTime, Datelike, Utc};
use std::borrow::Cow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::io::{self, BufRead};
use std::mem::size_of;
use std::ops::Range;
use std::sync::OnceLock;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Metadata {
    pub name: String,
    pub is_dir: bool,
    pub size: i64,
    pub mod_time: Option<String>,
    #[serde(rename = "ID", skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Entry<S = String> {
    pub name: S,
    pub folded: S,
    pub directory: bool,
    pub extension: S,
    pub size: i64,
    pub modified: Option<S>,
    pub object_id: S,
    pub ambiguous: bool,
    #[serde(skip)]
    pub(super) modified_key: OnceLock<Option<DateTime<Utc>>>,
}

// Disk and streaming rows own their fields. Cached rows use offsets into one
// immutable text buffer so a refresh can release a whole directory at once.
type Span = Range<u32>;
pub(super) trait Text {
    fn text<'a>(&'a self, pool: &'a str) -> &'a str;
}
impl Text for String {
    fn text<'a>(&'a self, _: &'a str) -> &'a str { self }
}
impl Text for Span {
    fn text<'a>(&'a self, pool: &'a str) -> &'a str { &pool[self.start as usize..self.end as usize] }
}

impl<S> Entry<S> {
    fn timestamp(&self, pool: &str) -> Option<&DateTime<Utc>> where S: Text {
        self.modified_key.get_or_init(|| {
            DateTime::parse_from_rfc3339(self.modified.as_ref()?.text(pool)).ok().map(|d| d.with_timezone(&Utc))
        }).as_ref()
    }

    pub(super) fn modification_key(&self, pool: &str) -> Option<String> where S: Text {
        if self.modified.is_none() { return Some(String::new()) }
        Some(self.timestamp(pool)?.format("%Y-%m-%dT%H:%M:%S%9f").to_string())
    }
}

pub(super) fn entry(row: Metadata) -> Option<Entry> {
    let name = row.name;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.bytes().any(|b| b < 32 || b == b'/')
    {
        return None;
    }
    // Case folding preserves dots. Reuse the folded suffix while keeping
    // posixpath.splitext's rule for leading dots without a stem.
    let folded = casefold(&name);
    let extension = folded
        .rsplit_once('.')
        .filter(|(stem, _)| !row.is_dir && !stem.trim_start_matches('.').is_empty())
        .map(|(_, ext)| ext.to_owned())
        .unwrap_or_default();
    let modified = row
        .mod_time
        .filter(|s| !s.is_empty() && !s.starts_with("0001-01-01"));
    Some(Entry {
        folded,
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
        let row = match serde_json::from_str::<Metadata>(raw.trim_end_matches(',')) {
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

// Frozen blocks avoid reallocating an entire directory as it grows.
const BLOCK: usize = 2048;
#[derive(Default)]
struct Block {
    entries: Vec<Entry<Span>>,
    pool: String,
    // Only the public Rust API that lends &Entry needs stable addresses. HTTP
    // and the C ABI project just the requested rows and never populate this.
    borrowed: OnceLock<Vec<OnceLock<Box<Entry>>>>,
}

#[derive(Default)]
pub struct MemoryIndex {
    blocks: Vec<Block>,
    count: usize,
}

impl Entry<Span> {
    fn store(row: Entry, pool: &mut String) -> Self {
        let mut add = |value: &str| {
            let start = pool.len() as u32;
            pool.push_str(value);
            start..pool.len() as u32
        };
        let name = add(&row.name);
        let folded = if row.name == row.folded { name.clone() } else { add(&row.folded) };
        let extension = folded.end - row.extension.len() as u32..folded.end;
        Self {
            name, folded, extension, object_id: add(&row.object_id),
            modified: row.modified.as_deref().map(add), directory: row.directory,
            ambiguous: row.ambiguous, size: row.size, modified_key: OnceLock::new(),
        }
    }

    fn owned(&self, pool: &str) -> Entry {
        let read = |field: &Span| field.text(pool).to_owned();
        Entry {
            name: read(&self.name), folded: read(&self.folded), extension: read(&self.extension),
            object_id: read(&self.object_id), modified: self.modified.as_ref().map(read),
            directory: self.directory, ambiguous: self.ambiguous, size: self.size, modified_key: OnceLock::new(),
        }
    }
}

/// A non-seekable directory iterator must keep its prefix on refusal.
pub(super) enum Build {
    Ready(MemoryIndex),
    Spill(MemoryIndex, Option<Entry>),
}

impl MemoryIndex {
    pub fn len(&self) -> usize { self.count }
    pub fn is_empty(&self) -> bool { self.count == 0 }

    fn row(&self, i: u32) -> (&Entry<Span>, &str) {
        let block = &self.blocks[i as usize / BLOCK];
        (&block.entries[i as usize % BLOCK], &block.pool)
    }

    pub(super) fn into_metadata(self) -> impl Iterator<Item=Metadata> {
        self.blocks.into_iter().flat_map(|block| {
            let pool = block.pool;
            block.entries.into_iter().map(move |e| Metadata {
                name: e.name.text(&pool).to_owned(), is_dir: e.directory, size: e.size,
                mod_time: e.modified.map(|v| v.text(&pool).to_owned()), id: None,
            })
        })
    }

    pub fn load(reader: impl BufRead, budget: usize, reserve: impl FnMut(usize) -> bool) -> io::Result<Option<Self>> {
        Ok(match Self::collect(read_entries(reader), budget, reserve)? {
            Build::Ready(index) => Some(index),
            Build::Spill(..) => None,
        })
    }

    pub(super) fn collect<E>(
        entries: impl Iterator<Item=Result<Entry, E>>,
        budget: usize,
        mut reserve: impl FnMut(usize) -> bool,
    ) -> Result<Build, E> {
        let mut index = Self::default();
        let mut reserved = 0;
        let mut charge = 1024usize;
        let budget = budget.min(u32::MAX as usize);
        for row in entries {
            let row = row?;
            if index.count % BLOCK == 0 {
                index.blocks.push(Block::default());
                charge += 2 * size_of::<Block>();
            }
            let block = index.blocks.last_mut().unwrap();
            let n = block.entries.len();
            let grow = if n == block.entries.capacity() { n.max(8) } else { 0 };
            let folded = if row.folded == row.name { 0 } else { row.folded.len() };
            let bytes = row.name.len() + folded + row.object_id.len() + row.modified.as_ref().map_or(0, String::len);
            let missing = (block.pool.len() + bytes).saturating_sub(block.pool.capacity());
            let extra = if missing == 0 { 0 } else { missing.max(block.pool.capacity().clamp(512, 8192)) };
            charge += grow * size_of::<Entry<Span>>() + extra + 2 * size_of::<u32>();
            if charge > budget {
                return Ok(Build::Spill(index, Some(row)));
            }
            if charge - reserved >= 256 * 1024 {
                if !reserve(charge - reserved) { return Ok(Build::Spill(index, Some(row))); }
                reserved = charge;
            }
            if extra > 0 {
                block.pool.reserve_exact(block.pool.capacity() - block.pool.len() + extra);
            }
            block.entries.reserve_exact(grow);
            block.entries.push(Entry::store(row, &mut block.pool));
            index.count += 1;
        }
        Ok(if charge <= budget && reserve(charge - reserved) {
            Build::Ready(index)
        } else {
            Build::Spill(index, None)
        })
    }

    pub fn view(&self, query: &str, column: Column, descending: bool) -> io::Result<MemoryView> {
        let mut rows = Vec::with_capacity(self.len());
        for i in 0..self.count as u32 {
            let (row, pool) = self.row(i);
            if !row.folded.text(pool).contains(query) { continue; }
            if column == Column::Modified && row.modified.is_some() && row.timestamp(pool).is_none() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid modification timestamp"));
            }
            rows.push(i);
        }
        rows.sort_unstable_by(|&a, &b| column.compare(self.row(a), self.row(b), descending).then(a.cmp(&b)));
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
    pub(super) fn text(self, entry: &Entry) -> Cow<'_, str> { self.key(entry, "") }

    fn key<'a, S: Text>(self, entry: &'a Entry<S>, pool: &'a str) -> Cow<'a, str> {
        match self {
            Self::Modified => entry.modification_key(pool).unwrap_or_default().into(),
            Self::Type => entry.extension.text(pool).into(),
            _ => entry.folded.text(pool).into(),
        }
    }

    fn compare<S: Text>(self, (x, left): (&Entry<S>, &str), (y, right): (&Entry<S>, &str), descending: bool) -> Ordering {
        if x.directory != y.directory {
            return y.directory.cmp(&x.directory);
        }
        let order = match self {
            Self::Size => x.size.cmp(&y.size),
            Self::Name => Ordering::Equal,
            Self::Type => x.extension.text(left).cmp(y.extension.text(right)),
            Self::Modified => {
                let (a, b) = (x.timestamp(left), y.timestamp(right));
                // The persisted cursor is lexical. Preserve signed year ordering
                // when UTC conversion crosses a four-digit year boundary.
                if [a, b].into_iter().flatten().all(|t| (0..=9999).contains(&t.year())) {
                    a.cmp(&b)
                } else {
                    self.key(x, left).cmp(&self.key(y, right))
                }
            }
        }
        .then_with(|| x.folded.text(left).cmp(y.folded.text(right)))
        .then_with(|| x.name.text(left).cmp(y.name.text(right)))
        .then_with(|| x.object_id.text(left).cmp(y.object_id.text(right)));
        if descending { order.reverse() } else { order }
    }

    pub(super) fn compare_boundary<S: Text>(self, e: &Entry<S>, key: &Boundary, descending: bool, pool: &str) -> Ordering {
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
            _ => self.key(e, pool).as_ref().cmp(key.value.as_str().unwrap_or("")),
        }
        .then_with(|| e.folded.text(pool).cmp(&key.folded))
        .then_with(|| e.name.text(pool).cmp(&key.name))
        .then_with(|| {
            key.id
                .as_ref()
                .map_or(Ordering::Equal, |id| e.object_id.text(pool).cmp(id))
        });
        key.directory
            .cmp(&e.directory)
            .then(if descending { order.reverse() } else { order })
    }
}

pub struct MemoryView {
    rows: Vec<u32>,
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

/// Both kinds of ordered snapshot resume at the same position. Old cursors
/// skip a full tie. New cursors consume only the recorded part of that tie.
pub(super) fn window<E>(
    count: usize, after: Option<&Boundary>, consumed: usize, limit: usize,
    mut compare: impl FnMut(usize, &Boundary) -> Result<Ordering, E>,
) -> Result<Range<usize>, E> {
    let mut start = 0;
    if let Some(key) = after {
        let mut bound = |mut lo: usize, mut hi: usize, upper: bool| -> Result<usize, E> {
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let order = compare(mid, key)?;
                if order.is_lt() || (upper && order.is_eq()) {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            Ok(lo)
        };
        let mut end = count;
        if consumed != 0 {
            start = bound(0, count, false)?;
            end = end.min(start.saturating_add(consumed));
        }
        start = bound(start, end, true)?;
    }
    Ok(start..count.min(start.saturating_add(limit)))
}

impl MemoryView {
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn selected(&self, index: &MemoryIndex, after: Option<&Boundary>, consumed: usize, limit: usize) -> &[u32] {
        let range = window::<std::convert::Infallible>(self.len(), after, consumed, limit, |i, key| {
            let (row, pool) = index.row(self.rows[i]);
            Ok(self.column.compare_boundary(row, key, self.descending, pool))
        }).unwrap();
        &self.rows[range]
    }

    pub fn page<'a>(&self, index: &'a MemoryIndex, after: Option<&Boundary>, consumed: usize, limit: usize) -> Vec<&'a Entry> {
        self.selected(index, after, consumed, limit).iter().map(|&i| {
            let block = &index.blocks[i as usize / BLOCK];
            let pos = i as usize % BLOCK;
            let slots = block.borrowed.get_or_init(|| block.entries.iter().map(|_| OnceLock::new()).collect());
            slots[pos].get_or_init(|| Box::new(block.entries[pos].owned(&block.pool))).as_ref()
        }).collect()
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
        column.compare((a, ""), (b, ""), descending).then(i.cmp(j))
    };
    for item in entries {
        let item = item?;
        total += 1;
        if !item.folded.contains(query) {
            continue;
        }
        matched += 1;
        if column == Column::Modified && item.modified.is_some() && item.timestamp("").is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid modification timestamp",
            ));
        }
        if let Some(key) = after {
            match column.compare_boundary(&item, key, descending, "") {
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
    pub fn page(&self, index: &Index, after: Option<&Boundary>, consumed: usize, limit: usize) -> io::Result<Vec<Entry>> {
        match (self, index) {
            (Self::Memory(view), Index::Memory(memory)) => {
                let rows = view.selected(memory, after, consumed, limit);
                Ok(rows.iter().map(|&i| {
                    let (row, pool) = memory.row(i);
                    row.owned(pool)
                }).collect())
            }
            (Self::Disk(v), Index::Disk(_)) => v.page(after, consumed, limit),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
}
