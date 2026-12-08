//! A resource or capability probe never holds up an HTTP request. At most one
//! worker refreshes a given value. Readers retain the last completed sample.
use super::{components::executable, peers::valid_resources, update::output};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    process::Command,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Probe = Box<dyn FnOnce() -> Result<Value> + Send>;

struct Sample {
    value: Value,
    due: Option<Instant>,
    running: bool,
    manual: bool,
    closed: bool,
    pending: Option<(u64, Probe)>,
}
pub struct Cache {
    inner: Mutex<Sample>,
    finished: Condvar,
}
impl Cache {
    pub fn new(value: Value) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Sample {
                value,
                due: None,
                running: false,
                manual: false,
                closed: false,
                pending: None,
            }),
            finished: Condvar::new(),
        })
    }
    pub fn value(&self) -> Value {
        self.inner.lock().unwrap().value.clone()
    }
    pub fn manual_refresh_in_progress(&self) -> bool {
        self.inner.lock().unwrap().manual
    }
    pub fn close(&self) {
        let mut sample = self.inner.lock().unwrap();
        sample.closed = true;
        sample.pending = None;
        drop(self.finished.wait_while(sample, |s| s.running).unwrap());
    }
    pub fn refresh(
        self: &Arc<Self>,
        force: bool,
        period: u64,
        probe: impl FnOnce() -> Result<Value> + Send + 'static,
    ) -> Value {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return inner.value.clone();
        }
        inner.manual |= force;
        if inner.running {
            if force {
                inner.pending = Some((period, Box::new(probe)));
            }
        } else if force || inner.due.is_none_or(|at| Instant::now() >= at) {
            inner.running = true;
            let cache = self.clone();
            thread::spawn(move || {
                let mut work: (u64, Probe) = (period, Box::new(probe));
                loop {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work.1));
                    let mut row = cache.inner.lock().unwrap();
                    if let Ok(Ok(value)) = result {
                        row.value = value;
                    }
                    if let Some(next) = row.pending.take() {
                        work = next;
                    } else {
                        row.due = Some(Instant::now() + Duration::from_secs(work.0));
                        row.running = false;
                        row.manual = false;
                        cache.finished.notify_all();
                        return;
                    }
                }
            });
        }
        inner.value.clone()
    }
}
fn command(name: &str, args: &[&str], seconds: u64) -> String {
    executable(name)
        .and_then(|exe| output(Command::new(exe).args(args), seconds, 4 << 20).ok())
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default()
}
fn gpu_labels<'a>(names: impl Iterator<Item = &'a str>) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    names.filter(|name| !name.is_empty() && seen.insert(*name))
        .map(|name| json!({"name":name})).collect()
}

fn gpu_names() -> Vec<Value> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Vec::new();
    }
    if cfg!(target_os = "macos") {
        let v = serde_json::from_str::<Value>(&command(
            "system_profiler",
            &["SPDisplaysDataType", "-json"],
            6,
        ))
        .unwrap_or_default();
        return gpu_labels(v["SPDisplaysDataType"].as_array().into_iter().flatten()
            .filter(|r| r["spdisplays_vram"].is_string() && !r["spdisplays_vram_shared"].is_string())
            .filter_map(|r| r["sppci_model"].as_str())
            .filter(|name| !crate::system::virtual_gpu_name(name)));
    }
    let vulkan = command("vulkaninfo", &["--summary"], 6);
    let mut discrete = Vec::new();
    let mut is_discrete = false;
    let mut classified = false;
    for line in vulkan.lines() {
        let line = line.trim();
        if line.starts_with("GPU") && line.ends_with(':') {is_discrete=false;}
        if let Some((key,value))=line.split_once('=') {
            if key.trim()=="deviceType" {classified=true;is_discrete=value.trim()=="PHYSICAL_DEVICE_TYPE_DISCRETE_GPU";}
            if key.trim()=="deviceName" && is_discrete && !crate::system::virtual_gpu_name(value) {
                discrete.push(value.trim());
            }
        }
    }
    if classified {return gpu_labels(discrete.into_iter());}
    let listing = command("lspci", &[], 6);
    gpu_labels(listing.lines().filter_map(|row| {
        let (_, description) = row.split_once(char::is_whitespace)?;
        let (kind, name) = description.trim_start().split_once(':')?;
        matches!(kind, "VGA compatible controller" | "3D controller" | "Display controller")
            .then(|| name.trim()).filter(|name|crate::system::known_discrete_gpu_name(name))
    }))
}
pub(super) fn os_release() -> &'static str {
    static OS: OnceLock<String> = OnceLock::new();
    OS.get_or_init(|| {
        let name = if cfg!(windows) {
            "Windows"
        } else if cfg!(target_os = "macos") {
            "Darwin"
        } else {
            "Linux"
        };
        let release = if cfg!(windows) {
            command("cmd.exe", &["/d", "/c", "ver"], 3)
        } else {
            command("uname", &["-r"], 3)
        };
        format!("{name} {}", release.trim()).trim().into()
    })
    .as_str()
}
pub(super) fn machine() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        ("windows", "x86_64") => "AMD64",
        ("windows", "aarch64") => "ARM64",
        (_, arch) => arch,
    }
}

pub fn collect() -> Result<Value> {
    let mut v: Value = serde_json::from_str(&crate::system::snapshot())?;
    v["disks"] = v
        .as_object_mut()
        .unwrap()
        .remove("volumes")
        .unwrap_or_default();
    v["os"] = os_release().into();
    v["arch"] = machine().into();
    v["cpu"]["logical"] = json!(crate::system::logical_cpus());
    if !cfg!(windows) {
        static GPU: OnceLock<Vec<Value>> = OnceLock::new();
        v["gpus"] = json!(GPU.get_or_init(gpu_names));
    }
    let nvidia = command(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total,memory.used,utilization.gpu",
            "--format=csv,noheader,nounits",
        ],
        4,
    );
    let mut gpus = vec![];
    for row in nvidia.lines() {
        let mut fields = row.rsplitn(4, ',').map(str::trim);
        let percent = fields
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|p| *p <= 100);
        let used = fields.next().and_then(|s| s.parse::<u64>().ok());
        let total = fields.next().and_then(|s| s.parse::<u64>().ok());
        let Some(name) = fields.next() else {
            continue;
        };
        if crate::system::virtual_gpu_name(name) {continue;}
        let mut gpu = json!({"name":name,"percent":percent});
        if let (Some(u), Some(t)) = (used, total) {
            if u <= t && t > 0 && t <= u64::MAX / (1 << 20) {
                gpu["memory"] = json!({"total":t<<20,"used":u<<20,"available":(t-u)<<20});
            }
        }
        gpus.push(gpu);
    }
    if !gpus.is_empty() {
        gpus.extend(
            v["gpus"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|g| {
                    !g["name"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains("nvidia")
                })
                .cloned(),
        );
        v["gpus"] = gpus.into();
    }
    v["sampled_at"] = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs_f64()
        .into();
    v["sampler"] = "rust".into();
    Ok(valid_resources(&v).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_gpu_names_preserve_first_seen_order() {
        let names = ["GPU B", "", "GPU A", "GPU B"];
        assert_eq!(gpu_labels(names.into_iter()), [json!({"name":"GPU B"}), json!({"name":"GPU A"})]);
    }


    #[test]
    fn a_manual_refresh_during_sampling_runs_once_with_the_latest_request() {
        let cache = Cache::new(json!(0));
        let (release, blocked) = std::sync::mpsc::channel();
        cache.refresh(false, 60, move || {
            blocked.recv()?;
            Ok(json!(1))
        });
        let (superseded, previously_queued) = std::sync::mpsc::channel();
        cache.refresh(true, 60, move || {
            superseded.send(())?;
            Ok(json!(99))
        });
        let (called, result) = std::sync::mpsc::channel();
        cache.refresh(true, 60, move || {
            called.send(())?;
            Ok(json!(2))
        });
        assert!(cache.manual_refresh_in_progress());
        release.send(()).unwrap();
        result.recv_timeout(Duration::from_secs(5)).unwrap();
        cache.close();
        assert!(!cache.manual_refresh_in_progress());
        assert_eq!(cache.value(), 2);
        assert!(previously_queued.try_recv().is_err());
    }
}
