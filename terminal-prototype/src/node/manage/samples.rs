use super::{jobs, Host};
use anyhow::{anyhow, bail, ensure, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Entry {
    value: Option<Arc<Value>>,
    stamp: Option<f64>,
    refreshing: bool,
    fingerprint: Value,
    error: Option<(Instant, String)>,
}
#[derive(Default)]
pub struct Snapshots {
    environment: Arc<Mutex<Entry>>,
    processes: Arc<Mutex<Entry>>,
    versions: Mutex<Option<(Instant, Value, Vec<Value>)>>,
}

fn sample(
    slot: &Arc<Mutex<Entry>>,
    key: Value,
    force: bool,
    expired: impl FnOnce(&Entry) -> bool,
    load: impl FnOnce() -> Result<Value> + Send + 'static,
) -> (Option<Arc<Value>>, Value) {
    let mut current = slot.lock().unwrap_or_else(|e| e.into_inner());
    if !current.refreshing
        && (force
            || ((current.value.is_none() || current.fingerprint != key || expired(&current))
                && current
                    .error
                    .as_ref()
                    .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(5))))
    {
        current.refreshing = true;
        let slot = Arc::clone(slot);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(load))
                .unwrap_or_else(|_| Err(anyhow!("资源采样失败。")));
            let mut state = slot.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(value) => {
                    state.value = Some(Arc::new(value));
                    state.stamp = Some(jobs::now());
                    state.fingerprint = key;
                    state.error = None;
                }
                Err(e) => {
                    state.error = Some((Instant::now(), e.to_string()));
                }
            }
            state.refreshing = false;
        });
    }
    let mut status = json!({"sampled_at":current.stamp,"refreshing":current.refreshing});
    if let Some((_, msg)) = &current.error {
        status["warning"] = msg.clone().into();
    }
    (current.value.clone(), status)
}
fn environment(app: &Path) -> Result<Value> {
    let tools = [
        "python", "python3", "node", "npm", "pnpm", "git", "uv", "cargo", "rustc", "docker",
        "rclone",
    ];
    let mut rows =
        vec![json!({"name":"节点 Rust","installed":true,"version":super::super::version(app)?})];
    // Four simultaneous CLI version probes match the old sampler's ceiling.
    for chunk in tools.chunks(4) {
        std::thread::scope(|s| {
            let jobs: Vec<_> = chunk
                .iter()
                .map(|&name| {
                    s.spawn(move || {
                        let mut info = jobs::version(app, name);
                        info["name"] = name.into();
                        info
                    })
                })
                .collect();
            for job in jobs {
                rows.push(job.join().unwrap());
            }
        });
    }
    Ok(json!({"platform":super::super::resources::os_release(),"arch":super::super::resources::machine(),"tools":rows}))
}

fn rows() -> Result<Value> {
    let n = crate::system::logical_cpus().unwrap_or(1);
    let raw = crate::system::processes(n)?;
    Ok(serde_json::from_str(&raw)?)
}
pub(super) fn hostname() -> String {
    hostname::get()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Snapshots {
    pub(super) fn environment(&self, app: &Path, state: &Path, force: bool) -> Result<Value> {
        let values = [
            jobs::job_status(state, "claude-code")?,
            jobs::job_status(state, "codex")?,
        ];
        let mut key = json!(values
            .iter()
            .map(|v| (&v["id"], &v["phase"]))
            .collect::<Vec<_>>());
        if values.iter().any(jobs::busy) {
            let state = self.environment.lock().unwrap_or_else(|e| e.into_inner());
            if state.value.is_some() {
                key = state.fingerprint.clone();
            }
        }
        let app = app.to_owned();
        let (value, mut status) = sample(
            &self.environment,
            key,
            force,
            |_| false,
            move || environment(&app),
        );
        let fallback =
            json!({"platform":super::super::resources::os_release(),"arch":super::super::resources::machine(),"tools":[]});
        for (k, v) in value.as_deref().unwrap_or(&fallback).as_object().unwrap() {
            status[k] = v.clone();
        }
        Ok(status)
    }
    pub(super) fn processes(&self, query: &str, force: bool) -> Result<Value> {
        ensure!(query.chars().count() <= 256, "进程查询无效。");
        let q = caseless::default_case_fold_str(query.trim());
        let (value, mut status) = sample(
            &self.processes,
            Value::Null,
            force,
            |v| q.is_empty() && v.stamp.is_some_and(|t| jobs::now() - t >= 5.),
            rows,
        );
        let mut matches: Vec<_> = value
            .as_deref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|row| {
                q.is_empty()
                    || row["pid"].as_u64().is_some_and(|p| q == p.to_string())
                    || row["name"]
                        .as_str()
                        .is_some_and(|s| caseless::default_case_fold_str(s).contains(&q))
            })
            .collect();
        matches.sort_unstable_by_key(|r| {
            (
                std::cmp::Reverse(r["memory"].as_u64().unwrap_or(0)),
                r["pid"].as_u64().unwrap_or(0),
            )
        });
        status["total"] = matches.len().into();
        matches.truncate(300);
        status["processes"] = json!(matches);
        status["protected_pid"] = std::process::id().into();
        status["cpu_note"] =
            "原生区间采样：Windows 为整机占用率，Linux/macOS 为按逻辑核计的使用率；首次采样未知。"
                .into();
        Ok(status)
    }
    pub(crate) fn invalidate_agents(&self) {
        *self.versions.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    pub(super) fn agents(&self, h: &impl Host) -> Result<Value> {
        let local = h.local()?;
        let skills = super::super::components::managed_skills(h.state());
        let mut jobs = vec![];
        for kind in ["claude-code", "codex"] {
            jobs.push(jobs::job_status(h.state(), kind)?);
        }
        let key = json!(jobs
            .iter()
            .map(|v| (&v["id"], &v["phase"]))
            .collect::<Vec<_>>());
        let mut cached = self.versions.lock().unwrap_or_else(|e| e.into_inner());
        if cached
            .as_ref()
            .is_none_or(|(at, old, _)| old != &key || at.elapsed() >= Duration::from_secs(300))
        {
            let mut info: Vec<Value> = ["claude", "codex"]
                .iter()
                .map(|n| jobs::version(h.app(), n))
                .collect();
            if info[0]["installed"] == true {
                info[0]["sdk"] = super::super::components::sdk_status(h.app());
            }
            *cached = Some((Instant::now(), key, info));
        }
        let mut values = cached.as_ref().unwrap().2.clone();
        drop(cached);
        for ((v, kind), job) in values.iter_mut().zip(["claude-code", "codex"]).zip(jobs) {
            v["id"] = kind.into();
            v["ready"] = local["capabilities"]
                .as_array()
                .is_some_and(|c| {
                    c.contains(&json!(if kind == "codex" {
                        "agent.codex.delegate"
                    } else {
                        "agent.claude-code.console"
                    }))
                })
                .into();
            v["skill"] = skills.iter().any(|s| s == kind).into();
            if kind == "claude-code" {
                let diagnostic = h.claude_diagnostic();
                if v["ready"] != true || diagnostic["checking"] == true {
                    v["diagnostic"] = diagnostic;
                }
            }
            v["job"] = job;
        }
        Ok(json!({"agents":values,"npm":super::super::components::user_executable("npm").is_some(),"codex_owner_tasks":true}))
    }
}
pub(super) fn terminate(params: &Value) -> Result<Value> {
    let pid = params["pid"]
        .as_u64()
        .filter(|&n| n > 1 && n <= i32::MAX as u64 && n != std::process::id() as u64)
        .ok_or_else(|| anyhow!("不能结束系统或当前节点进程，请使用节点重启。"))?
        as u32;
    let identity = super::text(params, "identity")?;
    let mut parts = identity.split(':');
    ensure!(
        parts.next() == Some("native-v1")
            && parts.next().and_then(|s| s.parse::<u32>().ok()) == Some(pid),
        "进程 PID 或启动身份无效，请刷新列表。"
    );
    let stamp = parts
        .next()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| anyhow!("原生进程身份无效，请刷新列表。"))?;
    ensure!(parts.next().is_none(), "原生进程身份无效，请刷新列表。");
    match crate::system::wevia_system_terminate(pid, stamp) {
        0 => Ok(json!({"accepted":true})),
        1 => bail!("进程已退出或 PID 已复用，请刷新列表。"),
        3 => bail!("当前系统无法按启动身份结束进程。"),
        _ => bail!("目标账户无权结束该进程，或进程已退出。"),
    }
}
