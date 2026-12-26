
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs::File, io::{Read, ErrorKind}, path::Path, sync::Mutex};

pub const CAPABILITY: &str = "node.external-tools.v1";
const FILE: &str = "external-tools.json";
const MAX_TOOLS: usize = 64;
const MAX_BYTES: u64 = 512 * 1024;
// One resident node owns the account's private state. Serialize read/modify/write
// through its existing atomic state writer; never execute a registered command.
static REGISTRY: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Availability {
    #[default]
    Unknown,
    Available,
    Unavailable,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Tool {
    id: String,
    name: String,
    description: String,
    invocation: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    skill: String,
    #[serde(default)]
    availability: Availability,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    tool: Tool,
    updated_at: i64,
    // A registration asserts an observation; it is not a live health probe.
    availability_reported_at: Option<i64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    revision: u64,
    tools: Vec<Entry>,
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(!id.is_empty() && id.len() <= 64
        && id.bytes().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.')),
        "工具 ID 须为 1–64 字节小写字母、数字、点、下划线或短横线，且以字母或数字开头。");
    Ok(())
}

fn validate_text(value: &str, label: &str, max: usize, required: bool) -> Result<()> {
    ensure!(value.len() <= max && !value.chars().any(char::is_control)
        && (!required || !value.trim().is_empty()), "{label}无效或过长。");
    Ok(())
}

fn validate(tool: &Tool) -> Result<()> {
    validate_id(&tool.id)?;
    validate_text(&tool.name, "工具名称", 128, true)?;
    validate_text(&tool.description, "工具用途", 1024, true)?;
    validate_text(&tool.invocation, "调用说明", 2048, true)?;
    validate_text(&tool.version, "版本", 128, false)?;
    validate_text(&tool.skill, "Skill 位置", 1024, false)?;
    Ok(())
}

fn load(state: &Path) -> Result<State> {
    let path = state.join(FILE);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(e.into()),
    };
    let mut data = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= MAX_BYTES, "外部工具登记文件过大。");
    let registry: State = serde_json::from_slice(&data).context("外部工具登记文件无效，未修改。")?;
    ensure!(registry.tools.len() <= MAX_TOOLS, "外部工具登记数量超限。");
    let mut ids = std::collections::BTreeSet::new();
    for entry in &registry.tools {
        validate(&entry.tool)?;
        ensure!(ids.insert(entry.tool.id.as_str()), "外部工具登记 ID 重复。");
        ensure!(matches!(entry.tool.availability, Availability::Unknown) == entry.availability_reported_at.is_none(),
            "外部工具登记状态与记录时间不匹配。");
    }
    Ok(registry)
}

fn save(state: &Path, registry: &State) -> Result<()> {
    let value = serde_json::to_value(registry)?;
    ensure!(serde_json::to_vec(&value)?.len() as u64 + 1 <= MAX_BYTES, "外部工具登记文件过大。");
    super::super::write_json(&state.join(FILE), &value)
}

fn exact_fields(v: &Value, keys: &[&str]) -> Result<()> {
    ensure!(v.as_object().is_some_and(|o| o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k))),
        "外部工具登记参数不匹配。");
    Ok(())
}

fn wanted_revision(p: &Value, registry: &State) -> Result<()> {
    ensure!(p["revision"].as_u64() == Some(registry.revision), "外部工具登记已变化，请刷新后核对。");
    Ok(())
}

pub(super) fn execute(state: &Path, action: &str, p: &Value) -> Result<Value> {
    let _guard = REGISTRY.lock().map_err(|_| anyhow::anyhow!("外部工具登记暂时不可用。"))?;
    let mut registry = load(state)?;
    match action {
        "external-tools-list" => {
            exact_fields(p, &["query", "cursor", "limit"])?;
            let query = p["query"].as_str().context("无效的外部工具搜索词。")?;
            validate_text(query, "搜索词", 128, false)?;
            let query = query.trim().to_lowercase();
            let limit = p["limit"].as_u64().filter(|n| (1..=MAX_TOOLS as u64).contains(n))
                .context("外部工具分页大小无效。")? as usize;
            let cursor = p["cursor"].as_u64().filter(|n| *n <= MAX_TOOLS as u64)
                .context("外部工具分页位置无效。")? as usize;
            registry.tools.sort_by(|a,b| a.tool.id.cmp(&b.tool.id));
            let matching: Vec<_> = registry.tools.iter().filter(|entry| {
                let t = &entry.tool;
                query.is_empty() || [&t.id, &t.name, &t.description].iter()
                    .any(|value| value.to_lowercase().contains(&query))
            }).collect();
            let total = matching.len();
            let page: Vec<_> = matching.into_iter().skip(cursor).take(limit).collect();
            let next = cursor.saturating_add(page.len());
            Ok(json!({"revision":registry.revision,"tools":page,"total":total,
                "next_cursor":(next < total).then_some(next),"availability_source":"manual_registration"}))
        }
        "external-tools-put" => {
            let reconfirm = match p.get("reconfirm") {
                Some(flag) => {
                    exact_fields(p, &["revision", "tool", "reconfirm"])?;
                    flag.as_bool().context("状态确认标志无效。")?
                }
                None => { exact_fields(p, &["revision", "tool"])?; false }
            };
            wanted_revision(p, &registry)?;
            let tool: Tool = serde_json::from_value(p["tool"].clone()).context("外部工具登记字段无效。")?;
            validate(&tool)?;
            let old = registry.tools.iter().position(|entry| entry.tool.id == tool.id);
            if old.is_none() {
                ensure!(registry.tools.len() < MAX_TOOLS, "最多登记 64 个外部工具。");
            }
            // A no-op must not manufacture a new verification timestamp.
            if let Some(i) = old {
                if registry.tools[i].tool == tool && !reconfirm {
                    return Ok(json!({"accepted":true,"revision":registry.revision}));
                }
            }
            let now = chrono::Utc::now().timestamp();
            let reported = match (tool.availability,old) {
                (Availability::Unknown,_) => None,
                (state,Some(i)) if !reconfirm && registry.tools[i].tool.availability == state
                    => registry.tools[i].availability_reported_at,
                _ => Some(now),
            };
            let entry = Entry { tool, updated_at: now, availability_reported_at: reported };
            match old {
                Some(i) => registry.tools[i] = entry,
                None => registry.tools.push(entry),
            }
            registry.revision = registry.revision.checked_add(1).context("外部工具登记版本超限。")?;
            save(state, &registry)?;
            Ok(json!({"accepted":true,"revision":registry.revision}))
        }
        "external-tools-remove" => {
            exact_fields(p, &["revision","id"])?;
            wanted_revision(p, &registry)?;
            let id = p["id"].as_str().context("无效的工具 ID。")?;
            validate_id(id)?;
            let index = registry.tools.iter().position(|entry| entry.tool.id == id)
                .context("外部工具登记不存在，请刷新。")?;
            registry.tools.remove(index);
            registry.revision = registry.revision.checked_add(1).context("外部工具登记版本超限。")?;
            save(state, &registry)?;
            Ok(json!({"accepted":true,"revision":registry.revision}))
        }
        _ => bail!("未知外部工具登记操作。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str) -> Value {
        json!({"id":id,"name":"Fixture CLI","description":"browser automation",
            "invocation":"fixture-cli --help","version":"1.0","skill":"skills/fixture/SKILL.md",
            "availability":"available"})
    }

    fn list(path: &Path, query: &str, cursor: u64, limit: u64) -> Value {
        execute(path,"external-tools-list",&json!({"query":query,"cursor":cursor,"limit":limit})).unwrap()
    }

    #[test]
    fn external_tools_registry_persists_lists_and_respects_revision() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path();
        assert_eq!(list(path,"",0,20)["revision"],0);
        assert_eq!(list(path,"",0,20)["total"],0);
        assert!(!path.join(FILE).exists());
        let insert = |revision, id: &str| execute(path,"external-tools-put",&json!({"revision":revision,"tool":tool(id)}));
        assert_eq!(insert(0,"beta").unwrap()["revision"],1);
        assert!(insert(0,"alpha").is_err());
        assert_eq!(insert(1,"alpha").unwrap()["revision"],2);
        let first = list(path,"browser",0,1);
        assert_eq!(first["total"],2);
        assert_eq!(first["next_cursor"],1);
        assert_eq!(first["tools"][0]["tool"]["id"],"alpha");
        assert!(first["tools"][0]["availability_reported_at"].is_i64());
        assert_eq!(list(path,"fixture",1,1)["tools"][0]["tool"]["id"],"beta");
        assert_eq!(list(path,"does-not-exist",0,20)["total"],0);
        assert_eq!(insert(2,"alpha").unwrap()["revision"],2);
        assert!(execute(path,"external-tools-remove",&json!({"revision":1,"id":"alpha"})).is_err());
        assert_eq!(execute(path,"external-tools-remove",&json!({"revision":2,"id":"alpha"})).unwrap()["revision"],3);
        assert_eq!(list(path,"",0,20)["total"],1);
        let mut changed = tool("beta");
        changed["availability"] = json!("unknown");
        execute(path,"external-tools-put",&json!({"revision":3,"tool":changed})).unwrap();
        let entry = &list(path,"",0,20)["tools"][0];
        assert!(entry["availability_reported_at"].is_null());
    }

    #[test]
    fn editing_description_is_not_an_availability_check() {
        let d=tempfile::tempdir().unwrap();
        let path=d.path();
        let mut value=tool("demo");
        execute(path,"external-tools-put",&json!({"revision":0,"tool":value})).unwrap();
        let mut registry=load(path).unwrap();
        registry.tools[0].availability_reported_at=Some(1);
        save(path,&registry).unwrap();
        value["description"]=json!("new");
        execute(path,"external-tools-put",&json!({"revision":1,"tool":value})).unwrap();
        assert_eq!(list(path,"",0,20)["tools"][0]["availability_reported_at"],1);
        execute(path,"external-tools-put",&json!({"revision":2,"tool":value,"reconfirm":true})).unwrap();
        assert_ne!(list(path,"",0,20)["tools"][0]["availability_reported_at"],1);
    }

    #[test]
    fn external_tools_registry_rejects_invalid_fields_without_writes() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path();
        for invalid in ["../bad", "Upper", "", "tool/name"] {
            assert!(execute(path,"external-tools-put",&json!({"revision":0,"tool":tool(invalid)})).is_err());
        }
        let mut extra = tool("example");
        extra["execute"] = json!(true);
        assert!(execute(path,"external-tools-put",&json!({"revision":0,"tool":extra})).is_err());
        let mut large = tool("example");
        large["invocation"] = json!("a".repeat(2049));
        assert!(execute(path,"external-tools-put",&json!({"revision":0,"tool":large})).is_err());
        assert!(!path.join(FILE).exists());
        std::fs::write(path.join(FILE), "{broken").unwrap();
        assert!(execute(path,"external-tools-put",&json!({"revision":0,"tool":tool("valid")})).is_err());
        assert_eq!(std::fs::read_to_string(path.join(FILE)).unwrap(),"{broken");
    }

    #[test]
    fn external_tools_registry_concurrent_edits_do_not_overwrite() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path();
        let accepted = std::thread::scope(|scope| {
            let first = scope.spawn(|| execute(path, "external-tools-put", &json!({"revision":0,"tool":tool("first")})));
            let second = scope.spawn(|| execute(path, "external-tools-put", &json!({"revision":0,"tool":tool("second")})));
            [first.join().unwrap(),second.join().unwrap()].into_iter().filter(Result::is_ok).count()
        });
        assert_eq!(accepted,1);
        assert_eq!(list(path,"",0,20)["total"],1);
        assert_eq!(list(path,"",0,20)["revision"],1);
    }

    #[test]
    fn external_tools_registry_is_bounded_and_account_local() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for i in 0..MAX_TOOLS {
            execute(a.path(),"external-tools-put",&json!({"revision":i,"tool":tool(&format!("tool-{i:02}"))})).unwrap();
        }
        assert_eq!(list(a.path(),"",0,64)["total"],64);
        assert!(execute(a.path(),"external-tools-put",&json!({"revision":MAX_TOOLS,"tool":tool("extra")})).is_err());
        assert_eq!(list(b.path(),"",0,64)["total"],0);
    }
}
