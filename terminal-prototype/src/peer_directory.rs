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
// A reserved directory-only capability preserves the v1 wire format and digest.
// Retirement is discovery metadata, never an SSH authorization decision.
pub const RETIRED: &str = "directory.retired.v1";
pub fn is_retired(row: &Value) -> bool {
    row["revision"].as_u64()==Some(MAX_REV) && row["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|c|c==RETIRED))
}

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
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b':' | b'-')
        })
}

impl Record {
    fn retired(&self) -> bool {
        self.revision == MAX_REV && self.capabilities.iter().any(|c| c == RETIRED)
    }

    pub fn parse(v: &Value, id: &str, revision: u64) -> Option<Self> {
        let name = v["name"].as_str()?;
        let platform = v["platform"].as_str()?;
        if !identifier(id)
            || !matches!(platform, "linux" | "windows" | "darwin")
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
        if row.id == owner || (protected.contains(row.id.as_str()) && !row.retired()) {
            continue;
        }
        if let Some(previous) = rows.get(&row.id) {
            if previous.retired() || (!row.retired() && previous.revision >= row.revision) {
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

    pub fn retire(&mut self, id: &str) -> Result<(), &'static str> {
        let row = self.rows.get_mut(id).ok_or("共享目录中没有此设备。")?;
        row.capabilities = vec![RETIRED.into()];
        row.revision = MAX_REV;
        self.published = false;
        Ok(())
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
            own.revision = previous.filter(|v| !v.retired()).map_or(0, |v| v.revision.min(MAX_REV - 1));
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
            if !previous.is_some_and(Record::retired) && previous != Some(&trusted) {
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
mod retirement_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retirement_survives_gossip_direct_probe_and_restart() {
        let id = "b".repeat(64);
        let owner = "a".repeat(64);
        let local = json!({"name":"local","platform":"linux","capabilities":[]});
        let peer = json!({"id":id,"name":"old","platform":"linux","capabilities":["terminal.ssh"],"revision":1});
        let mut dir = Directory::from_records(&[peer.clone()]);
        dir.retire(&id).unwrap();
        let rows = serde_json::to_value(dir.snapshot(true).rows).unwrap();
        let mut other = Directory::from_records(&[peer.clone()]);
        other.apply(&local,&owner,&[id.clone()],Some(&rows),Some((&id,&peer))).unwrap();
        assert!(other.get(&id).unwrap().retired());
        let saved = serde_json::to_value(other.snapshot(true).rows).unwrap();
        let mut restored = Directory::from_records(saved.as_array().unwrap());
        restored.apply(&local,&owner,&[],Some(&json!([peer])),None).unwrap();
        assert!(restored.get(&id).unwrap().retired());
    }
}
