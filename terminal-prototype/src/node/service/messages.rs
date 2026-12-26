//! Local panel adapter. Incoming messages retain their sender-scoped receipt;
//! outgoing messages are journaled locally before the first network operation.
use super::Node;
use crate::node::{self, mesh};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, HashMap}, fs, path::{Path, PathBuf}, sync::Arc, time::SystemTime};
use weviar_core::{content::{ContentItem, ContentOperation}, identity::MemberRef};

fn now() -> u64 {
    SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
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

fn read_record(path:&Path, incoming:bool) -> Option<Value> {
    let (peer, id) = if incoming { ("sender", "item_id") } else { ("peer", "request_id") };
    node::json_file(path).ok().filter(|row| {
            row[id].as_str().is_some_and(|v| !v.is_empty() && path.file_stem() == Some(v.as_ref())) &&
                serde_json::from_value::<MemberRef>(row[peer].clone()).is_ok() &&
                serde_json::from_value::<ContentItem>(row["item"].clone()).is_ok() &&
                (incoming || row["files"].as_array().is_some_and(|files| files.iter().all(|f| f["name"].is_string()))) &&
                (row["attachment_tasks"].is_null() || row["attachment_tasks"].as_array()
                    .is_some_and(|tasks| tasks.iter().all(Value::is_string)))
        })
}

// Keep only small immutable summaries between polls. Never cache bodies or
// attachment status. The selected page is reread, including its owner check.
struct Summary {
    path:PathBuf, peer:MemberRef, owner:Option<MemberRef>, time:u64, id:String, unread:bool,
}
#[derive(Default)]
pub(super) struct MessageIndex {
    revision:Option<String>,
    inbox:HashMap<PathBuf,(SystemTime,u64,Option<Arc<Summary>>)>,
    outbox:HashMap<PathBuf,(SystemTime,u64,Option<Arc<Summary>>)>,
}

impl MessageIndex {
    fn scan(&mut self, folder:&Path, owner:&MemberRef, skipped:&mut usize) -> Result<Vec<Arc<Summary>>> {
        let incoming=folder.ends_with("native-content");
        let cache=if incoming {&mut self.inbox} else {&mut self.outbox};
        if !folder.try_exists()? {
            if !cache.is_empty() { self.revision=None; cache.clear(); }
            return Ok(vec![]);
        }
        let mut rows=Vec::new();
        let mut next=HashMap::with_capacity(cache.len());
        for entry in fs::read_dir(folder)? {
            let e=entry?;
            let path=e.path();
            if !e.file_type()?.is_file() || path.extension().is_none_or(|s|s!="json") {continue;}
            let meta=e.metadata()?;
            let modified=meta.modified()?;
            let size=meta.len();
            let summary=if let Some((_,_,row))=cache.remove(&path).filter(|(m,n,s)|s.is_some() && *m==modified && *n==size) {
                row
            } else {
                self.revision=None;
                read_record(&path,incoming).and_then(|r|{
                    let local=&r[if incoming {"recipient"} else {"owner"}];
                    Some(Arc::new(Summary {
                        path:path.clone(),
                        peer:serde_json::from_value(r[if incoming {"sender"} else {"peer"}].clone()).ok()?,
                        owner:if incoming && local.is_null() {None} else {Some(serde_json::from_value(local.clone()).ok()?)},
                        time:r[if incoming {"received_at_ms"} else {"time"}].as_u64().unwrap_or(0),
                        id:r[if incoming {"item_id"} else {"request_id"}].as_str()?.to_owned(),
                        unread:incoming && r["read"]!=true,
                    }))
                })
            };
            match &summary {
                Some(row) if row.owner.as_ref().is_none_or(|id|id==owner) => rows.push(row.clone()),
                None => *skipped+=1,
                _ => {}
            }
            next.insert(path,(modified,size,summary));
        }
        if !cache.is_empty() { self.revision=None; }
        *cache=next;
        Ok(rows)
    }
}

fn newest(rows:&mut [Arc<Summary>]) {
    rows.sort_unstable_by(|a,b|(b.time,&b.id).cmp(&(a.time,&a.id)));
}

fn incoming_files(state:&Path, row:&Value, jobs:&[Option<Value>]) -> Vec<Value> {
    let folder = state.join("native-content/files").join(row["item_id"].as_str().unwrap_or_default());
    row["item"]["files"].as_array().into_iter().flatten().enumerate().map(|(i,_)| {
        let Some(job) = jobs.get(i).and_then(Option::as_ref) else {
            return json!({"phase":row["attachment_state"]});
        };
        let mut file = json!({"name":job["name"], "phase":job["phase"]});
        if job["phase"] == "error" { file["error"] = job["error"].clone(); }
        if job["phase"] == "complete" {
            let dir = folder.join(i.to_string());
            if dir.is_dir() { file["folder"] = json!(dir); }
        }
        file
    }).collect()
}

impl Node {
    pub(super) fn latest_inbox(&self, limit:usize) -> Result<Vec<Value>> {
        let local=mesh::current_profile(&self.state)?.context("本机成员身份不可用。")?;
        let owner=MemberRef::from(&local);
        let mut skipped=0;
        let mut entries=self.message_index.lock().map_err(|_|anyhow::anyhow!("消息索引不可用。"))?
            .scan(&self.state.join("native-content"),&owner,&mut skipped)?;
        newest(&mut entries);
        Ok(entries.into_iter().filter_map(|s|read_record(&s.path,true))
            .filter(|r|r["recipient"].is_null() || r["recipient"]==json!(owner)).take(limit).collect())
    }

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
            let mut index = self.message_index.lock().map_err(|_|anyhow::anyhow!("消息索引不可用。"))?;
            let mut entries = index.scan(&self.state.join("native-content"),&owner,&mut skipped)?;
            entries.extend(index.scan(&out,&owner,&mut skipped)?);
            // Bind the validator to the member list too. Changes observed by
            // other readers (including MCP inbox calls) invalidate this token.
            let revision=if v.get("before").is_none() {
                use sha2::{Digest, Sha256};
                if index.revision.is_none() {index.revision=Some(crate::storage::rclone::token()?);}
                let meta=serde_json::to_vec(&(&index.revision,&owner,&peers,local.native_access.is_some()))?;
                let token=format!("{:x}",Sha256::digest(meta));
                if v["if_revision"]==token { return Ok(json!({"unchanged":true})); }
                Some(token)
            } else {None};
            drop(index);
            newest(&mut entries);
            let before = v.get("before").map(|b| -> Result<_> {
                ensure!(v["owner"]==json!(owner),"本机成员身份已变化。");
                Ok((serde_json::from_value::<MemberRef>(v["peer"].clone())?,
                    b["time"].as_u64().context("消息分页时间无效。")?,
                    b["id"].as_str().context("消息分页编号无效。")?))
            }).transpose()?;
            let mut threads:BTreeMap<&MemberRef,(usize,usize)>=BTreeMap::new();
            let mut page=Vec::new();
            for entry in &entries {
                let counts=threads.entry(&entry.peer).or_default();
                counts.0+=1;
                counts.1+=usize::from(entry.unread);
                let selected=match &before {
                    Some((peer,time,id))=>entry.peer==*peer && (entry.time,entry.id.as_str())<(*time,*id) && page.len()<60,
                    None=>counts.0==1 || page.len()<60,
                };
                if selected {page.push(entry);}
            }
            let threads=threads.into_iter().map(|(peer,(total,unread))|
                json!({"peer":peer,"total":total,"unread":unread})).collect::<Vec<_>>();
            for entry in page.iter().filter(|e|!e.path.starts_with(&out)) {
                let Some(row)=read_record(&entry.path,true) else {skipped+=1;continue;};
                // Earlier local inbox records predate the recipient field.
                if !row["recipient"].is_null() && row["recipient"] != json!(owner) { continue; }
                let Ok((row,jobs)) = self.content_with_tasks(row) else { skipped += 1; continue; };
                let files = incoming_files(&self.state,&row,&jobs);
                rows.push(json!({"id":row["item_id"],"peer":row["sender"],"incoming":true,
                    "read":row["read"],"time":row["received_at_ms"],"item":row["item"],"files":files,
                    "attachment":row["attachment_state"],"delivery":"received"}));
            }
            for entry in page.iter().filter(|e|e.path.starts_with(&out)) {
                let Some(row)=read_record(&entry.path,false) else {skipped+=1;continue;};
                if row["owner"] != json!(owner) { continue; }
                rows.push(json!({"id":row["request_id"],"peer":row["peer"],"incoming":false,
                    "read":row["read"],"time":row["time"],"item":row["item"],"files":row["files"],
                    "attachment":row["attachment_state"],"delivery":row["delivery"]}));
            }
            rows.sort_by(|a,b|(a["time"].as_u64(),a["id"].as_str()).cmp(&(b["time"].as_u64(),b["id"].as_str())));
            // Attachment progress lives in separate task files. Never reuse a
            // validator for those pages, or after a transient read failure.
            let cacheable=skipped==0 && !rows.iter().any(|r|r["incoming"]==true && r["item"]["kind"]=="files");
            let mut result=json!({"owner":owner,"peers":peers,"messages":rows,"skipped":skipped,
                "threads":threads,"enabled":local.native_access.is_some()});
            if let Some(token)=revision.filter(|_|cacheable) {result["revision"]=token.into();}
            return Ok(result);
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
        let owner=MemberRef{endpoint:"self".into(),member:"self".into(),incarnation:"local".into()};
        let record = json!({"owner":owner,"request_id":"ok","files":[],"peer":{"endpoint":"phone","member":"m","incarnation":"v1"},
            "item":{"kind":"text","text":"hello"}});
        fs::write(folder.join("ok.json"), record.to_string()).unwrap();
        fs::write(folder.join("damaged.json"), "{").unwrap();
        fs::write(folder.join("wrong-id.json"), record.to_string()).unwrap();
        let mut skipped = 0;
        let rows = MessageIndex::default().scan(&folder,&owner,&mut skipped).unwrap();
        assert_eq!(rows.len(),1);
        assert_eq!(read_record(&rows[0].path,false),Some(record));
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
