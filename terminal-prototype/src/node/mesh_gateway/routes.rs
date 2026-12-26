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
    // Smoothed milliseconds per 4 MiB, separate for each direction.
    window: Option<(u64, u32)>,
    upload_window: Option<(u64, u32)>,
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
            self.upload_window = None;
            self.failures = self.failures.saturating_add(1);
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct History {
    binding: String,
    paths: BTreeMap<String, Sample>,
}

#[derive(Clone)]
pub(super) struct Routes {
    file: PathBuf,
    binding: String,
    bulk: bool,
    pub(super) upload: bool,
    pub(super) spare: bool,
}

// Called by a download worker before assigning an idle helper. This is a
// local hint only. The proxy repeats the check against the current roster.
pub(crate) fn spare_candidate(state: &Path, endpoint: &str, available: impl Fn(&str)->bool) -> Option<String> {
    if crate::node::route_settings::policy(state,endpoint).ok()?.0=="only" { return None; }
    let current = super::mesh::current_profile(state).ok()??;
    let members = super::mesh::active(state).ok()?;
    let local = members.iter().find(|p| p.same_enrollment(&current))?;
    let target = members.iter().find(|p| p.endpoint == endpoint)?;
    let mut routes = Routes::new(state, local, target);
    routes.bulk = true;
    routes.upload = false;
    let peer = routes.spare_hop(state, local, target, &members, available)?;
    Some(ssh_binding(target,peer))
}

impl Routes {
    pub fn new(state: &Path, local: &Profile, target: &Profile) -> Self {
        let upload = std::env::var_os("WEVIAR_UPLOAD").as_deref() == Some(std::ffi::OsStr::new("1"));
        let download = std::env::var_os("WEVIAR_RANGE_DOWNLOAD").as_deref() == Some(std::ffi::OsStr::new("1"));
        Self {
            upload,
            file: state.join("mesh").join(format!("routes-{}.json", target.endpoint)),
            binding: ssh_binding(local, target),
            bulk: upload || download,
            spare: download && !upload && std::env::var_os("WEVIAR_SPARE_RELAY").as_deref() == Some(std::ffi::OsStr::new("1")),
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
        // Other tests start processes, which briefly inherit this descriptor.
        let held = if cfg!(test) { lock.lock().is_ok() } else { lock.try_lock().is_ok() };
        if !held { return; }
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
        self.ordered(local, target, profiles, RELAY_ATTEMPTS)
    }

    fn ordered<'a>(&self, local: &Profile, target: &Profile, profiles: &'a [Profile], limit: usize)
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
        let mut faster = false;
        if self.bulk {
            // Only compare like-for-like measurements. Do not infer a slow
            // transfer from an idle terminal, an upload or a short probe.
            let measured = |s: &Sample| (if self.upload { s.upload_window } else { s.window }).filter(|(at, ms)|
                s.failures == 0 && *at <= time && time - *at < TTL && *ms > 0);
            let direct = history.paths.get(NATIVE).and_then(measured);
            let measured_relays = relays.iter().filter_map(|(_, s)| s.and_then(measured)).count();
            if measured_relays >= 2 || (direct.is_some() && measured_relays > 0) {
                relays.sort_by_key(|(_, s)| s.and_then(measured).map(|(_, ms)| ms).unwrap_or(u32::MAX));
            }
            if let Some((_, base)) = direct {
                // Require at least a 25% throughput advantage. A very slow
                // target may give one unmeasured candidate a trial.
                faster = relays.first().is_some_and(|(_, sample)| match sample {
                    None => base > 4000,
                    Some(s) => measured(s).is_some_and(|(_, ms)| u64::from(ms)*5 < u64::from(base)*4),
                });
            }
        }
        let prefer_relay = faster || history.paths.get(NATIVE).is_some_and(|s| s.cooling(time))
            && relays.first().is_some_and(|(_, s)| s.is_none_or(|s| !s.cooling(time)));
        let mut paths: Vec<_> = relays.into_iter().take(limit).map(|(p, _)| Some(p)).collect();
        paths.insert(usize::from(prefer_relay), None);
        paths
    }

    // Only borrow when the ordinary ranges prefer the target. Recent SSH
    // success to the helper is sufficient; we do not probe or require a
    // prior large transfer. A previously used relay must still be current.
    pub(super) fn spare_hop<'a>(&self, state: &Path, local: &Profile, target: &Profile,
        profiles: &'a [Profile], available: impl Fn(&str)->bool) -> Option<&'a Profile> {
        if local.ssh_access.is_none() || target.ssh_access.is_none() || local.endpoint == target.endpoint {
            return None;
        }
        let paths = self.ordered(local, target, profiles, MAX_PATHS);
        if !matches!(paths.first(), Some(None)) { return None; }
        let time = now();
        let history = self.load(time);
        let recent = |s: &Sample| s.failures == 0 && s.setup_ms != 0;
        paths.into_iter().flatten().find(|peer| {
            let binding = ssh_binding(target,peer);
            if !available(&binding) {return false;}
            let through = history.paths.get(&binding);
            let first_hop = Self::new(state, local, peer).load(time);
            let direct = first_hop.paths.get(NATIVE);
            if through.is_some_and(|s| s.cooling(time)) || direct.is_some_and(|s| s.cooling(time)) {
                return false;
            }
            through.is_some_and(recent) || direct.is_some_and(recent)
        })
    }

    pub fn record(&self, target: &Profile, relay: Option<&Profile>, setup: Option<Duration>) {
        if self.spare { return; }
        let key = relay.map(|p| ssh_binding(target, p)).unwrap_or_else(|| NATIVE.into());
        self.update(&key, |s, time| {
            // Concurrent ranges often open together. A single outage should
            // count once, and there is no need to rewrite identical hints.
            if s.at != 0 && time - s.at < 1_000 && (s.failures == 0) == setup.is_some() {
                return false;
            }
            s.record(time, setup);
            true
        });
    }

    pub fn delay(&self, target: &Profile, paths: &[Option<&Profile>]) -> Duration {
        let first = paths[0];
        let key = first.map(|p| ssh_binding(target, p)).unwrap_or_else(|| NATIVE.into());
        let history = self.load(now());
        let primary = history.paths.get(&key);
        let mut ms = primary.map_or(1800, |s| {
            if s.failures > 0 { 400 } else { s.setup_ms.saturating_mul(2).clamp(500,3000) }
        });
        // A winning relay can have no recorded native competitor at all:
        // the losing handshake was cancelled, not failed. Give native a
        // chance to recover but do not wait longer than a fraction of a
        // recent working alternative just to start another handshake.
        if first.is_none() {
            let best = paths.iter().flatten()
                .filter_map(|p| history.paths.get(&ssh_binding(target, p)))
                .filter(|s| s.failures == 0 && s.setup_ms > 0)
                .min_by_key(|s| s.setup_ms);
            if let Some(alt) = best {
                if primary.is_none_or(|s| s.failures > 0 || s.at < alt.at
                    || s.setup_ms > alt.setup_ms.saturating_mul(2)) {
                    ms = ms.min((alt.setup_ms / 4).clamp(50, 250));
                }
            }
        }
        Duration::from_millis(ms.into())
    }

    pub fn transfer(&self, target: &Profile, relay: Option<&Profile>) -> Option<Window> {
        (self.bulk && !self.spare).then(|| Window {
            routes: self.clone(), key: relay.map(|p| ssh_binding(target,p)).unwrap_or_else(|| NATIVE.into()),
            bytes: 0, start: None, sampled: false,
        })
    }
}

pub(super) struct Window {
    routes: Routes,
    key: String,
    bytes: usize,
    start: Option<Instant>,
    sampled: bool,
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
        // Bound hint writes even on LAN copies. Always retain the first sample.
        if self.bytes < 4 * 1024 * 1024 || (self.sampled && start.elapsed() < Duration::from_secs(2)) { return false; }
        self.sampled = true;
        let ms = (start.elapsed().as_millis() * (4 * 1024 * 1024) / self.bytes as u128)
            .clamp(1, u32::MAX as u128) as u32;
        self.start = Some(Instant::now());
        self.bytes = 0;
        self.routes.update(&self.key, |s, time| {
            if s.failures != 0 { return false; }
            let window = if self.routes.upload { &mut s.upload_window } else { &mut s.window };
            let smoothed = window.filter(|(at,_)| time.saturating_sub(*at) < TTL)
                .map_or(ms, |(_,old)| ((u64::from(old)*3 + u64::from(ms))/4) as u32);
            *window = Some((time, smoothed));
            s.at = time;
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
    fn spare_needs_recent_ssh_and_cannot_change_the_normal_route() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        std::fs::create_dir(state.join("mesh")).unwrap();
        let mut peers = ['a','b','c','d','e'].map(member);
        let [a,b,_,_,e] = &peers;
        let mut routes = Routes::new(state,a,b);
        routes.bulk = true;
        assert!(routes.spare_hop(state,a,b,&peers,|_|true).is_none());
        // This third candidate is outside the ordinary two-dial budget.
        let observed = Routes::new(state,a,e);
        observed.record(e,None,Some(Duration::from_millis(30)));
        assert_eq!(routes.spare_hop(state,a,b,&peers,|_|true),Some(e));
        assert!(routes.spare_hop(state,a,b,&peers,|id|id!=ssh_binding(b,e)).is_none());
        let order = routes.order(a,b,&peers);
        routes.spare = true;
        routes.record(b,Some(e),None);
        routes.record(b,Some(e),Some(Duration::from_millis(10)));
        assert!(!routes.file.exists());
        assert!(routes.transfer(b,Some(e)).is_none());
        let mut normal = Routes::new(state,a,b);
        normal.bulk = true;
        assert_eq!(normal.order(a,b,&peers),order);
        normal.record(b,None,None);
        assert!(normal.spare_hop(state,a,b,&peers,|_|true).is_none());
        normal.record(b,None,Some(Duration::from_millis(20)));
        observed.update(NATIVE,|s,t|{s.at=t-TTL; true});
        assert!(normal.spare_hop(state,a,b,&peers,|_|true).is_none());
        observed.record(e,None,Some(Duration::from_millis(30)));
        peers[4].incarnation="f".repeat(32);
        assert!(normal.spare_hop(state,&peers[0],&peers[1],&peers,|_|true).is_none());
        // A different member can lend capacity while the first is busy.
        let [a,b,c,d,_]=&peers;
        for peer in [c,d] { Routes::new(state,a,peer).record(peer,None,Some(Duration::from_millis(25))); }
        let skip=ssh_binding(b,c);
        assert_eq!(normal.spare_hop(state,a,b,&peers,|id|id!=skip),Some(d));
    }

    #[test]
    fn winning_relay_shortens_the_next_race_only_for_its_enrollment() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let [local, target, mut hop] = ['a','b','c'].map(member);
        let routes = Routes::new(tmp.path(), &local, &target);
        routes.record(&target, Some(&hop), Some(Duration::from_millis(600)));
        assert_eq!(routes.delay(&target, &[None, Some(&hop)]), Duration::from_millis(150));
        hop.incarnation = "d".repeat(32);
        assert_eq!(routes.delay(&target, &[None, Some(&hop)]), Duration::from_millis(1800));
        routes.record(&target, None, Some(Duration::from_millis(10)));
        assert_eq!(routes.delay(&target, &[None, Some(&hop)]), Duration::from_millis(500));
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
        assert_eq!(routes.delay(target,&order()), Duration::from_millis(500));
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
    fn bulk_compares_native_and_relay_with_margin_and_separate_directions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let [a,b,c] = ['a','b','c'].map(member);
        let mut routes = Routes::new(tmp.path(), &a, &b);
        let choices = [c.clone()];
        routes.bulk = true;
        for (key,ms) in [(NATIVE.to_owned(),1000),(ssh_binding(&b,&c),950)] {
            routes.update(&key, |s,t| { s.at=t; s.window=Some((t,ms)); true });
        }
        assert_eq!(routes.order(&a,&b,&choices)[0],None);
        routes.update(NATIVE, |s,t| { s.window=Some((t,3000)); true });
        assert_eq!(routes.order(&a,&b,&choices)[0],Some(&c));
        routes.upload = true;
        assert_eq!(routes.order(&a,&b,&choices)[0],None);
    }

    #[test]
    fn only_managed_ranges_sample_a_forwarded_download_after_warmup() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("mesh")).unwrap();
        let [a, b, c] = ['a','b','c'].map(member);
        let mut routes = Routes::new(tmp.path(), &a, &b);
        routes.bulk = true;
        routes.record(&b, Some(&c), Some(Duration::from_millis(50)));
        let mut window = routes.transfer(&b, Some(&c)).unwrap();
        assert!(!window.observe(256 * 1024));
        assert!(!window.observe(4 * 1024 * 1024 - 1));
        assert!(window.observe(1));
        assert!(!window.observe(4 * 1024 * 1024));
        window.start = Some(Instant::now() - Duration::from_secs(3));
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
