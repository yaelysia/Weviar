use serde_json::{json, Value};

fn label(v: &Value, n: usize) -> Value {
    v.as_str()
        .map(|s| s.chars().take(n).collect::<String>().into())
        .unwrap_or_default()
}
fn amount(v: &Value, limit: u64) -> Value {
    v.as_u64()
        .filter(|x| *x <= limit)
        .map(Value::from)
        .unwrap_or_default()
}
fn percent(v: &Value) -> Value {
    v.as_f64()
        .filter(|n| (0.0..=100.0).contains(n))
        .map(|_| v.clone())
        .unwrap_or_default()
}
fn usage(v: &Value) -> Value {
    if !v.is_object() {
        return json!({});
    }
    json!({"total":amount(&v["total"],(1<<53)-1),"used":amount(&v["used"],(1<<53)-1),"available":amount(&v["available"],(1<<53)-1)})
}
pub fn valid_resources(v: &Value) -> Option<Value> {
    let stamp = v["sampled_at"].as_f64()?;
    if !(stamp > 0.0 && stamp < 1e11) {
        return None;
    }
    let gpus:Vec<_>=v["gpus"].as_array().into_iter().flatten().take(32).filter(|r|r["name"].as_str().is_some_and(|s|!s.is_empty())).map(|r|
        json!({"name":label(&r["name"],256),"percent":percent(&r["percent"]),"memory":usage(&r["memory"])})).collect();
    let disks: Vec<_> = v["disks"]
        .as_array()
        .into_iter()
        .flatten()
        .take(128)
        .filter(|r| r["path"].as_str().is_some_and(|s| !s.is_empty()))
        .map(|r| {
            let mut disk = usage(r);
            disk["path"] = label(&r["path"], 1024);
            disk["name"] = label(&r["name"], 256);
            disk
        })
        .collect();
    let mut result = json!({"sampled_at":v["sampled_at"],"os":label(&v["os"],256),"arch":label(&v["arch"],256),
        "cpu":{"model":label(&v["cpu"]["model"],256),"logical":amount(&v["cpu"]["logical"],65536),"percent":percent(&v["cpu"]["percent"])},
        "memory":usage(&v["memory"]),"gpus":gpus,"disks":disks});
    for key in ["free", "reclaimable"] {
        if v["memory"].get(key).is_some() {
            result["memory"][key] = amount(&v["memory"][key],(1<<53)-1);
        }
    }
    if v["sampler"] == "rust" {
        result["sampler"] = "rust".into();
    }
    Some(result)
}
