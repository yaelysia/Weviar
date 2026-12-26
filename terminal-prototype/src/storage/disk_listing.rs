//! Disposable immutable directory snapshots. SQLite owns bounded page caches;
//! ordered views are constructed in a B-tree, never an unbounded external sort.
use super::listing::{self, Boundary, Column, Entry};
use rusqlite::{params, Connection, Row};
use std::cmp::Ordering as Cmp;
use std::io::{self, BufRead};
use std::sync::{atomic::{AtomicUsize,Ordering}, Arc, Mutex, Once};

pub(super) const MEMORY: usize = 8 * 1024 * 1024;
const SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;
const GLOBAL_BYTES: usize = 256 * 1024 * 1024;
const PAGE: usize = 4096;
static RESERVED: AtomicUsize = AtomicUsize::new(0);
fn error(e: impl std::fmt::Display) -> io::Error { io::Error::other(e.to_string()) }
struct Quota;
impl Quota {
    fn acquire() -> Option<Self> {
        RESERVED.fetch_update(Ordering::AcqRel,Ordering::Acquire,|n|
            (n <= GLOBAL_BYTES - SNAPSHOT_BYTES).then_some(n + SNAPSHOT_BYTES)).ok().map(|_|Self)
    }
}
impl Drop for Quota { fn drop(&mut self) { RESERVED.fetch_sub(SNAPSHOT_BYTES,Ordering::AcqRel); } }

struct Base {
    db: Mutex<Connection>,
    _owner: std::fs::File,
    // Connection closes before its directory and global reservation are freed.
    directory: tempfile::TempDir,
    _quota: Quota,
    count: usize,
}
#[derive(Clone)]
pub struct Index(Arc<Base>);
struct Ordered {
    db: Mutex<Connection>,
    _file: tempfile::NamedTempFile,
}
pub struct View {
    ordered: Option<Ordered>,
    base: Index,
    query: String,
    column: Column,
    descending: bool,
    count: usize,
}
fn configure(db: &Connection, bytes: usize, cache_kib: usize) -> io::Result<()> {
    if bytes < 8 * PAGE { return Err(io::ErrorKind::StorageFull.into()); }
    db.execute_batch(&format!("PRAGMA page_size=4096; PRAGMA auto_vacuum=INCREMENTAL;
        PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA mmap_size=0;
        PRAGMA cache_size=-{cache_kib}; PRAGMA max_page_count={};",bytes / PAGE)).map_err(error)
}
fn row_entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {name:row.get(0)?,folded:row.get(1)?,directory:row.get(2)?,extension:row.get(3)?,size:row.get(4)?,
        modified:row.get(5)?,object_id:row.get(6)?,ambiguous:row.get(7)?,modified_key:Default::default()})
}
const FIELDS: &str = "name,folded,directory,extension,size,modified,object_id,ambiguous";
fn private_tempdir(root:&std::path::Path)->io::Result<tempfile::TempDir> {
    let mut builder=tempfile::Builder::new();
    builder.prefix("wevia-directory-");
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(root)
}
#[cfg(not(windows))]
fn create_owner(path:&std::path::Path)->io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)
}
#[cfg(windows)]
fn create_owner(path:&std::path::Path)->io::Result<std::fs::File> {
    use std::{os::windows::{ffi::OsStrExt,io::FromRawHandle},ptr};
    use windows_sys::Win32::{Foundation::{LocalFree,INVALID_HANDLE_VALUE,GENERIC_READ,GENERIC_WRITE},
        Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,SECURITY_ATTRIBUTES},
        Storage::FileSystem::{CreateFileW,CREATE_NEW,FILE_ATTRIBUTE_NORMAL,FILE_SHARE_READ,FILE_SHARE_WRITE,FILE_SHARE_DELETE}};
    // Elevated tokens may default new objects to the Administrators owner.
    // The marker identifies this account, so set its owner explicitly.
    let sid=crate::system::current_user_sid()?;
    let sddl:Vec<u16>=format!("O:{sid}D:P(A;;FA;;;{sid})").encode_utf16().chain(Some(0)).collect();
    let mut descriptor=ptr::null_mut();
    if unsafe{ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(),1,&mut descriptor,ptr::null_mut())}==0 {
        return Err(io::Error::last_os_error());
    }
    let attributes=SECURITY_ATTRIBUTES{nLength:std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,lpSecurityDescriptor:descriptor,bInheritHandle:0};
    let wide:Vec<u16>=path.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle=unsafe{CreateFileW(wide.as_ptr(),GENERIC_READ|GENERIC_WRITE,FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,
        &attributes,CREATE_NEW,FILE_ATTRIBUTE_NORMAL,ptr::null_mut())};
    let error=io::Error::last_os_error();
    unsafe{LocalFree(descriptor);}
    if handle==INVALID_HANDLE_VALUE {return Err(error);}
    Ok(unsafe{std::fs::File::from_raw_handle(handle)})
}
#[cfg(windows)]
fn owner_is_current(file:&std::fs::File)->io::Result<bool> {
    use std::{os::windows::io::AsRawHandle,ptr};
    use windows_sys::Win32::{Foundation::LocalFree,Security::{Authorization::{GetSecurityInfo,ConvertSidToStringSidW,SE_FILE_OBJECT},OWNER_SECURITY_INFORMATION}};
    let mut owner=ptr::null_mut();let mut descriptor=ptr::null_mut();
    let code=unsafe{GetSecurityInfo(file.as_raw_handle(),SE_FILE_OBJECT,OWNER_SECURITY_INFORMATION,
        &mut owner,ptr::null_mut(),ptr::null_mut(),ptr::null_mut(),&mut descriptor)};
    if code!=0 {return Err(io::Error::from_raw_os_error(code as i32));}
    let mut text=ptr::null_mut();
    let ok=!owner.is_null() && unsafe{ConvertSidToStringSidW(owner,&mut text)}!=0;
    let failure=io::Error::last_os_error();
    unsafe{LocalFree(descriptor);}
    if !ok{return Err(failure);}
    let actual=unsafe{
        let size=(0..).take_while(|i|*text.add(*i)!=0).count();
        let value=String::from_utf16_lossy(std::slice::from_raw_parts(text,size));
        LocalFree(text.cast());value
    };
    Ok(actual==crate::system::current_user_sid()?)
}
fn remove_stale(path:&std::path::Path)->io::Result<bool> {
    let meta=std::fs::symlink_metadata(path)?;
    if !meta.is_dir(){return Ok(false);}
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        if meta.uid()!=unsafe{libc::geteuid()} || meta.mode()&0o077!=0 {return Ok(false);}
    }
    let owner=std::fs::OpenOptions::new().read(true).write(true).open(path.join("owner.lock"))?;
    #[cfg(windows)] if !owner_is_current(&owner)?{return Ok(false);}
    match owner.try_lock() {
        Ok(())=>{},
        Err(std::fs::TryLockError::WouldBlock)=>return Ok(false),
        Err(std::fs::TryLockError::Error(error))=>return Err(error),
    }
    // No live snapshot owns it. Close the lock handle before deletion on Windows.
    drop(owner);
    std::fs::remove_dir_all(path)?;
    Ok(true)
}
fn reap_stale(root: &std::path::Path) {
    let Ok(entries)=std::fs::read_dir(root) else{return};
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("wevia-directory-") {continue;}
        let _=remove_stale(&entry.path());
    }
}
impl Index {
    pub fn load(reader: impl BufRead) -> io::Result<Option<Self>> {
        static REAP:Once=Once::new();
        REAP.call_once(||reap_stale(&std::env::temp_dir()));
        let Some(quota) = Quota::acquire() else {return Ok(None)};
        let directory = private_tempdir(&std::env::temp_dir())?;
        let owner=create_owner(&directory.path().join("owner.lock"))?;
        owner.lock()?;
        let db=Connection::open(directory.path().join("entries.sqlite")).map_err(error)?;
        configure(&db,SNAPSHOT_BYTES,2048)?;
        db.execute_batch("CREATE TABLE entries(seq INTEGER PRIMARY KEY,name TEXT NOT NULL,folded TEXT NOT NULL,
            directory INTEGER NOT NULL,extension TEXT NOT NULL,size INTEGER NOT NULL,modified TEXT,
            object_id TEXT NOT NULL,ambiguous INTEGER NOT NULL,modified_key TEXT NOT NULL,modified_valid INTEGER NOT NULL);
            BEGIN;").map_err(error)?;
        let mut count=0usize;
        {
            let mut insert=db.prepare("INSERT INTO entries VALUES(?,?,?,?,?,?,?,?,?,?,?)").map_err(error)?;
            for entry in listing::read_entries(reader) {
                let entry=entry?;
                let key=entry.modification_key();
                insert.execute(params![count as i64,entry.name,entry.folded,entry.directory,entry.extension,entry.size,
                    entry.modified,entry.object_id,entry.ambiguous,key.unwrap_or(""),key.is_some()]).map_err(error)?;
                count+=1;
            }
        }
        // The snapshot is private and immutable. Keep one read transaction
        // until close so each lookup does not reopen the SQLite read lock.
        db.execute_batch("COMMIT; PRAGMA query_only=ON; BEGIN;").map_err(error)?;
        Ok(Some(Self(Arc::new(Base {db:Mutex::new(db),_owner:owner,directory,_quota:quota,count}))))
    }
    pub fn len(&self)->usize{self.0.count}
    pub fn view(&self, query:&str, column:Column, descending:bool)->io::Result<View>{
        // The base connection mutex also serializes disk quota allocation.
        let db=self.0.db.lock().unwrap();
        if column == Column::Modified && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE NOT modified_valid AND instr(folded,?)>0)",
            [query], |r| r.get::<_, bool>(0),
        ).map_err(error)? {
            return Err(io::Error::new(io::ErrorKind::InvalidData,"invalid modification timestamp"));
        }
        // Failed view builds retain the immutable base and use bounded streaming
        // over it. The caller caches this view too, avoiding repeat build work.
        let (ordered, count) = match self.build_view(&db, query, column, descending) {
            Ok((ordered, count)) => (Some(ordered), count),
            Err(_) if query.is_empty() => (None, self.len()),
            Err(_) => (None, db.query_row("SELECT count(*) FROM entries WHERE instr(folded,?)>0",
                [query], |r| r.get(0)).map_err(error)?),
        };
        Ok(View{ordered,base:self.clone(),query:query.into(),column,descending,count})
    }
    fn build_view(&self, base:&Connection, query:&str, column:Column, descending:bool)->io::Result<(Ordered, usize)>{
        let used=std::fs::read_dir(self.0.directory.path())?.try_fold(0usize,|n,e| {
            Ok::<_,io::Error>(n.saturating_add(e?.metadata()?.len().try_into().unwrap_or(usize::MAX)))
        })?;
        let grant=SNAPSHOT_BYTES.saturating_sub(used);
        let file=tempfile::Builder::new().prefix("view-").suffix(".sqlite").tempfile_in(self.0.directory.path())?;
        let db=Connection::open(file.path()).map_err(error)?;
        configure(&db,grant,2048)?;
        // Escape the original OS bytes, including '%' and URI delimiters. No
        // lossy conversion of Unix temp paths or Windows extended prefixes.
        use std::fmt::Write;
        let mut uri = String::from("file:");
        for b in self.0.directory.path().join("entries.sqlite").as_os_str().as_encoded_bytes() {
            write!(uri, "%{b:02X}").unwrap();
        }
        uri.push_str("?mode=ro");
        db.execute("ATTACH DATABASE ? AS snapshot", [uri]).map_err(error)?;
        if !db.is_readonly("snapshot").map_err(error)? || super::database_moved(base) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        db.execute_batch("PRAGMA snapshot.cache_size=-512; PRAGMA snapshot.mmap_size=0;").map_err(error)?;
        let order=if descending{"DESC"}else{"ASC"};
        let fields=format!("rank ASC,value {order},folded {order},name {order},object_id {order},seq ASC");
        let kind=if column==Column::Size{"INTEGER"}else{"TEXT"};
        db.execute_batch(&format!("CREATE TABLE sort_keys(rank INTEGER NOT NULL,value {kind} NOT NULL,folded TEXT NOT NULL,name TEXT NOT NULL,object_id TEXT NOT NULL,seq INTEGER NOT NULL,PRIMARY KEY({fields})) WITHOUT ROWID;
            CREATE TABLE positions(pos INTEGER PRIMARY KEY,seq INTEGER NOT NULL); BEGIN;")).map_err(error)?;
        {
            // Folded name is already the next key, so don't store it twice.
            let value=match column{Column::Name=>"''",Column::Type=>"extension",Column::Size=>"size",Column::Modified=>"modified_key"};
            db.execute(&format!("INSERT INTO sort_keys SELECT NOT directory,{value},folded,name,object_id,seq
                FROM snapshot.entries WHERE instr(folded,?)>0"), [query]).map_err(error)?;
        }
        let count = db.execute(&format!("INSERT INTO positions(seq) SELECT seq FROM sort_keys ORDER BY {fields}"), []).map_err(error)?;
        db.execute_batch("DROP TABLE sort_keys; COMMIT;").map_err(error)?;
        {
            // incremental_vacuum yields a row per step. execute_batch only
            // steps once, so drain it before publishing or freelist pages stay.
            let mut vacuum=db.prepare("PRAGMA incremental_vacuum").map_err(error)?;
            let mut steps=vacuum.query([]).map_err(error)?;
            while steps.next().map_err(error)?.is_some() {}
        }
        db.execute_batch("PRAGMA cache_size=-512; PRAGMA query_only=ON; BEGIN;").map_err(error)?;
        Ok((Ordered{db:Mutex::new(db),_file:file}, count))
    }
}
impl View {
    pub fn len(&self)->usize{self.count}
    pub fn page(&self,after:Option<&Boundary>,consumed:usize,limit:usize)->io::Result<Vec<Entry>>{
        let Some(ordered)=&self.ordered else {
            let base=self.base.0.db.lock().unwrap();
            let mut statement=base.prepare(&format!("SELECT {FIELDS} FROM entries ORDER BY seq")).map_err(error)?;
            let entries=statement.query_map([],row_entry).map_err(error)?.map(|row|row.map_err(error));
            return Ok(listing::stream_entries(entries,&self.query,self.column,self.descending,after,consumed,limit)?.entries);
        };
        let view=ordered.db.lock().unwrap();
        // LEFT JOIN makes a missing snapshot row fail decoding instead of
        // silently returning a short page. The position range drives both lookups.
        let mut entries = view.prepare_cached(&format!(
            "SELECT {FIELDS} FROM positions LEFT JOIN snapshot.entries USING(seq)
             WHERE pos BETWEEN ? AND ? ORDER BY pos"
        )).map_err(error)?;
        let mut start = 0;
        if let Some(key) = after {
            let mut bound = |mut low: usize, mut high: usize, upper: bool| -> io::Result<usize> {
                while low < high {
                    let mid = low + (high - low) / 2;
                    let row = entries.query_row([mid + 1; 2], row_entry).map_err(error)?;
                    let order = self.column.compare_boundary(&row, key, self.descending);
                    if order == Cmp::Less || (upper && order == Cmp::Equal) {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                Ok(low)
            };
            let mut end = self.count;
            if consumed != 0 {
                start = bound(0, end, false)?;
                end = end.min(start.saturating_add(consumed));
            }
            start = bound(start, end, true)?;
        }
        let end = self.count.min(start.saturating_add(limit));
        let rows = entries.query_map([start + 1, end], row_entry).map_err(error)?;
        rows.map(|r| r.map_err(error)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_cleanup_keeps_a_locked_snapshot() {
        let root=tempfile::tempdir().unwrap();
        let folder=private_tempdir(root.path()).unwrap();
        let owner=create_owner(&folder.path().join("owner.lock")).unwrap();
        #[cfg(windows)] assert!(owner_is_current(&owner).unwrap(),"cache marker owner differs from creator");
        owner.lock().unwrap();
        assert!(!remove_stale(folder.path()).unwrap());
        assert!(folder.path().exists());
        drop(owner);
        assert!(remove_stale(folder.path()).unwrap());
        assert!(!folder.path().exists());
    }

    #[test]
    fn disk_pages_match_memory_for_all_columns_duplicates_and_cursors() {
        let raw=(0..60).map(|i|serde_json::json!({"Name":if i<5{"same".into()}else{format!("a{}-ß.txt",i%17)},"IsDir":i%7==0,"Size":i-30,"ModTime":"2026-12-10T08:00:00+08:00","ID":if i%3==0{"id"}else{""}}).to_string()).collect::<Vec<_>>().join("\n");
        let memory=listing::Index::load(std::io::Cursor::new(&raw),usize::MAX,|_|true).unwrap().unwrap();
        let disk=Index::load(std::io::Cursor::new(&raw)).unwrap().unwrap();
        for column in [Column::Name,Column::Type,Column::Size,Column::Modified] {
            for descending in [false,true] {
                for query in ["","ss","same","%"] {
                    let a=memory.view(query,column,descending).unwrap();let b=disk.view(query,column,descending).unwrap();
                    assert!(b.ordered.is_some(), "small fixture should use indexed pages");
                    assert_eq!(a.len(),b.len());
                    let expected=a.page(&memory,None,0,100).unwrap();
                    let actual=b.page(None,0,100).unwrap();
                    assert_eq!(serde_json::to_value(&expected).unwrap(),serde_json::to_value(&actual).unwrap());
                    for e in &expected {
                        let boundary=Boundary{directory:e.directory,value:if column==Column::Size{serde_json::json!(e.size)}else{serde_json::json!(column.text(e))},folded:e.folded.clone(),name:e.name.clone(),id:Some(e.object_id.clone())};
                        for consumed in [0,1,usize::MAX] {
                            assert_eq!(serde_json::to_value(a.page(&memory,Some(&boundary),consumed,5).unwrap()).unwrap(),serde_json::to_value(b.page(Some(&boundary),consumed,5).unwrap()).unwrap());
                        }
                    }
                }
            }
        }
        #[cfg(unix)]
        {
            // The open snapshot remains authoritative after its path is replaced.
            let file = disk.0.directory.path().join("entries.sqlite");
            std::fs::rename(&file, file.with_extension("saved")).unwrap();
            Connection::open(&file).unwrap();
            let view = disk.view("", Column::Name, false).unwrap();
            assert!(view.ordered.is_none());
            assert_eq!(view.page(None, 0, 100).unwrap().len(), memory.len());
        }
    }
}
