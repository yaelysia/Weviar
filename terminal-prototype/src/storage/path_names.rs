//! Map ambiguous Rclone Standard names with the installed local backend itself.
use super::{batch, native, rclone};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

// The directory, its cursors and Windows overlap checks use the same
// default folding. Archive keys additionally require NFD normalization.
pub(super) fn casefold(value: &str) -> String {
    if value.is_ascii() {
        value.to_ascii_lowercase()
    } else {
        caseless::default_case_fold_str(value)
    }
}

// The archive, mkdir and encoding paths have different case and whitespace
// rules. Each supplies its own uppercase stem without the extension.
pub(super) fn windows_device(stem: &str) -> bool {
    matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || matches!(
            stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
}

pub(super) fn single_name(name: &OsStr) -> bool {
    let mut parts = Path::new(name).components();
    parts.next() == Some(Component::Normal(name)) && parts.next().is_none()
}

pub(super) fn stable_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| {
        !s.starts_with(['.', ' '])
            && !s.ends_with(['.', ' '])
            && s.chars().all(|c| {
                c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ' | '(' | ')' | ',')
            })
    })
}

pub(super) fn stable_path(path: &Path) -> bool {
    path.components()
        .all(|p| !matches!(p, Component::Normal(n) if !stable_name(n)))
}

#[derive(Clone)]
struct Profile {
    local_type: bool,
    customized: bool,
    encoding: Option<String>,
}

fn profile(exe: &Path, backend: &str) -> Option<Profile> {
    if !rclone::valid_remote(backend) {
        return None;
    }
    // Keep only metadata needed for a local filesystem. A changed config file
    // or environment selects a fresh cache; never retain the config output.
    type Profiles = (String, HashMap<String, Profile>);
    static CACHE: OnceLock<Mutex<Profiles>> = OnceLock::new();
    let stamp = format!("{}:{}", rclone::stamp(exe).ok()?, rclone::config_key(exe, &rclone::Env::new())?);
    let mut cache = CACHE.get_or_init(Default::default).lock().ok()?;
    if cache.0 != stamp {
        cache.0 = stamp;
        cache.1.clear();
    }
    if let Some(profile) = cache.1.get(backend) {
        return Some(profile.clone());
    }
    let bytes = crate::node::update::output(
        Command::new(exe).args(["config", "redacted", "--ask-password=false", "--", backend]),
        5, 65536,
    ).ok()?;
    let mut profile = Profile { local_type: false, customized: false, encoding: None };
    for line in std::str::from_utf8(&bytes).ok()?.lines().map(str::trim) {
        if line.starts_with(['#', ';']) {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        if name.trim() == "type" {
            profile.local_type = value == "local";
        } else {
            profile.customized = true;
            if name.trim() == "encoding" && !value.is_empty() {
                profile.encoding = Some(value.to_owned());
            }
        }
    }
    cache.1.insert(backend.to_owned(), profile.clone());
    Some(profile)
}

pub(super) fn default_local_config(exe: &Path) -> bool {
    profile(exe, "local").is_some_and(|p| !p.customized)
}

pub(super) fn encoding(exe: &Path, backend: &str) -> Option<Option<String>> {
    for key in [
        "RCLONE_LOCAL_ENCODING".to_owned(),
        format!("RCLONE_CONFIG_{}_ENCODING", backend.to_uppercase()),
    ] {
        if let Ok(setting) = std::env::var(key) {
            if !setting.is_empty() {
                return Some(Some(setting));
            }
        }
    }
    let profile = profile(exe, backend)?;
    (backend == "local" || profile.local_type).then_some(profile.encoding)
}

pub(super) fn local(exe: &Path, path: &Path, backend: &str) -> Option<PathBuf> {
    if path.components().any(|p| matches!(p, Component::Normal(n) if !single_name(n))) {
        return None;
    }
    if stable_path(path) {
        return Some(path.into());
    }
    local_with_encoding(exe, path, encoding(exe, backend)?)
}

#[derive(PartialEq, Eq)]
struct MappingKey {
    program: String,
    config: String,
    encoding: Option<String>,
    to_display: bool,
    path: PathBuf,
}
type MappingSlot = Arc<Mutex<Option<PathBuf>>>;
static MAPPINGS: Mutex<VecDeque<(MappingKey, MappingSlot)>> = Mutex::new(VecDeque::new());

/// Cache only successful name conversions, not a filesystem's existence or
/// access checks. The executable identity and effective config select the
/// same mapping for the project picker, copy preflight and local explorer.
pub(super) fn cached_mapping<E>(
    exe: &Path, path: &Path, encoding: &Option<String>, to_display: bool,
    compute: impl FnOnce() -> Result<PathBuf, E>,
) -> Result<PathBuf, E> {
    let key = (|| Some(MappingKey {
        program: rclone::stamp(exe).ok()?,
        config: rclone::config_key(exe, &rclone::Env::new())?,
        encoding: encoding.clone(), to_display, path:path.to_owned(),
    }))();
    let Some(key) = key else { return compute(); };
    let slot = {
        let mut cache = MAPPINGS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = cache.iter().position(|(k, _)| k == &key) {
            let item = cache.remove(i).unwrap();
            let slot = Arc::clone(&item.1);
            cache.push_back(item);
            slot
        } else {
            while cache.len() >= 512 {
                let Some(i) = cache.iter().position(|(_, slot)| Arc::strong_count(slot) == 1)
                    else { drop(cache); return compute(); };
                cache.remove(i);
            }
            let slot = Arc::new(Mutex::new(None));
            cache.push_back((key, Arc::clone(&slot)));
            slot
        }
    };
    // Only callers of this exact mapping wait for its cold probe; unrelated
    // directories and encodings can still run concurrently.
    let mut value = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(result) = value.as_ref() { return Ok(result.clone()); }
    let result = compute()?;
    *value = Some(result.clone());
    Ok(result)
}

pub(super) fn probe_command(exe: &Path, dir: &Path, args: &[&str], encoding: Option<&str>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir)
        .env_remove("RCLONE_LOCAL_ENCODING")
        .env_remove("RCLONE_CONFIG_LOCAL_ENCODING")
        .args(args)
        .args(["--config", if cfg!(windows) { "NUL" } else { "/dev/null" }]);
    if let Some(value) = encoding {
        cmd.args(["--local-encoding", value]);
    }
    cmd.arg("--");
    cmd
}

pub(super) fn local_with_encoding(exe: &Path, path: &Path, encoding: Option<String>) -> Option<PathBuf> {
    let plain = |name: &OsStr| {
        if encoding.is_none() { native::plain_local_path(Path::new(name)) }
        else { stable_name(name) }
    };
    if path.components().all(|p| !matches!(p, Component::Normal(n) if !plain(n))) {
        return Some(path.into());
    }
    cached_mapping(exe, path, &encoding, false, || {
        decode_with_encoding(exe, path, encoding.as_deref(), plain).ok_or(())
    }).ok()
}

fn decode_with_encoding(
    exe: &Path, path: &Path, encoding: Option<&str>, plain: impl Fn(&OsStr) -> bool,
) -> Option<PathBuf> {
    let has = |flag| encoding.is_none_or(|s| s.split(',').any(|v| v.trim() == flag));
    let mut probe = PathBuf::from("probe");
    for part in path.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        if plain(name) {
            continue;
        }
        let name = name.to_str()?;
        // Never let a custom encoder turn one component into a directory
        // separator or a traversal; no such name is handed to the probe.
        if name.contains(['/', '\0'])
            || (!has("Slash") && name.contains('／'))
            || (!has("Dot") && name.chars().all(|c| matches!(c, '．' | '‛' | '.' | ' ')))
        {
            return None;
        }
        #[cfg(windows)]
        {
            let stem = name.split('.').next()?.trim_end().to_ascii_uppercase();
            if name.contains([':', '\\']) || windows_device(&stem) {
                return None;
            }
        }
        probe.push(name);
    }
    let temp = tempfile::tempdir().ok()?;
    let mut command = probe_command(exe, temp.path(), &["mkdir", "--dry-run=false"], encoding);
    crate::node::update::output(command.arg(&probe), 5, 4096).ok()?;

    let mut parent = temp.path().join("probe");
    let mut physical = PathBuf::new();
    for part in path.components() {
        if !matches!(part, Component::Normal(name) if !plain(name)) {
            physical.push(part.as_os_str());
            continue;
        }
        let mut entries = fs::read_dir(&parent).ok()?;
        let entry = entries.next()?.ok()?;
        if entries.next().is_some() {
            return None;
        }
        parent = entry.path();
        let metadata = parent.symlink_metadata().ok()?;
        if !metadata.is_dir() || !batch::ordinary(&metadata) {
            return None;
        }
        physical.push(entry.file_name());
    }
    Some(physical)
}

#[cfg(test)]
mod mapping_tests {
    use super::*;

    #[test]
    fn windows_devices_with_suffixes_are_rejected_by_mkdir_and_archive() {
        for (name, allowed) in [
            ("con .log",false), ("conın$",false), ("CoM¹.txt",false), ("LPT9",false),
            ("COM10.txt",true), ("lpt0",true), ("conference",true),
        ] {
            assert_eq!(super::super::child_name(name, true).is_ok(), allowed, "{name}");
            assert_eq!(batch::portable_name(name), allowed, "{name}");
        }
        assert!(super::super::child_name("CoM¹.txt", false).is_ok());
    }

    #[test]
    fn concurrent_cold_mapping_runs_one_probe() {
        use std::sync::{Barrier, atomic::{AtomicUsize, Ordering}};
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join("rclone");
        fs::write(&exe, b"fixture concurrent").unwrap();
        let calls = AtomicUsize::new(0);
        let start = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let (exe, calls, start) = (&exe, &calls, &start);
                scope.spawn(move || {
                    start.wait();
                    let result = cached_mapping(exe, Path::new("special‛name"), &None, false, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Ok::<_, ()>(PathBuf::from("decoded"))
                    }).unwrap();
                    assert_eq!(result, PathBuf::from("decoded"));
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn mapping_cache_uses_direction_encoding_and_executable_identity() {
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join("rclone");
        fs::write(&exe, b"fixture").unwrap();
        let path = Path::new("special‛name");
        let encoding = Some("Slash,Dot".into());
        let result = || Ok::<_, ()>(PathBuf::from("decoded"));
        assert_eq!(cached_mapping(&exe,path,&encoding,false,result).unwrap(), PathBuf::from("decoded"));
        assert_eq!(cached_mapping(&exe,path,&encoding,false,|| Err::<PathBuf,_>(())).unwrap(), PathBuf::from("decoded"));
        assert!(cached_mapping(&exe,path,&encoding,true,|| Err::<PathBuf,_>(())).is_err());
        assert!(cached_mapping(&exe,path,&None,false,|| Err::<PathBuf,_>(())).is_err());
        fs::write(&exe, b"new fixture version").unwrap();
        assert!(cached_mapping(&exe,path,&encoding,false,|| Err::<PathBuf,_>(())).is_err());
        assert_eq!(cached_mapping(&exe,path,&encoding,false,result).unwrap(), PathBuf::from("decoded"));
    }
}
