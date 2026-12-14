//! Short-lived hints shared by independent SSH ProxyCommand processes.
//! Iroh owns IP/public-relay selection. We can only choose between the
//! target itself and an authenticated hop through another current member.
use super::{mesh::Profile, RELAY_ATTEMPTS};
use crate::node::transport::ssh_binding;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const TTL: u64 = 300_000;
const MAX_PATHS: usize = 64;
const NATIVE: &str = "native";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[derive(Default, Deserialize, Serialize)]
struct Sample {
    at: u64,
    failures: u8,
    setup_ms: u32,
    // Elapsed time for a 4 MiB window of a managed range download.
    window: Option<(u64, u32)>,
}

impl Sample {
    fn cooling(&self, time: u64) -> bool {
        self.failures > 0 && time.saturating_sub(self.at) < (20_000 << (self.failures - 1).min(2))
    }

    fn record(&mut self, time: u64, setup: Option<Duration>) {
        self.at = time;
        if let Some(duration) = setup {
            let ms = duration.as_millis().clamp(1, 60_000) as u32;
            self.setup_ms = if self.setup_ms == 0 { ms } else { (self.setup_ms.min(60_000) * 3 + ms) / 4 };
            self.failures = 0;
        } else {
            self.window = None;
            self.failures = self.failures.saturating_add(1);
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct History {
    binding: String,
    paths: BTreeMap<String, Sample>,
}

pub(super) struct Routes {
    file: PathBuf,
    binding: String,
    bulk: bool,
}

impl Routes {
    pub fn new(state: &Path, local: &Profile, target: &Profile) -> Self {
        Self {
            file: state.join("mesh").join(format!("routes-{}.json", target.endpoint)),
            binding: ssh_binding(local, target),
            bulk: std::env::var_os("WEVIAR_RANGE_DOWNLOAD").as_deref() == Some(std::ffi::OsStr::new("1")),
        }
    }

    fn load(&self, time: u64) -> History {
        let mut history = File::open(&self.file).ok()
            .and_then(|f| {
                let mut bytes = Vec::new();
                f.take(32 * 1024 + 1).read_to_end(&mut bytes).ok()?;
                if bytes.len() > 32 * 1024 { return None; }
                serde_json::from_slice::<History>(&bytes).ok()
            })
            .filter(|h| h.binding == self.binding && h.paths.len() <= MAX_PATHS)
            .unwrap_or_else(|| History { binding: self.binding.clone(), ..History::default() });
        history.paths.retain(|_, s| s.at <= time && time - s.at < TTL);
        history
    }

    // Hints are optional. Never wait for another proxy or hold a file lock
    // across a network operation. Re-read on update to merge parallel ranges.
    fn update(&self, key: &str, change: impl FnOnce(&mut Sample, u64) -> bool) {
        let Ok(lock) = OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(self.file.with_extension("lock")) else { return };
        if lock.try_lock().is_err() { return; }
        let time = now();
        let mut history = self.load(time);
        if !change(history.paths.entry(key.into()).or_default(), time) { return; }
        if history.paths.len() > MAX_PATHS {
            if let Some((old, _)) = history.paths.iter()
                .filter(|(k, _)| *k != NATIVE && *k != key).min_by_key(|(_, s)| s.at) {
                history.paths.remove(&old.clone());
            }
        }
        // Unlike a durable receipt this hint may be dropped on contention.
        // Do not stall a live SSH stream retrying a Windows sharing violation.
        if let Some(parent) = self.file.parent() {
            if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(parent) {
                if serde_json::to_writer(&mut tmp, &history).is_ok() {
                    let _ = tmp.persist(&self.file);
                }
            }
        }
    }

    pub fn order<'a>(&self, local: &Profile, target: &Profile, profiles: &'a [Profile])
        -> Vec<Option<&'a Profile>> {
        let time = now();
        let history = self.load(time);
        let mut relays: Vec<_> = profiles.iter()
            .filter(|p| p.ssh_access.is_some() && p.endpoint != local.endpoint && p.endpoint != target.endpoint)
            .map(|p| (p, history.paths.get(&ssh_binding(target, p)))).collect();
        // Untried members precede failed ones. A stable roster must not cause
        // the same two unavailable peers to monopolise every fallback.
        relays.sort_by_key(|(_, sample)| match sample {
            Some(s) if s.failures == 0 => (0, s.setup_ms as u64),
            None => (1, 0),
            Some(s) => (if s.cooling(time) { 3 } else { 2 }, s.at),
        });
        if self.bulk {
            // Only compare like-for-like measurements. Do not infer a slow
            // transfer from an idle terminal, an upload or a short probe.
            let measured = |s: &Sample| s.window.filter(|(at, ms)|
                s.failures == 0 && *at <= time && time - *at < TTL && *ms > 0);
            if relays.iter().filter_map(|(_, s)| s.and_then(measured)).count() >= 2 {
                relays.sort_by_key(|(_, s)| s.and_then(measured).map(|(_, ms)| ms).unwrap_or(u32::MAX));
            }
        }
        let prefer_relay = history.paths.get(NATIVE).is_some_and(|s| s.cooling(time))
            && relays.first().is_some_and(|(_, s)| s.is_none_or(|s| !s.cooling(time)));
        let mut paths: Vec<_> = relays.into_iter().take(RELAY_ATTEMPTS).map(|(p, _)| Some(p)).collect();
        paths.insert(usize::from(prefer_relay), None);
        paths
    }

    pub fn record(&self, target: &Profile, relay: Option<&Profile>, setup: Option<Duration>) {
        // The normal first choice needs no hint. Only clear a previous
        // failure when the target itself becomes reachable again.
        if relay.is_none() && setup.is_some() && !self.file.exists() { return; }
        let key = relay.map(|p| ssh_binding(target, p)).unwrap_or_else(|| NATIVE.into());
        self.update(&key, |s, time| {
            if key == NATIVE && setup.is_some() && s.failures == 0 { return false; }
            // Concurrent ranges often open together. A single outage should
            // count once, and there is no need to rewrite identical hints.
            if s.at != 0 && time - s.at < 1_000 && (s.failures == 0) == setup.is_some() {
                return false;
            }
            s.record(time, setup);
            true
        });
    }

    pub fn download(self, target: &Profile, relay: Option<&Profile>) -> Option<Window> {
        let relay = relay?;
        self.bulk.then(|| Window {
            routes: self, key: ssh_binding(target, relay),
            bytes: 0, start: None,
        })
    }
}

pub(super) struct Window {
    routes: Routes,
    key: String,
    bytes: usize,
    start: Option<Instant>,
}

impl Window {
    pub fn observe(&mut self, count: usize) -> bool {
        self.bytes += count;
        let Some(start) = self.start else {
            // Skip key exchange and initial file-open latency.
            if self.bytes >= 256 * 1024 {
                self.start = Some(Instant::now());
                self.bytes = 0;
            }
            return false;
        };
        if self.bytes < 4 * 1024 * 1024 { return false; }
        let ms = start.elapsed().as_millis().clamp(1, u32::MAX as u128) as u32;
        self.routes.update(&self.key, |s, time| {
            if s.at == 0 || s.failures != 0 { return false; }
            s.window = Some((time, ms));
            true
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: char) -> Profile {
        Profile {
            endpoint: id.to_string().repeat(64), member: id.to_string().repeat(64),
            incarnation: id.to_string().repeat(32), name: id.to_string(),
            ssh_access: Some(weviar_core::identity::SshAccess {
                user: "fixture".into(), control_port: 18769, public_key: String::new(), host_keys: vec![],
            }), native_access: None,
        }
    }

    #[test]
    fn native_only_members_are_not_selected_as_ssh_relays() {
        let tmp = tempfile::tempdir().unwrap();
        let [local, target, mut phone, relay] = ['a', 'b', 'c', 'd'].map(member);
        phone.ssh_access = None;
        phone.native_access = Some(weviar_core::identity::NativeAccess {
            protocol: 1, ca_der: "route-only-fixture".into(),
        });
        let profiles = [phone, relay.clone()];
        let routes = Routes::new(tmp.path(), &local, &target);
        assert_eq!(routes.order(&local, &target, &profiles), [None, Some(&profiles[1])]);
    }

    #[test]
    fn a_new_proxy_reaches_the_third_member_and_rechecks_the_target_after_cooldown() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let members = ['a', 'b', 'c', 'd', 'e'].map(member);
        let [local, target, c, d, e] = &members;
        let routes = Routes::new(tmp.path(), local, target);
        let order = || Routes::new(tmp.path(), local, target).order(local, target, &members);
        routes.record(target, None, Some(Duration::from_millis(15)));
        assert!(!routes.file.exists());
        assert_eq!(order(), [None, Some(c), Some(d)]);
        for path in order() { routes.record(target, path, None); }
        assert_eq!(order()[0], Some(e));
        routes.record(target, Some(e), Some(Duration::from_millis(120)));
        assert_eq!(order()[0], Some(e));
        routes.update(NATIVE, |s, _| { s.at -= 21_000; true });
        assert_eq!(order()[0], None);
        routes.record(target, None, Some(Duration::from_millis(50)));
        assert_eq!(order()[0], None);
    }

    #[test]
    fn only_fresh_comparable_download_windows_change_the_relay_order() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let [a, b, c, d] = ['a','b','c','d'].map(member);
        let mut routes = Routes::new(tmp.path(), &a, &b);
        let choices = [c.clone(), d.clone()];
        routes.record(&b, None, None);
        for (relay, setup, ms) in [(&c, 40, 800), (&d, 90, 200)] {
            routes.record(&b, Some(relay), Some(Duration::from_millis(setup)));
            routes.update(&ssh_binding(&b, relay), |s, t| { s.window = Some((t, ms)); true });
        }
        routes.bulk = false;
        assert_eq!(routes.order(&a, &b, &choices)[0], Some(&c));
        routes.bulk = true;
        assert_eq!(routes.order(&a, &b, &choices)[0], Some(&d));
        routes.update(&ssh_binding(&b, &d), |s, t| { s.window = Some((t - TTL, 200)); true });
        assert_eq!(routes.order(&a, &b, &choices)[0], Some(&c));
        routes.record(&b, Some(&c), None);
        assert_eq!(routes.order(&a, &b, &choices)[0], Some(&d));
    }

    #[test]
    fn only_managed_ranges_sample_a_forwarded_download_after_warmup() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let [a, b, c] = ['a','b','c'].map(member);
        let mut routes = Routes::new(tmp.path(), &a, &b);
        routes.bulk = true;
        routes.record(&b, Some(&c), Some(Duration::from_millis(50)));
        let mut window = routes.download(&b, Some(&c)).unwrap();
        assert!(!window.observe(256 * 1024));
        assert!(!window.observe(4 * 1024 * 1024 - 1));
        assert!(window.observe(1));
        let routes = Routes::new(tmp.path(), &a, &b);
        let key = ssh_binding(&b, &c);
        assert!(routes.load(now()).paths[&key].window.is_some());
        routes.record(&b, Some(&c), None);
        assert!(routes.load(now()).paths[&key].window.is_none());
    }

    #[test]
    fn reentry_or_invalid_history_cannot_restore_an_old_relay_preference() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let [a, mut b, c, d] = ['a','b','c','d'].map(member);
        let mut choices = [c, d];
        let routes = Routes::new(tmp.path(), &a, &b);
        routes.record(&b, None, None);
        routes.record(&b, Some(&choices[1]), Some(Duration::from_millis(8)));
        assert_eq!(routes.order(&a, &b, &choices)[0], Some(&choices[1]));
        choices[1].incarnation = "f".repeat(32);
        assert_eq!(routes.order(&a, &b, &choices)[0], Some(&choices[0]));
        b.incarnation = "e".repeat(32);
        assert_eq!(Routes::new(tmp.path(), &a, &b).order(&a, &b, &choices)[0], None);
        std::fs::write(&routes.file, b"{").unwrap();
        assert_eq!(routes.order(&a, &b, &choices)[0], None);
    }
}
