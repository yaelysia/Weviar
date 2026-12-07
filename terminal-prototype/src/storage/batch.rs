//! Eligibility and validation for the bounded small-file Rclone archive route.
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use unicode_general_category::{get_general_category, GeneralCategory as G};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Deserialize)]
pub struct Limits {
    pub min_files: usize,
    pub max_entries: usize,
    pub max_file_bytes: u64,
    pub max_content_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            min_files: 128,
            max_entries: 16384,
            max_file_bytes: 1024 * 1024,
            max_content_bytes: 64 * 1024 * 1024,
        }
    }
}

pub type Manifest = BTreeMap<String, u64>;

pub(super) fn name_key(name: &str) -> String {
    use caseless::Caseless;
    name.nfd().default_case_fold().collect()
}

pub fn portable_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.chars().any(|c| {
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '‛' |
                    '\u{2400}'..='\u{2426}' | '\u{ff01}'..='\u{ff5e}')
                || (c != ' '
                    && matches!(
                        get_general_category(c),
                        G::Control
                            | G::Format
                            | G::PrivateUse
                            | G::Surrogate
                            | G::Unassigned
                            | G::SpaceSeparator
                            | G::LineSeparator
                            | G::ParagraphSeparator
                    ))
        })
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    let port = stem
        .strip_prefix("LPT")
        .or_else(|| stem.strip_prefix("COM"));
    !matches!(
        port,
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

pub(super) fn ordinary(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.is_symlink()
    }
}

pub fn source_manifest(
    source: &Path,
    cancel: &Path,
    limits: Limits,
) -> io::Result<Option<Manifest>> {
    if !source.is_absolute() {
        return Ok(None);
    }
    let root = source.symlink_metadata()?;
    if !ordinary(&root) || !root.is_dir() {
        return Ok(None);
    }
    let mut entries = Manifest::new();
    let mut pending = vec![(source.to_owned(), String::new())];
    let (mut count, mut total) = (0, 0u64);
    while let Some((folder, prefix)) = pending.pop() {
        if cancel.exists() {
            return Ok(None);
        }
        let mut siblings = HashSet::new();
        for child in fs::read_dir(folder)? {
            let child = child?;
            let Ok(name) = child.file_name().into_string() else {
                return Ok(None);
            };
            if entries.len() >= limits.max_entries
                || !portable_name(&name)
                || !siblings.insert(name_key(&name))
            {
                return Ok(None);
            }
            let path = child.path();
            let info = path.symlink_metadata()?;
            if !ordinary(&info) {
                return Ok(None);
            }
            let key = prefix.clone() + &name;
            if info.is_dir() {
                let key = key + "/";
                entries.insert(key.clone(), 0);
                pending.push((path, key));
            } else if info.is_file() && info.len() <= limits.max_file_bytes {
                total = total.saturating_add(info.len());
                if total > limits.max_content_bytes {
                    return Ok(None);
                }
                entries.insert(key, info.len());
                count += 1;
            } else {
                return Ok(None);
            }
        }
    }
    Ok((count >= limits.min_files).then_some(entries))
}

// ZIP's default metadata charset, used only when the UTF-8 flag is absent.
const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

fn zip_name(bytes: &[u8], utf8: bool) -> Result<String, &'static str> {
    if utf8 || bytes.is_ascii() {
        return std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| "小文件归档中的项目无效。");
    }
    static TABLE: std::sync::OnceLock<Vec<char>> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| CP437.chars().collect());
    Ok(bytes
        .iter()
        .map(|&b| {
            if b < 128 {
                b as char
            } else {
                table[(b - 128) as usize]
            }
        })
        .collect())
}

pub fn archive_manifest(file: fs::File, limits: Limits) -> Result<Manifest, &'static str> {
    // A central header carries up to three distinct 16-bit-length fields.
    let mut buffer = vec![0; 46 + 3 * usize::from(u16::MAX)];
    let archive =
        rawzip::ZipArchive::from_file(file, &mut buffer).map_err(|_| "小文件归档无效。")?;
    let mut members = archive.entries(&mut buffer);
    let mut entries = Manifest::new();
    // Index implicit parent directories too. Children can precede their explicit directory record.
    let mut tree: HashMap<(usize, String), (String, Option<usize>)> = HashMap::new();
    let mut total = 0u64;
    while let Some(member) = members.next_entry().map_err(|_| "小文件归档无效。")? {
        if entries.len() >= limits.max_entries {
            return Err("小文件归档的项目数量超限。");
        }
        let name = zip_name(member.file_path().as_bytes(), member.flags().is_utf8())?;
        let directory = name.ends_with('/');
        let mode = (member.external_attributes() >> 16) & 0o170000;
        let size = member.uncompressed_size_hint();
        if entries.contains_key(&name)
            || member.flags().is_encrypted()
            || (mode != 0 && mode != if directory { 0o040000 } else { 0o100000 })
            || size > limits.max_file_bytes
            || (directory && size > 0)
        {
            return Err("小文件归档中的项目无效。");
        }
        let mut parts = name
            .strip_suffix('/')
            .unwrap_or(&name)
            .split('/')
            .peekable();
        let mut parent = 0;
        while let Some(part) = parts.next() {
            if !portable_name(part) {
                return Err("小文件归档中的项目无效。");
            }
            let folder = parts.peek().is_some() || directory;
            let id = tree.len() + 1;
            let (spelling, child) = tree
                .entry((parent, name_key(part)))
                .or_insert_with(|| (part.to_owned(), folder.then_some(id)));
            if spelling != part || folder != child.is_some() {
                return Err("小文件归档中的路径冲突。");
            }
            if let Some(next) = child {
                parent = *next;
            }
        }
        total = total.saturating_add(size);
        if total > limits.max_content_bytes {
            return Err("小文件归档的内容超限。");
        }
        entries.insert(name, size);
    }
    Ok(entries)
}
