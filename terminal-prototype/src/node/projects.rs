//! Project definitions belong to the fabric. Key snapshots by this installation's
//! enrollment, which survives legacy domain unions and rotates on a fresh join.
use super::{mesh, private_directory};
use sha2::{Digest, Sha256};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    projects: BTreeMap<String, Project>,
}

pub(super) struct CatalogSnapshot {
    pub table: Catalog,
    pub digest: String,
}
impl CatalogSnapshot {
    fn new(table: Catalog) -> Result<Arc<Self>> {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &table)?;
        let digest = format!("{:x}", hash.finalize());
        Ok(Arc::new(Self { table, digest }))
    }
}
struct CachedCatalog {
    path: PathBuf,
    stamp: super::FileStamp,
    data: Arc<CatalogSnapshot>,
}
static CACHE: Mutex<Option<CachedCatalog>> = Mutex::new(None);

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    name: Record<String>,
    directories: BTreeMap<String, Record<Directory>>,
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<T> {
    revision: u64,
    writer: String,
    value: Option<T>,
}

impl<T: Ord> Record<T> {
    fn new(writer: &str, value: T) -> Self {
        Self {
            revision: 1,
            writer: writer.to_owned(),
            value: Some(value),
        }
    }

    fn set(&mut self, writer: &str, value: Option<T>) -> Result<bool> {
        if self.value == value { return Ok(false); }
        ensure!(self.value.is_some(), "登记已经删除。");
        self.revision = self.revision.checked_add(1).context("登记版本溢出。")?;
        self.writer = writer.to_owned();
        self.value = value;
        Ok(true)
    }

    fn merge(&mut self, other: Self) -> bool {
        // IDs are never reused. A deletion wins even over an offline edit
        // with a later revision. Concurrent live edits use the writer as a tie-break.
        if (other.value.is_none(), &other) > (self.value.is_none(), &*self) {
            *self = other;
            return true;
        }
        false
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.revision > 0 && hex_id(&self.writer, 64),
            "登记版本无效。"
        );
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    device_id: String,
    member: String,
    incarnation: String,
    path: String,
}

fn hex_id(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn registration_id(v: &Value, kind: &str, project: &str, writer: &str) -> Result<String> {
    if let Some(key) = v.get("request_id") {
        let key = key.as_str().filter(|s| hex_id(s, 32)).context("登记请求编号无效。")?;
        let hash = Sha256::digest(serde_json::to_vec(&("weviar-registration-v1", writer, kind, project, key))?);
        return Ok(hash[..16].iter().map(|b| format!("{b:02x}")).collect());
    }
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().with_context(|| format!("缺少字段 {key}。"))
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 1024 && !name.chars().any(char::is_control)
}

fn valid_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.len() <= 32768
        && !path.contains('\0')
        && (path.starts_with('/')
            || path.starts_with(r"\\")
            || (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'/' | b'\\')))
}

impl Directory {
    fn from_request(v: &Value, local: &mesh::Profile, members: &[mesh::Profile]) -> Result<Self> {
        let endpoint = field(v, "device_id")?;
        let p = members
            .iter()
            .find(|p| p.endpoint == endpoint)
            .context("目录设备已退出织域。")?;
        ensure!(
            v.get("member").is_none_or(|m| m == p.member.as_str())
                && v.get("incarnation")
                    .is_none_or(|i| i == p.incarnation.as_str()),
            "目录设备身份已变化。"
        );
        let path = field(v, "path")?;
        ensure!(valid_path(path) && (!local.same_enrollment(p) || Path::new(path).is_absolute()),
            "请输入目录所属设备上的绝对路径。");
        Ok(Self {
            device_id: endpoint.to_owned(),
            member: p.member.clone(),
            incarnation: p.incarnation.clone(),
            path: path.to_owned(),
        })
    }

    fn matches(&self, p: &mesh::Profile) -> bool {
        self.device_id == p.endpoint && self.member == p.member && self.incarnation == p.incarnation
    }
}

impl Catalog {
    // Bound individual rows (including JSON escaping of the longest path).
    // There is no whole-table frame limit that concurrent offline additions
    // could exceed when two individually valid tables merge.
    pub(super) fn send(&self, output: &mut impl Write) -> Result<()> {
        fn row(out: &mut impl Write, value: impl Serialize) -> Result<()> {
            serde_json::to_writer(&mut *out, &value)?;
            out.write_all(b"\n")?;
            Ok(())
        }
        let mut out = BufWriter::new(output);
        row(&mut out, self.projects.len())?;
        for (pid, project) in &self.projects {
            row(&mut out, (pid, &project.name, project.directories.len()))?;
            for (did, dir) in &project.directories {
                row(&mut out, (did, dir))?;
            }
        }
        out.flush()?;
        Ok(())
    }

    pub(super) fn receive(input: &mut impl Read) -> Result<Self> {
        fn row<T: serde::de::DeserializeOwned>(input: &mut impl BufRead) -> Result<T> {
            let mut bytes = Vec::new();
            input.take(256 << 10).read_until(b'\n', &mut bytes)?;
            ensure!(bytes.last() == Some(&b'\n'), "项目同步记录过长或传输中断。");
            Ok(serde_json::from_slice(&bytes)?)
        }
        let mut input = BufReader::new(input);
        let mut table = Self::default();
        for _ in 0..row::<usize>(&mut input)? {
            let (pid, name, count): (String, Record<String>, usize) = row(&mut input)?;
            let mut directories = BTreeMap::new();
            for _ in 0..count {
                let (id, record) = row(&mut input)?;
                ensure!(directories.insert(id, record).is_none(), "重复的目录登记。");
            }
            ensure!(
                table
                    .projects
                    .insert(pid, Project { name, directories })
                    .is_none(),
                "重复的项目登记。"
            );
        }
        table.validate()?;
        Ok(table)
    }

    fn load(state: &Path, local: &mesh::Profile) -> Result<Arc<CatalogSnapshot>> {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        Self::load_cached(state, local, &mut cache)
    }

    fn load_cached(state: &Path, local: &mesh::Profile, cache: &mut Option<CachedCatalog>) -> Result<Arc<CatalogSnapshot>> {
        let path = state.join("projects").join(format!("{}.json", local.member));
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) => {
                if cache.as_ref().is_some_and(|c| c.path == path) { *cache = None; }
                if e.kind() == std::io::ErrorKind::NotFound {
                    return CatalogSnapshot::new(Self::default());
                }
                return Err(e.into());
            }
        };
        let stamp = super::snapshot_stamp(&file);
        if let Some(c) = cache.as_ref().filter(|c| c.path == path && Some(c.stamp) == stamp) {
            return Ok(Arc::clone(&c.data));
        }
        if cache.as_ref().is_some_and(|c| c.path == path) { *cache = None; }
        let table: Self = serde_json::from_reader(BufReader::new(file))?;
        table.validate()?;
        let data = CatalogSnapshot::new(table)?;
        if let Some(stamp) = stamp {
            *cache = Some(CachedCatalog {path, stamp, data: Arc::clone(&data)});
        }
        Ok(data)
    }

    fn save(&self, state: &Path, local: &mesh::Profile) -> Result<()> {
        let directory = state.join("projects");
        private_directory(&directory)?;
        let path = directory.join(format!("{}.json", local.member));
        mesh::durable_replace(&path, &serde_json::to_vec(self)?)?;
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_some_and(|c| c.path == path) { *cache = None; }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        for (pid, p) in &self.projects {
            p.name.validate()?;
            ensure!(
                hex_id(pid, 32) && p.name.value.as_deref().is_none_or(valid_name),
                "项目登记无效。"
            );
            ensure!(
                p.name.value.is_some() || p.directories.is_empty(),
                "已删除项目包含目录登记。"
            );
            for (did, d) in &p.directories {
                d.validate()?;
                ensure!(
                    hex_id(did, 32)
                        && d.value.as_ref().is_none_or(|d| hex_id(&d.device_id, 64)
                            && hex_id(&d.member, 64)
                            && hex_id(&d.incarnation, 32)
                            && valid_path(&d.path)),
                    "项目目录登记无效。"
                );
            }
        }
        Ok(())
    }

    fn merge(&mut self, incoming: Self) -> bool {
        let mut changed = false;
        for (id, remote) in incoming.projects {
            use std::collections::btree_map::Entry;
            match self.projects.entry(id) {
                Entry::Vacant(entry) => {
                    entry.insert(remote);
                    changed = true;
                }
                Entry::Occupied(mut entry) => {
                    let project = entry.get_mut();
                    changed |= project.name.merge(remote.name);
                    if project.name.value.is_none() {
                        project.directories.clear();
                    } else {
                        for (did, dir) in remote.directories {
                            match project.directories.entry(did) {
                                Entry::Vacant(entry) => {
                                    entry.insert(dir);
                                    changed = true;
                                }
                                Entry::Occupied(mut entry) => { changed |= entry.get_mut().merge(dir); }
                            }
                        }
                    }
                }
            }
        }
        changed
    }

    fn edit(
        &mut self,
        action: &str,
        v: &Value,
        local: &mesh::Profile,
        members: &[mesh::Profile],
    ) -> Result<(Value, bool)> {
        let writer = &local.member;
        let mut changed = true;
        let name = || -> Result<String> {
            let name = field(v, "name")?.trim();
            ensure!(valid_name(name), "项目名称无效。");
            Ok(name.to_owned())
        };
        if action == "project-create" {
            let pid = registration_id(v, "project", "", writer)?;
            let did = registration_id(v, "directory", &pid, writer)?;
            let name = name()?;
            let source = Directory::from_request(v, local, members)?;
            if let Some(previous) = self.projects.get(&pid) {
                changed = false;
                ensure!(previous.name.value.as_ref() == Some(&name)
                    && previous.directories.get(&did).and_then(|d| d.value.as_ref()) == Some(&source),
                    "此创建请求的登记已变化或删除，请刷新项目。");
            } else {
                self.projects.insert(pid.clone(), Project {
                    name: Record::new(writer, name),
                    directories: BTreeMap::from([(did.clone(), Record::new(writer, source))]),
                });
            }
            return Ok((json!({"project_id":pid, "directory_id":did}), changed));
        }
        let pid = field(v, "project_id")?;
        let p = self.projects.get_mut(pid).context("项目已删除或不存在。")?;
        let mut result = json!({"project_id":pid});
        ensure!(action == "project-remove" || p.name.value.is_some(), "项目已删除。");
        match action {
            "project-rename" => changed = p.name.set(writer, Some(name()?))?,
            "project-remove" => {
                changed = p.name.set(writer, None)?;
                p.directories.clear();
            }
            "project-directory-add" => {
                let did = registration_id(v, "directory", pid, writer)?;
                let source = Directory::from_request(v, local, members)?;
                if let Some(previous) = p.directories.get(&did) {
                    changed = false;
                    ensure!(previous.value.as_ref() == Some(&source), "此目录登记已变化或删除，请刷新项目。");
                } else {
                    p.directories.insert(did.clone(), Record::new(writer, source));
                }
                result["directory_id"] = did.into();
            }
            "project-directory-update" | "project-directory-remove" => {
                let did = field(v, "directory_id")?;
                let source = if action == "project-directory-update" {
                    Some(Directory::from_request(v, local, members)?)
                } else {
                    ensure!(
                        p.directories.get(did).is_some_and(|d| d.value.is_none())
                            || p.directories.values().filter(|d| d.value.is_some()).take(2).count() > 1,
                        "项目至少需要一个目录，如要移除最后的目录请删除项目。"
                    );
                    None
                };
                changed = p.directories
                    .get_mut(did)
                    .context("找不到项目目录。")?
                    .set(writer, source)?;
                result["directory_id"] = did.into();
            }
            _ => bail!("未知项目操作。"),
        }
        Ok((result, changed))
    }
}

fn enrolled(state: &Path) -> Result<(mesh::Profile, Vec<mesh::Profile>)> {
    let local = mesh::current_profile(state)?.context("请先创建或加入织域。")?;
    let active = mesh::active(state)?;
    ensure!(
        active.iter().any(|p| p.same_enrollment(&local)),
        "本机没有有效的织域成员身份。"
    );
    Ok((local, active))
}

pub(super) fn local_directories(state: &Path) -> Result<Vec<String>> {
    let _guard = mesh::lock(state)?;
    let (local, _) = enrolled(state)?;
    let catalog = Catalog::load(state, &local)?;
    Ok(catalog.table.projects.values().filter(|p| p.name.value.is_some())
        .flat_map(|p| p.directories.values()).filter_map(|d| d.value.as_ref())
        .filter(|d| d.matches(&local)).map(|d| d.path.clone()).collect())
}

pub(super) fn edit(state: &Path, action: &str, v: &Value) -> Result<(Value, bool)> {
    let _guard = mesh::lock(state)?;
    let (local, active) = enrolled(state)?;
    ensure!(v.get("local_incarnation").is_none_or(|id| id == local.incarnation.as_str()),
        "本机入域身份已变化，请刷新项目。");
    let mut table = Catalog::load(state, &local)?.table.clone();
    let (result, changed) = table.edit(action, v, &local, &active)?;
    if changed { table.save(state, &local)?; }
    Ok((result, changed))
}

pub(super) fn list(state: &Path, peers: &[Value], local_name: &str, selected: Option<&str>) -> Result<Value> {
    let guard = mesh::lock(state)?;
    let empty = || json!({"projects":[],"devices":[],"local_device_id":null});
    let Some((_, active, history, _)) = mesh::roster(state)? else {
        return Ok(empty());
    };
    let Some(local) = mesh::current_profile(state)?
        .filter(|local| active.iter().any(|profile| profile.same_enrollment(local))) else {
        return Ok(empty());
    };
    let table = Catalog::load(state, &local)?;
    drop(guard);

    let device = |p: &mesh::Profile| {
        let own = p.same_enrollment(&local);
        let peer = peers.iter().find(|row| {
            row["endpoint"] == p.endpoint.as_str()
                && row["mesh_member"] == p.member.as_str()
                && row["mesh_incarnation"] == p.incarnation.as_str()
        });
        let name = if own {
            Some(local_name)
        } else {
            peer.and_then(|r| r["last_node"]["name"].as_str())
        }
        .filter(|s| !s.is_empty())
        .unwrap_or(&p.name);
        let platform = if own {
            Some(if cfg!(target_os = "macos") {
                "darwin"
            } else {
                std::env::consts::OS
            })
        } else {
            peer.and_then(|r| r["last_node"]["platform"].as_str())
        };
        // The matching probe identifies the device for this enrollment.
        // Browsing and management check the live connection when invoked.
        json!({"platform":platform,"device_id":p.endpoint, "device_name":name, "member":p.member, "incarnation":p.incarnation,
            "available":own || peer.is_some_and(|r| r["confirmed_via"].is_string() ||
                (!super::peers::stale(r,120) && r["result"]["node"]["endpoint"] == p.endpoint.as_str()))})
    };
    let devices: Vec<_> = active.iter().map(device).collect();
    let projects: Vec<_> = table.table.projects.iter().filter_map(|(id,p)| {
        if selected.is_some_and(|pid| pid != id) { return None; }
        let name = p.name.value.as_ref()?;
        let directories: Vec<_> = p.directories.iter().filter_map(|(did,record)| {
            let d = record.value.as_ref()?;
            let current = devices.iter().find(|v| v["device_id"] == d.device_id.as_str()
                && v["member"] == d.member.as_str() && v["incarnation"] == d.incarnation.as_str());
            let label = current.and_then(|v| v["device_name"].as_str())
                .or_else(|| history.iter().find(|p| d.matches(p)).map(|p|p.name.as_str()))
                .unwrap_or(&d.device_id);
            let online = current.is_some_and(|v| v["available"] == true);
            let accessible = d.matches(&local).then(|| Path::new(&d.path).is_absolute() && Path::new(&d.path).is_dir());
            Some(json!({"id":did,"device_id":d.device_id,"member":d.member,"incarnation":d.incarnation,
                "device_name":label,"path":d.path,"active":current.is_some(),"device_online":online,
                "path_available":accessible,"available":online && accessible.unwrap_or(true)}))
        }).collect();
        // Disconnected members can each remove a different penultimate
        // directory. Preserve the project and both removals; a concurrent
        // addition or a later explicit registration restores normal use.
        Some(json!({"id":id,"name":name,"needs_directory":directories.is_empty(),"directories":directories}))
    }).collect();
    Ok(json!({"projects":projects,"devices":devices,"local_device_id":local.endpoint}))
}

fn authorized(state: &Path, local: &mesh::Profile, peer: &mesh::Profile) -> Result<File> {
    let guard = mesh::lock(state)?;
    ensure!(mesh::enrollments_active(state, local, peer)?, "项目同步的成员身份已失效。");
    Ok(guard)
}

pub(super) fn snapshot(state: &Path, local: &mesh::Profile, peer: &mesh::Profile) -> Result<Arc<CatalogSnapshot>> {
    let _guard = authorized(state, local, peer)?;
    Catalog::load(state, local)
}

pub(super) fn incorporate(state: &Path, local: &mesh::Profile, peer: &mesh::Profile, incoming: Catalog) -> Result<bool> {
    let _guard = authorized(state, local, peer)?;
    let mut table = Catalog::load(state, local)?.table.clone();
    let changed = table.merge(incoming);
    if changed { table.save(state, local)?; }
    Ok(changed)
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    #[test]
    fn catalog_snapshot_reuses_digest_and_observes_external_replacement() {
        let state = tempfile::tempdir().unwrap();
        let local = mesh::Profile {
            endpoint:"a".repeat(64), member:"b".repeat(64), incarnation:"c".repeat(32),
            ssh_access:Some(mesh::SshAccess {user:"fixture".into(), control_port:18769, public_key:String::new(),
                host_keys:vec![]}), native_access:None, name:"fixture".into(),
        };
        let id = "d".repeat(32);
        let mut catalog = Catalog::default();
        catalog.projects.insert(id.clone(), Project {
            name: Record::new(&local.member, "first".into()), directories:BTreeMap::new(),
        });
        catalog.save(state.path(), &local).unwrap();
        // Other mesh tests exercise distinct state directories in parallel.
        // Test the actual cache implementation with its own single-entry slot.
        let mut cache = None;
        let first = Catalog::load_cached(state.path(), &local, &mut cache).unwrap();
        let next = Catalog::load_cached(state.path(), &local, &mut cache).unwrap();
        assert!(Arc::ptr_eq(&first, &next));
        assert_eq!(first.digest, format!("{:x}", Sha256::digest(serde_json::to_vec(&catalog).unwrap())));
        catalog.projects.get_mut(&id).unwrap().name.set(&local.member, Some("other".into())).unwrap();
        let path = state.path().join("projects").join(format!("{}.json", local.member));
        mesh::durable_replace(&path, &serde_json::to_vec(&catalog).unwrap()).unwrap();
        let changed = Catalog::load_cached(state.path(), &local, &mut cache).unwrap();
        assert_ne!(first.digest, changed.digest);
        assert_eq!(changed.table.projects[&id].name.value.as_deref(), Some("other"));
        assert_eq!(first.table.projects[&id].name.value.as_deref(), Some("first"));
        mesh::durable_replace(&path, b"invalid json").unwrap();
        assert!(Catalog::load_cached(state.path(), &local, &mut cache).is_err());
        assert!(cache.is_none());
        std::fs::remove_file(path).unwrap();
        assert!(Catalog::load_cached(state.path(), &local, &mut cache).unwrap().table.projects.is_empty());
    }
}
