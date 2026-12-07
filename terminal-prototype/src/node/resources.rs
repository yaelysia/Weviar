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

struct Sample {
    value: Value,
    due: Option<Instant>,
    running: bool,
    closed: bool,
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
                closed: false,
            }),
            finished: Condvar::new(),
        })
    }
    pub fn value(&self) -> Value {
        self.inner.lock().unwrap().value.clone()
    }
    pub fn close(&self) {
        let mut sample = self.inner.lock().unwrap();
        sample.closed = true;
        drop(self.finished.wait_while(sample, |s| s.running).unwrap());
    }
    pub fn refresh(
        self: &Arc<Self>,
        force: bool,
        period: u64,
        probe: impl FnOnce() -> Result<Value> + Send + 'static,
    ) -> Value {
        let mut inner = self.inner.lock().unwrap();
        if !inner.closed
            && !inner.running
            && (force || inner.due.is_none_or(|at| Instant::now() >= at))
        {
            inner.running = true;
            let cache = self.clone();
            thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe));
                let mut row = cache.inner.lock().unwrap();
                if let Ok(Ok(value)) = result {
                    row.value = value;
                }
                row.due = Some(Instant::now() + Duration::from_secs(period));
                row.running = false;
                cache.finished.notify_all();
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
fn gpu_names() -> Vec<Value> {
    if cfg!(target_os = "macos") {
        let v = serde_json::from_str::<Value>(&command(
            "system_profiler",
            &["SPDisplaysDataType", "-json"],
            6,
        ))
        .unwrap_or_default();
        return v["SPDisplaysDataType"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["sppci_model"].as_str().map(|s| json!({"name":s})))
            .collect();
    }
    command("lspci", &[], 6)
        .lines()
        .filter_map(|s| {
            let (_, name) = s.split_once(' ')?;
            let (kind, name) = name.split_once(": ")?;
            matches!(
                kind,
                "VGA compatible controller" | "3D controller" | "Display controller"
            )
            .then(|| json!({"name":name}))
        })
        .collect()
}
pub fn collect() -> Result<Value> {
    let mut v: Value = serde_json::from_str(&crate::system::snapshot())?;
    v["disks"] = v
        .as_object_mut()
        .unwrap()
        .remove("volumes")
        .unwrap_or_default();
    static OS: OnceLock<String> = OnceLock::new();
    v["os"] = OS
        .get_or_init(|| {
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
        .into();
    v["arch"] = (match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        ("windows", "x86_64") => "AMD64",
        ("windows", "aarch64") => "ARM64",
        (_, arch) => arch,
    })
    .into();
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
