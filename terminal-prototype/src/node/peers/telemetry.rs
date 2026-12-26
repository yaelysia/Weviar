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
    let total = amount(&v["total"], (1<<53)-1);
    let used = amount(&v["used"], (1<<53)-1);
    let available = amount(&v["available"], (1<<53)-1);
    if total.is_null() && used.is_null() && available.is_null() {
        return json!({});
    }
    json!({"total":total,"used":used,"available":available})
}
pub fn valid_resources(v: &Value) -> Option<Value> {
    let stamp = v["sampled_at"].as_f64()?;
    if !(stamp > 0.0 && stamp < 1e11) {
        return None;
    }
    let classified = v["gpu_classification"] == "discrete-v1";
    let gpus:Vec<_>=v["gpus"].as_array().into_iter().flatten().take(32).filter(|r|
        r["name"].as_str().is_some_and(|s| !s.is_empty() && !crate::system::virtual_gpu_name(s) &&
            (classified || crate::system::known_discrete_gpu_name(s)))).map(|r|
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
            if r["filesystem"].as_str().is_some_and(|kind| !kind.is_empty()) {
                disk["filesystem"] = label(&r["filesystem"], 64);
            }
            // Android reports the internal data volume, not every mounted or
            // user-authorized storage provider.
            if r["scope"] == "internal_data" {
                disk["scope"] = "internal_data".into();
            }
            disk
        })
        .collect();
    let mut result = json!({"sampled_at":v["sampled_at"],"os":label(&v["os"],256),"arch":label(&v["arch"],256),
        "cpu":{"model":label(&v["cpu"]["model"],256),"logical":amount(&v["cpu"]["logical"],65536),"percent":percent(&v["cpu"]["percent"])},
        "memory":usage(&v["memory"]),"gpus":gpus,"disks":disks});
    let memory = &v["memory"];
    if let (Some(free), Some(reclaimable), Some(available)) = (
        amount(&memory["free"], (1<<53)-1).as_u64(),
        amount(&memory["reclaimable"], (1<<53)-1).as_u64(),
        result["memory"]["available"].as_u64(),
    ) {
        if free.checked_add(reclaimable) == Some(available) {
            result["memory"]["free"] = free.into();
            result["memory"]["reclaimable"] = reclaimable.into();
        }
    }
    if classified {
        result["gpu_classification"] = "discrete-v1".into();
        if matches!(v["gpu_status"].as_str(), Some("complete" | "partial" | "unavailable")) {
            result["gpu_status"] = v["gpu_status"].clone();
        }
        if v["gpu_sampled_at"].as_f64().is_some_and(|time| time > 0.0 && time < 1e11) {
            result["gpu_sampled_at"] = v["gpu_sampled_at"].clone();
        }
    }
    if matches!(v["sampler"].as_str(), Some("rust" | "android-api")) {
        result["sampler"] = v["sampler"].clone();
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graphics_freshness_is_independent_of_host_sample() {
        let mut sample = json!({"sampled_at":42,"gpu_classification":"discrete-v1",
            "gpu_status":"partial","gpu_sampled_at":12,"gpus":[]});
        let value = valid_resources(&sample).unwrap();
        assert_eq!(value["gpu_status"], "partial");
        assert_eq!(value["gpu_sampled_at"], 12);
        sample["gpu_status"] = "bad".into();
        sample["gpu_sampled_at"] = (-1).into();
        let value = valid_resources(&sample).unwrap();
        assert!(value["gpu_status"].is_null() && value["gpu_sampled_at"].is_null());
    }

    #[test]
    fn android_metrics_keep_volume_scope_and_unsupported_values() {
        let sample = json!({"sampled_at":1,"sampler":"android-api","os":"Android","arch":"x86_64",
            "memory":{"total":100,"available":40,"used":60},
            "disks":[{"path":"internal-data","scope":"internal_data","total":200,"available":80}]});
        let value = valid_resources(&sample).unwrap();
        assert_eq!(value["sampler"], "android-api");
        assert_eq!(value["disks"][0]["scope"], "internal_data");
        assert!(value["cpu"]["percent"].is_null());
        assert_eq!(valid_resources(&value), Some(value));
    }

    #[test]
    fn legacy_gpu_rows_and_inconsistent_memory_are_not_republished() {
        let mut sample = json!({"sampled_at":1,"memory":{"total":100,"available":40,"used":60,"free":30,"reclaimable":20},
            "gpus":[{"name":"Intel UHD Graphics"},{"name":"NVIDIA GeForce RTX 3060"},{"name":"VMware SVGA"}]});
        sample["disks"] = json!([{"path":"/data","total":12,"filesystem":"ext4"},{"path":"/old","total":20}]);
        let value = valid_resources(&sample).unwrap();
        assert_eq!(value["disks"][0]["filesystem"], "ext4");
        assert!(value["disks"][1].get("filesystem").is_none());
        assert_eq!(value["gpus"].as_array().unwrap().len(), 1);
        assert!(value["memory"].get("free").is_none());
        sample["memory"]["reclaimable"] = 10.into();
        sample["gpu_classification"] = "discrete-v1".into();
        sample["gpus"] = json!([{"name":"Discrete hardware from OS"}]);
        let value = valid_resources(&sample).unwrap();
        assert_eq!(value["memory"]["free"], 30);
        assert_eq!(value["memory"]["reclaimable"], 10);
        assert_eq!(value["gpus"].as_array().unwrap().len(), 1);
        assert_eq!(valid_resources(&value), Some(value));
    }
}
