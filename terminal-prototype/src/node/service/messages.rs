//! Local panel adapter. Incoming messages retain their sender-scoped receipt;
//! outgoing messages are journaled locally before the first network operation.
use super::Node;
use crate::node::{self, mesh};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs, path::Path};
use weviar_core::{content::{ContentItem, ContentOperation}, identity::MemberRef};

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}
fn key(v: &Value) -> Result<&str> {
    let id = v["request_id"].as_str().context("缺少消息编号。")?;
    ensure!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "消息编号无效。");
    Ok(id)
}

fn apply_receipt(row: &mut Value, result: &Value) -> Result<()> {
    ensure!(result["found"] != false && result["request_id"] == row["request_id"]
        && result["item_id"].as_str().is_some_and(|id| !id.is_empty())
        && result["sender"] == row["owner"]
        && (result["persisted"] == true || result["state"] == "received"),
        "尚未收到匹配的回执，不会重复发送。");
    ensure!(row["item_id"].is_null() || row["item_id"] == result["item_id"], "回执所属消息已变化。");
    row["item_id"] = result["item_id"].clone();
    row["delivery"] = json!("received");
    row["read"] = json!(row["read"] == true || result["read"] == true || result["read_at_ms"].is_u64());
    if row["attachment_state"] != "complete" && !result["attachment_state"].is_null() {
        row["attachment_state"] = result["attachment_state"].clone();
    }
    Ok(())
}

fn files_in(folder: &Path, skipped: &mut usize) -> Result<Vec<Value>> {
    if !folder.exists() { return Ok(vec![]); }
    let mut files = Vec::new();
    for e in fs::read_dir(folder)? {
        let e = e?;
        if e.file_type()?.is_file() && e.path().extension().is_some_and(|s| s == "json") {
            files.push((e.metadata()?.modified()?, e.path()));
        }
    }
    files.sort_by_key(|v| std::cmp::Reverse(v.0));
    let incoming = folder.ends_with("native-content");
    let (peer, id) = if incoming { ("sender", "item_id") } else { ("peer", "request_id") };
    let mut rows = Vec::new();
    for (_, path) in files.into_iter().take(200) {
        // One unreadable journal must not hide every other conversation. Retain
        // the original file for recovery, and never infer a successful receipt.
        let record = node::json_file(&path).ok().filter(|row| {
            row[id].as_str().is_some_and(|v| !v.is_empty() && path.file_stem() == Some(v.as_ref())) &&
                serde_json::from_value::<MemberRef>(row[peer].clone()).is_ok() &&
                serde_json::from_value::<ContentItem>(row["item"].clone()).is_ok() &&
                (incoming || row["files"].as_array().is_some_and(|files| files.iter().all(|f| f["name"].is_string()))) &&
                (row["attachment_tasks"].is_null() || row["attachment_tasks"].as_array()
                    .is_some_and(|tasks| tasks.iter().all(Value::is_string)))
        });
        if let Some(row) = record { rows.push(row); } else { *skipped += 1; }
    }
    Ok(rows)
}

fn incoming_files(state:&Path, row:&Value, jobs:&[Option<Value>]) -> Vec<Value> {
    let folder = state.join("native-content/files").join(row["item_id"].as_str().unwrap_or_default());
    row["item"]["files"].as_array().into_iter().flatten().enumerate().map(|(i,_)| {
        let Some(job) = jobs.get(i).and_then(Option::as_ref) else {
            return json!({"phase":row["attachment_state"]});
        };
        let mut file = json!({"name":job["name"], "phase":job["phase"]});
        if job["phase"] == "complete" {
            let dir = folder.join(i.to_string());
            if dir.is_dir() { file["folder"] = json!(dir); }
        }
        file
    }).collect()
}

impl Node {
    pub(super) fn messages(&self, action: &str, v: &Value) -> Result<Value> {
        let local = mesh::current_profile(&self.state)?.context("请先加入织域。")?;
        let owner = MemberRef::from(&local);
        let out = self.state.join("native-outbox");
        if action == "messages-list" {
            let mut peers = Vec::new();
            for p in mesh::active(&self.state)? {
                if p.endpoint == owner.endpoint || p.native_access.is_none() { continue; }
                let Ok((connection,entry)) = self.peers.pairing(&p.endpoint) else { continue; };
                if entry["mesh_incarnation"] != p.incarnation || entry["mesh_member"] != p.member { continue; }
                peers.push(json!({"id":p.endpoint,"name":p.name,"connection":connection,
                    "member":MemberRef::from(&p),"phone":p.ssh_access.is_none()}));
            }
            let mut rows = Vec::new();
            let mut skipped = 0;
            for row in files_in(&self.state.join("native-content"), &mut skipped)? {
                // Earlier local inbox records predate the recipient field.
                if !row["recipient"].is_null() && row["recipient"] != json!(owner) { continue; }
                let Ok((row,jobs)) = self.content_with_tasks(row) else { skipped += 1; continue; };
                let files = incoming_files(&self.state,&row,&jobs);
                rows.push(json!({"id":row["item_id"],"peer":row["sender"],"incoming":true,
                    "read":row["read"],"time":row["received_at_ms"],"item":row["item"],"files":files,
                    "attachment":row["attachment_state"],"delivery":"received"}));
            }
            for row in files_in(&out, &mut skipped)? {
                if row["owner"] != json!(owner) { continue; }
                rows.push(json!({"id":row["request_id"],"peer":row["peer"],"incoming":false,
                    "read":row["read"],"time":row["time"],"item":row["item"],"files":row["files"],
                    "attachment":row["attachment_state"],"delivery":row["delivery"]}));
            }
            rows.sort_by_key(|r|r["time"].as_u64());
            return Ok(json!({"owner":owner,"peers":peers,"messages":rows,"skipped":skipped,
                "enabled":local.native_access.is_some()}));
        }
        ensure!(v["owner"] == json!(owner), "本机成员身份已变化，请刷新消息后重试。");
        let id = key(v)?;
        if action == "messages-read" {
            let item_id = v["item_id"].as_str().context("缺少收件编号。")?;
            ensure!(item_id.len()==64 && item_id.bytes().all(|c|c.is_ascii_hexdigit()),"收件编号无效。");
            let row = node::json_file(&self.state.join("native-content").join(format!("{item_id}.json")))?;
            ensure!(row["recipient"].is_null() || row["recipient"] == json!(owner), "收件身份已变更。");
            self.native_content_mcp(&json!({"device":"local","request_id":id}),
                ContentOperation::MarkRead{item_id:item_id.to_owned()})?;
            return Ok(json!({"read":true}));
        }
        let target = v["device"].as_str().context("请选择接收设备。")?;
        ensure!(target != owner.endpoint && target != "local", "请选择其他设备。");
        let (_,entry) = self.peers.selected_peer(target,Some(&v["connection"]))?;
        let peer = json!({"endpoint":target,"member":entry["mesh_member"],"incarnation":entry["mesh_incarnation"]});
        ensure!(!entry["native_access"].is_null() && local.native_access.is_some(),"请先启用原生接入。");
        node::private_directory(&out)?;
        let path = out.join(format!("{id}.json"));
        let row;
        let operation = if action == "messages-receipt" {
            row = node::json_file(&path)?;
            ensure!(row["peer"] == peer && row["owner"] == json!(owner), "消息所属成员已经变化。");
            ContentOperation::Receipt{item_id:id.into()}
        } else {
            let text = v["text"].as_str().unwrap_or_default();
            let mut files = Vec::new();
            let mut refs = Vec::new();
            if let Some(values) = v["files"].as_array() {
                ensure!(values.len() <= 128, "单条消息最多 128 个附件。");
                for file in values {
                    ensure!(file["source"]=="local" && file["path"].is_string(), "只可选择本机文件。");
                    let location = json!({"source":"local","path":file["path"]});
                    let stat = self.storage.native_stat_location(self,&location)?;
                    ensure!(stat["directory"] == false, "请选择普通文件。");
                    files.push(json!({"name":stat["name"],"size":stat["size"]}));
                    let entry = self.native_entry(&location,stat)?;
                    refs.push(serde_json::from_value(entry["object"].clone())?);
                }
            }
            let item = if !refs.is_empty() {
                ContentItem::Files{files:refs,text:Some(text.to_string())}
            } else {
                ensure!(!text.trim().is_empty(),"消息不能为空。");
                if (text.starts_with("https://") || text.starts_with("http://")) && !text.contains(char::is_whitespace) {
                    ContentItem::Link{url:text.into(),title:None}
                } else { ContentItem::Text{text:text.into()} }
            };
            let op = ContentOperation::Receive{item:item.clone()};
            op.validate()?;
            row = json!({"owner":owner,"peer":peer,"request_id":id,"item":item,"time":now(),
                "files":files,"delivery":"unknown"});
            // Reserve the ID before dispatch, even across concurrent browser tabs.
            let mut journal = tempfile::NamedTempFile::new_in(&out)?;
            serde_json::to_writer(&mut journal, &row)?;
            journal.as_file().sync_all()?;
            journal.persist_noclobber(&path).context("此消息已经提交或无法持久保存，请查询原回执。")?;
            op
        };
        let mut args = v.clone();
        if action == "messages-receipt" { args["request_id"] = json!(crate::storage::rclone::token()?); }
        let result = self.native_content_mcp(&args,operation)?;
        // Manual and automatic lookups can finish out of order. Serialize only the
        // local read/merge/replace, never the network call.
        let _commit = self.native_runtime.message_commit.lock().map_err(|_| anyhow::anyhow!("消息记录不可用。"))?;
        let mut current = node::json_file(&path)?;
        ensure!(current["owner"] == row["owner"] && current["peer"] == row["peer"] &&
            current["request_id"] == row["request_id"], "消息归属已变化。");
        let previous = current.clone();
        apply_receipt(&mut current, &result)?;
        if current != previous {
            mesh::durable_replace(&path, &serde_json::to_vec(&current)?)?;
        }
        Ok(json!({"delivery":current["delivery"],"attachment":current["attachment_state"]}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_attachment_list_keeps_names_positions_and_only_saved_folders() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("native-content/files/fixture");
        for i in [1,2] { fs::create_dir_all(dir.join(i.to_string())).unwrap(); }
        let row = json!({"item_id":"fixture","item":{"files":[{},{},{}]},"attachment_state":"interrupted"});
        let jobs = [None,Some(json!({"phase":"error","name":"failed.txt"})),
            Some(json!({"phase":"complete","name":"saved.txt"}))];
        let files = incoming_files(state.path(),&row,&jobs);
        assert_eq!(files.len(),3);
        assert_eq!(files[0]["phase"],"interrupted");
        assert_eq!(files[1]["name"],"failed.txt");
        assert!(files[1].get("folder").is_none());
        assert_eq!(Path::new(files[2]["folder"].as_str().unwrap()),dir.join("2"));
    }

    #[test]
    fn corrupt_record_is_counted_and_retained_without_hiding_valid_messages() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("native-outbox");
        fs::create_dir(&folder).unwrap();
        let record = json!({"request_id":"ok","files":[],"peer":{"endpoint":"phone","member":"m","incarnation":"v1"},
            "item":{"kind":"text","text":"hello"}});
        fs::write(folder.join("ok.json"), record.to_string()).unwrap();
        fs::write(folder.join("damaged.json"), "{").unwrap();
        fs::write(folder.join("wrong-id.json"), record.to_string()).unwrap();
        let mut skipped = 0;
        let rows = files_in(&folder, &mut skipped).unwrap();
        assert_eq!(rows, vec![record]);
        assert_eq!(skipped, 2);
        assert_eq!(fs::read_to_string(folder.join("damaged.json")).unwrap(), "{");
    }

    #[test]
    fn a_query_miss_or_another_senders_receipt_cannot_confirm_a_message() {
        let mut row=json!({"request_id":"one","owner":{"member":"me"},"delivery":"unknown"});
        let mut r=json!({"request_id":"one","sender":{"member":"me"},"item_id":"item","state":"received","found":false});
        assert!(apply_receipt(&mut row,&r).is_err());
        r["found"]=json!(true);
        r["sender"]["member"]=json!("other");
        assert!(apply_receipt(&mut row,&r).is_err());
        assert_eq!(row["delivery"],"unknown");
        r["sender"]["member"]=json!("me");
        r["attachment_state"]=json!("complete");
        r["read_at_ms"]=json!(42);
        apply_receipt(&mut row,&r).unwrap();
        assert_eq!(row["attachment_state"],"complete");
        assert_eq!(row["read"],true);
        r["read_at_ms"]=Value::Null;
        r["attachment_state"]=json!("pending");
        apply_receipt(&mut row, &r).unwrap();
        assert_eq!(row["read"],true);
        assert_eq!(row["attachment_state"],"complete");
        r["item_id"]=json!("other");
        assert!(apply_receipt(&mut row, &r).is_err());
    }
}
