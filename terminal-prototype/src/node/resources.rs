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

// Use the adapter's PCI identity to reconcile the two probes. Vulkan can
// enumerate only a subset of the installed hardware (or just a software ICD).
#[derive(Default)]
struct VulkanGpu<'a> {
    vendor: Option<u16>,
    device: Option<u16>,
    kind: &'a str,
    name: &'a str,
}

fn parse_vulkan_gpus(summary: &str) -> Vec<VulkanGpu<'_>> {
    let mut rows = Vec::new();
    for line in summary.lines().map(str::trim) {
        if line.strip_prefix("GPU").and_then(|s| s.strip_suffix(':'))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) {
            rows.push(VulkanGpu::default());
            continue;
        }
        let Some(row) = rows.last_mut() else { continue; };
        let Some((key, value)) = line.split_once('=') else { continue; };
        let value = value.trim();
        let hex = || value.strip_prefix("0x").and_then(|s| u16::from_str_radix(s, 16).ok());
        match key.trim() {
            "vendorID" => row.vendor = hex(),
            "deviceID" => row.device = hex(),
            "deviceType" => row.kind = value,
            "deviceName" => row.name = value,
            _ => {}
        }
    }
    rows
}

fn pci_identity(name: &str) -> Option<(u16, u16)> {
    let (_, tail) = name.rsplit_once('[')?;
    let (ids, _) = tail.split_once(']')?;
    let (vendor, device) = ids.split_once(':')?;
    if vendor.len() != 4 || device.len() != 4 { return None; }
    Some((u16::from_str_radix(vendor, 16).ok()?, u16::from_str_radix(device, 16).ok()?))
}

fn gpu_model_key(name: &str) -> String {
    // lspci includes chip IDs and marketing names in brackets; DXCore and
    // nvidia-smi may differ only in the NVIDIA prefix.
    let name = name.split(" (rev ").next().unwrap_or(name).trim();
    let name = if pci_identity(name).is_some() {
        name.rsplit_once('[').map(|(prefix, _)| prefix.trim()).unwrap_or(name)
    } else { name };
    let name = name.rsplit_once('[').and_then(|(_, tail)| tail.strip_suffix(']'))
        .filter(|label| crate::system::known_discrete_gpu_name(label)).unwrap_or(name);
    let name = name.to_ascii_lowercase();
    name.strip_prefix("nvidia corporation ").or_else(|| name.strip_prefix("nvidia "))
        .unwrap_or(&name).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn linux_gpu_names(vulkan: &str, listing: &str) -> Vec<Value> {
    let adapters = parse_vulkan_gpus(vulkan);
    let mut names: Vec<&str> = adapters.iter()
        .filter(|gpu| gpu.kind == "PHYSICAL_DEVICE_TYPE_DISCRETE_GPU" &&
            !gpu.name.is_empty() && !crate::system::virtual_gpu_name(gpu.name))
        .map(|gpu| gpu.name).collect();
    for row in listing.lines() {
        let Some((_, description)) = row.split_once(char::is_whitespace) else { continue; };
        let Some((kind, name)) = description.trim_start().split_once(':') else { continue; };
        // -nn prints a numeric PCI class before the colon. Prefer the
        // class code so a localized description doesn't hide an adapter.
        let display = match kind.rsplit_once('[').and_then(|(_, code)| code.strip_suffix(']')) {
            Some(code) => matches!(code, "0300" | "0302" | "0380"),
            None => matches!(kind, "VGA compatible controller" | "3D controller" | "Display controller"),
        };
        if !display { continue; }
        let name = name.trim();
        if let Some((vendor, device)) = pci_identity(name) {
            // A known integrated/virtual adapter must not be reintroduced by
            // a name heuristic. Explicitly classified discrete adapters are
            // already present; use PCI fallback only for absent/unknown ones.
            if adapters.iter().any(|gpu| gpu.vendor == Some(vendor) && gpu.device == Some(device)
                && match gpu.kind {
                    "PHYSICAL_DEVICE_TYPE_DISCRETE_GPU" => !gpu.name.is_empty(),
                    "PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU" | "PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU" |
                    "PHYSICAL_DEVICE_TYPE_CPU" => true,
                    _ => false,
                }) { continue; }
        }
        if crate::system::known_discrete_gpu_name(name) &&
            !names.iter().any(|old| gpu_model_key(old) == gpu_model_key(name)) {
            names.push(name);
        }
    }
    gpu_labels(names.into_iter())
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
    let listing = command("lspci", &["-nn"], 6);
    linux_gpu_names(&vulkan, &listing)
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
        // Retry transient probe failures and recognize newly attached cards,
        // without launching external commands for every sample.
        static GPU: Mutex<Option<(Instant, Vec<Value>)>> = Mutex::new(None);
        let mut cache = GPU.lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(60)) {
            *cache = Some((Instant::now(), gpu_names()));
        }
        v["gpus"] = json!(&cache.as_ref().unwrap().1);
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
        if name.is_empty() || crate::system::virtual_gpu_name(name) ||
            (!crate::system::known_discrete_gpu_name(name) &&
                !v["gpus"].as_array().into_iter().flatten()
                    .filter_map(|gpu| gpu["name"].as_str())
                    .any(|old| gpu_model_key(old) == gpu_model_key(name))) { continue; }
        let mut gpu = json!({"name":name,"percent":percent});
        if let (Some(u), Some(t)) = (used, total) {
            if u <= t && t > 0 && t <= u64::MAX / (1 << 20) {
                gpu["memory"] = json!({"total":t<<20,"used":u<<20,"available":(t-u)<<20});
            }
        }
        gpus.push(gpu);
    }
    if !gpus.is_empty() {
        let measured: std::collections::HashSet<_> = gpus.iter()
            .filter_map(|g| g["name"].as_str()).map(gpu_model_key).collect();
        gpus.extend(v["gpus"].as_array().into_iter().flatten()
            .filter(|g| g["name"].as_str().is_some_and(|name| !measured.contains(&gpu_model_key(name))))
            .cloned());
        v["gpus"] = gpus.into();
    }
    v["sampled_at"] = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs_f64()
        .into();
    v["sampler"] = "rust".into();
    v["gpu_classification"] = "discrete-v1".into();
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
    fn gpu_probes_keep_unseen_pci_cards_and_respect_explicit_classification() {
        let vulkan = "GPU0:\n deviceName = AMD Radeon RX Vega\n deviceID = 0x15dd\n vendorID = 0x1002\n deviceType = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU\nGPU1:\n deviceName = NVIDIA GeForce RTX 3060\n vendorID = 0x10de\n deviceID = 0x2504\n deviceType = PHYSICAL_DEVICE_TYPE_DISCRETE_GPU";
        let pci = "00:01.0 VGA compatible controller: AMD Radeon RX Vega [1002:15dd]\n01:00.0 VGA compatible controller: NVIDIA Corporation GA106 [GeForce RTX 3060] [10de:2504] (rev a1)\n02:00.0 3D controller: AMD Radeon RX 7800 XT [1002:747e]";
        assert_eq!(linux_gpu_names(vulkan, pci), [
            json!({"name":"NVIDIA GeForce RTX 3060"}),
            json!({"name":"AMD Radeon RX 7800 XT [1002:747e]"})
        ]);
        let numbered = pci.replace("VGA compatible controller:", "VGA compatible controller [0300]:")
            .replace("3D controller:", "3D controller [0302]:");
        assert_eq!(linux_gpu_names(vulkan, &numbered), linux_gpu_names(vulkan, pci));
        let only_pci = "01:00.0 Display [0380]: NVIDIA GeForce RTX 3080 [10de:2206]\\n01:00.1 Audio [0403]: NVIDIA GeForce RTX 4090";
        assert_eq!(linux_gpu_names("", only_pci), [json!({"name":"NVIDIA GeForce RTX 3080 [10de:2206]"})]);
        assert_eq!(gpu_model_key("NVIDIA Corporation GA106 [GeForce RTX 3060] [10de:2504] (rev a1)"),
            gpu_model_key("NVIDIA GeForce RTX 3060"));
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
