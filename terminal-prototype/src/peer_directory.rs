//! Public device metadata, separate from authenticated SSH pairing state.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

mod ffi;
const LIMIT: usize = 512;
const MAX_REV: u64 = (1 << 53) - 1;

// Keep fields in canonical sort order used by deployed nodes' digest.
#[derive(Clone, Deserialize, Serialize, Eq, PartialEq, Debug)]
pub struct Record {
    pub capabilities: Vec<String>,
    pub id: String,
    pub name: String,
    pub platform: String,
    pub revision: u64,
}

fn identifier(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn capability(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b':' | b'-' | b'_')
        })
}

impl Record {
    pub fn parse(v: &Value, id: &str, revision: u64) -> Option<Self> {
        let name = v["name"].as_str()?;
        let platform = v["platform"].as_str()?;
        if !identifier(id)
            || !matches!(platform, "linux" | "windows" | "darwin" | "android")
            || revision > MAX_REV
            || name.chars().any(|c| c < ' ' || c == '\x7f')
            || name.trim().chars().count() > 80
        {
            return None;
        }
        let items = v["capabilities"].as_array()?;
        if items.len() > 48 {
            return None;
        }
        let mut caps = Vec::with_capacity(items.len());
        for item in items {
            let cap = item.as_str()?;
            if !capability(cap) {
                return None;
            }
            caps.push(cap.to_owned());
        }
        caps.sort_unstable();
        caps.dedup();
        let name = name.trim();
        Some(Self {
            capabilities: caps,
            id: id.into(),
            name: if name.is_empty() { &id[..12] } else { name }.into(),
            platform: platform.into(),
            revision,
        })
    }
    fn incoming(v: &Value) -> Option<Self> {
        Self::parse(v, v["id"].as_str()?, v["revision"].as_u64()?)
    }
}

type Rows = BTreeMap<String, Record>;

fn oldest(rows: &Rows, allowed: impl Fn(&str) -> bool) -> Option<(&str, u64)> {
    rows.iter()
        .filter(|(id, _)| allowed(id))
        .map(|(id, row)| (id.as_str(), row.revision))
        .min_by_key(|(id, rev)| (*rev, *id))
}

fn merge(
    rows: &mut Rows,
    items: impl Iterator<Item = Record>,
    owner: &str,
    protected: &HashSet<&str>,
) -> bool {
    let mut changed = false;
    for row in items {
        if row.id == owner || protected.contains(row.id.as_str()) {
            continue;
        }
        if let Some(previous) = rows.get(&row.id) {
            if previous.revision >= row.revision {
                continue;
            }
        } else if rows.len() >= LIMIT {
            let Some((id, revision)) = oldest(rows, |id| id != owner && !protected.contains(id))
            else {
                continue;
            };
            if (row.revision, row.id.as_str()) <= (revision, id) {
                continue;
            }
            let id = id.to_owned();
            rows.remove(&id);
        }
        rows.insert(row.id.clone(), row);
        changed = true;
    }
    changed
}

#[derive(Default)]
pub struct Directory {
    rows: Rows,
    published: bool,
}

#[derive(Serialize)]
pub struct Snapshot<'a> {
    pub rows: Vec<&'a Record>,
    pub digest: String,
    pub changed: bool,
}

impl Directory {
    pub fn get(&self, id: &str) -> Option<&Record> {
        self.rows.get(id)
    }

    /// Retirement history lives outside the bounded v1 discovery directory.
    /// The owning node always retains its own live metadata.
    pub fn remove_retired(&mut self, retired: &std::collections::BTreeSet<String>, owner: &str) -> bool {
        let before = self.rows.len();
        self.rows.retain(|id, _| id == owner || !retired.contains(id));
        let changed = self.rows.len() != before;
        if changed { self.published = false; }
        changed
    }

    pub fn from_records(records: &[Value]) -> Self {
        let mut dir = Self::default();
        merge(
            &mut dir.rows,
            records.iter().take(LIMIT).filter_map(Record::incoming),
            "",
            &HashSet::new(),
        );
        dir
    }

    /// Rehydrate last directly observed metadata without ever granting SSH access.
    pub fn restore_peers(&mut self, records: &[Value], owner: &str) -> bool {
        merge(
            &mut self.rows,
            records.iter().take(LIMIT).filter_map(Record::incoming),
            owner,
            &HashSet::new(),
        )
    }

    pub fn snapshot(&self, changed: bool) -> Snapshot<'_> {
        let rows: Vec<_> = self.rows.values().collect();
        // Python's protocol uses json.dumps(..., sort_keys=True, ensure_ascii=True).
        let utf8 = serde_json::to_string(&rows).expect("serializable records");
        let mut canonical = String::with_capacity(utf8.len());
        for c in utf8.chars() {
            if c.is_ascii() {
                canonical.push(c);
            } else {
                for unit in c.encode_utf16(&mut [0; 2]).iter() {
                    let _ = write!(canonical, "\\u{unit:04x}");
                }
            }
        }
        let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        Snapshot {
            rows,
            digest,
            changed,
        }
    }

    /// Validate the envelope and directly authenticated record before mutating
    /// the directory. The caller persists this exact snapshot and digest.
    pub fn apply(
        &mut self,
        local: &Value,
        owner: &str,
        protected: &[String],
        incoming: Option<&Value>,
        direct: Option<(&str, &Value)>,
    ) -> Result<Option<Snapshot<'_>>, &'static str> {
        let batch = match incoming {
            None => &[][..],
            Some(Value::Array(items)) if items.len() <= LIMIT => items.as_slice(),
            _ => return Err("共享目录无效。"),
        };
        let protected: HashSet<_> = protected.iter().map(String::as_str).collect();
        let direct = direct
            .map(|(id, node)| Record::parse(node, id, 0).ok_or("直接验证的节点记录无效。"))
            .transpose()?;
        let mut changed = false;
        if identifier(owner) {
            let mut own = Record::parse(local, owner, 0).ok_or("本机节点记录无效。")?;
            let previous = self.rows.get(owner);
            own.revision = previous.map_or(0, |v| v.revision);
            if previous != Some(&own) {
                if previous.is_none() && self.rows.len() >= LIMIT {
                    if let Some((old, _)) = oldest(&self.rows, |_| true) {
                        let old = old.to_owned();
                        self.rows.remove(&old);
                    }
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                own.revision = now.max(own.revision + 1);
                self.rows.insert(owner.into(), own);
                changed = true;
            }
        }
        changed |= merge(
            &mut self.rows,
            batch.iter().filter_map(Record::incoming),
            owner,
            &protected,
        );
        if let Some(mut trusted) = direct {
            let mut incoming = Rows::new();
            merge(
                &mut incoming,
                batch.iter().filter_map(Record::incoming),
                "",
                &HashSet::new(),
            );
            let previous = self.rows.get(&trusted.id);
            trusted.revision = incoming
                .get(&trusted.id)
                .or(previous)
                .map_or(0, |r| r.revision);
            if previous != Some(&trusted) {
                let present = previous.is_some();
                if !present && self.rows.len() >= LIMIT {
                    if let Some((old, _)) =
                        oldest(&self.rows, |id| id != owner && !protected.contains(id))
                    {
                        let old = old.to_owned();
                        self.rows.remove(&old);
                    }
                }
                if present || self.rows.len() < LIMIT {
                    self.rows.insert(trusted.id.clone(), trusted);
                    changed = true;
                }
            }
            if let (Some(own), Some(echo)) = (self.rows.get_mut(owner), incoming.get(owner)) {
                if own.revision <= echo.revision && echo.revision < MAX_REV - 1 && own != echo {
                    own.revision = echo.revision + 1;
                    changed = true;
                }
            }
        }
        if changed || !self.published {
            self.published = true;
            Ok(Some(self.snapshot(changed)))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod native_platform_tests {
    use super::*;
    #[test]
    fn android_is_a_supported_directory_platform() {
        let id = "ab".repeat(32);
        let value = serde_json::json!({"name":"Synthetic phone","platform":"android","capabilities":["device.status"]});
        let record = Record::parse(&value, &id, 1).unwrap();
        assert_eq!(record.platform, "android");
        assert_eq!(record.capabilities, vec!["device.status"]);
        let mut unknown = value;
        unknown["platform"] = "made-up-platform".into();
        assert!(Record::parse(&unknown, &id, 1).is_none());
    }
}
