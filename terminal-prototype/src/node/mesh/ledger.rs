//! Portable domain history. Signatures authorize changes against an observed
//! roster. Members have no parent device and do not inherit its lifetime.
use super::{hash, hex_id, verify_prefixed, Profile};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const LIMIT: usize = 2048;
pub(super) const CONTEXT: &[u8] = b"Weviar/domain-checkpoint/v1\0";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Instance {
    pub member: String,
    pub incarnation: String,
}

impl From<&Profile> for Instance {
    fn from(p: &Profile) -> Self {
        Self { member: p.member.clone(), incarnation: p.incarnation.clone() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Change {
    Create(Profile),
    Migrate(Profile),
    Unify { local_heads: BTreeSet<String>, remote: Consent },
    Include(Profile),
    Remove(Instance),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Consent {
    pub domain: String,
    pub target: String,
    pub actor: Instance,
    pub heads: BTreeSet<String>,
    pub signature: String,
}

impl Consent {
    pub fn message(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(&self.domain, &self.target, &self.actor, &self.heads))?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Checkpoint {
    pub domain: String,
    pub parents: BTreeSet<String>,
    pub actor: Instance,
    pub change: Change,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Signed {
    pub checkpoint: Checkpoint,
    pub signature: String,
}

impl Signed {
    pub fn id(&self) -> Result<String> {
        Ok(hash(&serde_json::to_vec(&self.checkpoint)?))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    pub version: u8,
    pub domain: String,
    pub entries: BTreeMap<String, Signed>,
}

#[derive(Default)]
pub(super) struct View {
    pub members: BTreeMap<Instance, Profile>,
    pub removed: BTreeSet<Instance>,
}

impl View {
    fn permits(&self, instance: &Instance) -> bool {
        self.members.contains_key(instance) && !self.removed.contains(instance)
    }

    pub fn active(&self) -> Vec<Profile> {
        self.members.iter().filter(|(i, _)| self.permits(i)).map(|(_, p)| p.clone()).collect()
    }
}

// A bitset keeps the causal frontier cheap even when a device has been away
// for a long time. The protocol bounds history before allocating this matrix.
type Ancestors = Vec<u64>;

fn contains(set: &Ancestors, i: usize) -> bool {
    set[i / 64] & (1 << (i % 64)) != 0
}

impl Proof {
    pub fn union(&mut self, rhs: &Self) -> Result<bool> {
        ensure!(rhs.version == 1, "织域名册版本不匹配。");
        let before = self.entries.len();
        for (id, entry) in &rhs.entries {
            if !self.entries.contains_key(id) {
                ensure!(self.entries.len() < LIMIT, "织域成员变更历史过大。");
                self.entries.insert(id.clone(), entry.clone());
            }
        }
        self.domain = self.canonical()?;
        Ok(before != self.entries.len())
    }

    pub fn canonical(&self) -> Result<String> {
        let mut explicit = None;
        let mut migrated = None;
        for (id,e) in &self.entries {
            match e.checkpoint.change {
                Change::Create(_) => { ensure!(explicit.is_none(), "独立创建的织域不能自动合并。"); explicit=Some(id); }
                Change::Migrate(_) if migrated.is_none() => migrated=Some(id),
                _ => (),
            }
        }
        explicit.or(migrated).cloned().context("缺少织域创域记录。")
    }

    pub fn heads(&self) -> BTreeSet<String> {
        let mut heads: BTreeSet<_> = self.entries.keys().cloned().collect();
        for entry in self.entries.values() {
            for parent in &entry.checkpoint.parents { heads.remove(parent); }
        }
        heads
    }

    pub fn verify(&self) -> Result<View> {
        ensure!(self.version == 1 && !self.entries.is_empty() && self.entries.len() <= LIMIT
            && hex_id(&self.domain, 64), "织域名册格式无效。");
        ensure!(self.canonical()? == self.domain, "织域标识与其创域记录不符。");
        let mut children = BTreeMap::<&str, Vec<&str>>::new();
        let mut counts = BTreeMap::<&str, usize>::new();
        let mut ready = BTreeSet::<&str>::new();
        for (id, entry) in &self.entries {
            let c = &entry.checkpoint;
            ensure!(hex_id(id, 64) && entry.id()? == *id, "织域变更摘要无效。");
            ensure!(hex_id(&c.actor.member, 64) && hex_id(&c.actor.incarnation, 32), "织域签名身份无效。");
            verify_prefixed(&c.actor.member, CONTEXT, &serde_json::to_vec(c)?, &entry.signature)?;
            match &c.change {
                Change::Create(p) | Change::Migrate(p) => {
                    p.validate()?;
                    ensure!(c.domain.is_empty() && c.parents.is_empty()
                        && c.actor == Instance::from(p), "创域记录无效。");
                    ready.insert(id);
                }
                change => {
                    ensure!(hex_id(&c.domain,64) && !c.parents.is_empty() && c.parents.len() <= LIMIT,
                        "织域变更缺少历史依据。");
                    match change {
                        Change::Include(p) => p.validate()?,
                        Change::Remove(i) => ensure!(hex_id(&i.member, 64)
                            && hex_id(&i.incarnation, 32), "退役身份无效。"),
                        Change::Unify {local_heads, remote} => {
                            ensure!(!local_heads.is_empty() && !remote.heads.is_empty()
                                && local_heads.union(&remote.heads).eq(c.parents.iter())
                                && c.domain != remote.domain && remote.target == c.domain,
                                "原网络迁入确认无效。");
                            verify_prefixed(&remote.actor.member, super::MIGRATION_CONTEXT, &remote.message()?, &remote.signature)?;
                        }
                        _ => unreachable!(),
                    }
                    for h in &c.parents {
                        ensure!(self.entries.contains_key(h), "织域记录未包含完整的历史依据。");
                        children.entry(h).or_default().push(id);
                    }
                    counts.insert(id, c.parents.len());
                }
            }
        }
        let width = self.entries.len().div_ceil(64);
        let mut positions = BTreeMap::new();
        let mut closure: Vec<Ancestors> = Vec::new();
        let mut ordered = Vec::new();
        let mut ids=Vec::new();
        while let Some(id) = ready.pop_first() {
            let c = &self.entries[id].checkpoint;
            let mut ancestors = vec![0; width];
            for parent in &c.parents {
                let pos: usize = *positions.get(parent.as_str()).context("无效织域历史。")?;
                for (a, b) in ancestors.iter_mut().zip(&closure[pos]) { *a |= b; }
                ancestors[pos / 64] |= 1 << (pos % 64);
            }
            let index = ordered.len();
            ordered.push(c);
            ids.push(id);
            closure.push(ancestors);
            positions.insert(id, index);
            for child in children.get(id).into_iter().flatten() {
                let remaining = counts.get_mut(child).context("无效织域历史。")?;
                *remaining -= 1;
                if *remaining == 0 { ready.insert(*child); }
            }
        }
        ensure!(ordered.len() == self.entries.len(), "织域历史无法回溯到创域记录。");
        let roots = ordered.iter().enumerate().filter(|(_,c)|matches!(c.change,Change::Create(_)|Change::Migrate(_)))
            .map(|(i,_)|(i,ids[i])).collect::<Vec<_>>();
        let unions = ordered.iter().enumerate().filter_map(|(i,c)| match &c.change {
            Change::Unify{remote,..}=>Some((i,c.domain.as_str(),remote.domain.as_str())),_=>None,
        }).collect::<Vec<_>>();
        let check_domain = |subset:&Ancestors, expected:&str| -> Result<()> {
            let present: BTreeSet<_> = roots.iter().filter(|(i,_)|contains(subset,*i)).map(|(_,id)|*id).collect();
            ensure!(present.contains(expected), "名册变更没有已信任的织域起点。");
            let mut linked = BTreeSet::from([expected]);
            loop {
                let before=linked.len();
                for &(i,a,b) in &unions {
                    if contains(subset,i) && (linked.contains(a) || linked.contains(b)) {
                        linked.insert(a); linked.insert(b);
                    }
                }
                if before==linked.len(){break;}
            }
            ensure!(present.is_subset(&linked),"不同织域之间缺少双方确认的原网络迁入记录。");
            Ok(())
        };
        let basis = |heads:&BTreeSet<String>| -> Result<Ancestors> {
            let mut out=vec![0;width];
            for h in heads {
                let i=*positions.get(h.as_str()).context("未知迁入历史依据。")?;
                for (a,b) in out.iter_mut().zip(&closure[i]){*a |= b;}
                out[i/64] |= 1 << (i%64);
            }
            Ok(out)
        };
        for (i, c) in ordered.iter().enumerate() {
            if matches!(c.change,Change::Create(_)|Change::Migrate(_)) {continue;}
            if let Change::Unify{local_heads,remote}=&c.change {
                let a=basis(local_heads)?;
                let b=basis(&remote.heads)?;
                check_domain(&a,&c.domain)?;
                check_domain(&b,&remote.domain)?;
                ensure!(resolve(&ordered,&closure,&a)?.permits(&c.actor)
                    && resolve(&ordered,&closure,&b)?.permits(&remote.actor),
                    "原网络迁入缺少双方有效成员的确认。");
                continue;
            }
            check_domain(&closure[i],&c.domain)?;
            // A linear continuation can share the view for its exact frontier,
            // but verification always checks the signed causal basis, not arrival order.
            let v = resolve(&ordered, &closure, &closure[i])?;
            ensure!(v.permits(&c.actor), "成员身份无权签署此织域变更。");
            match &c.change {
                Change::Include(p) => {
                    let key = Instance::from(p);
                    ensure!(!v.removed.contains(&key), "不能重放已退役的入域身份。");
                    ensure!(!v.members.iter().any(|(other, existing)| v.permits(other) && other != &key
                        && (other.member == key.member || existing.endpoint == p.endpoint
                            || existing.public_key == p.public_key)), "旧成员身份尚未退役。");
                    if let Some(prev) = v.members.get(&key) {
                        ensure!(prev == p, "相同入域身份对应多个设备资料。");
                    }
                }
                Change::Remove(key) => {
                    ensure!(v.members.contains_key(key), "无法退役未知的入域身份。");
                }
                _ => unreachable!(),
            }
        }
        let all=vec![u64::MAX;width];
        check_domain(&all,&self.domain)?;
        resolve(&ordered,&closure,&all)
    }
}

fn resolve(ordered: &[&Checkpoint], closure: &[Ancestors], subset: &Ancestors) -> Result<View> {
    let mut retired_at = BTreeMap::<&Instance, Vec<usize>>::new();
    for (i,c) in ordered.iter().enumerate().filter(|(i,_)| contains(subset, *i)) {
        if let Change::Remove(key) = &c.change { retired_at.entry(key).or_default().push(i); }
    }
    let observed_retirements = retired_at.clone();
    for (target, indices) in &mut retired_at {
        indices.retain(|&i| {
            let actor=&ordered[i].actor;
            observed_retirements.get(actor).is_none_or(|withdrawals|
                withdrawals.iter().all(|&r| i==r || contains(&closure[r],i)
                    || ordered[r].actor == **target))
        });
    }
    retired_at.retain(|_,indices|!indices.is_empty());
    let mut view = View::default();
    let mut claims: BTreeMap<Instance, Vec<(usize, &Profile)>> = BTreeMap::new();
    for (i,c) in ordered.iter().enumerate().filter(|(i,_)| contains(subset, *i)) {
        let p = match &c.change {
            Change::Create(p) | Change::Migrate(p) => p,
            Change::Unify {..} => continue,
            Change::Include(p) => {
                if !claims.contains_key(&c.actor) { continue; }
                // Unknown grants made on a stale branch cannot acquire fresh
                // authority from a key after its enrollment is withdrawn.
                if retired_at.get(&c.actor).is_some_and(|rs| rs.iter().any(|r| !contains(&closure[*r], i))) {
                    continue;
                }
                p
            }
            Change::Remove(key) => {
                if claims.contains_key(&c.actor) && retired_at.get(key).is_some_and(|rs|rs.contains(&i)) {
                    view.removed.insert(key.clone());
                }
                continue;
            }
        };
        let key = Instance::from(p);
        claims.entry(key).or_default().push((i, p));
    }
    for (key, versions) in claims {
        let profile = versions[0].1;
        ensure!(versions.iter().all(|(_,p)| *p == profile), "相同入域身份对应多个设备资料。");
        // Re-enrollment must observe earlier removals of this stable member.
        // A later removal of another generation must not cancel an older
        // terminal tombstone or make a retired SSH key live again.
        let valid = versions.iter().any(|(i,_)| {
            retired_at.iter().all(|(withdrawn, rs)| withdrawn.member != key.member
                || **withdrawn == key || rs.iter().all(|r|
                    contains(&closure[*i], *r) || contains(&closure[*r], *i)))
        });
        if valid { view.members.insert(key, profile.clone()); }
    }
    // Conflicting first joins from disconnected views never produce two live
    // accounts/endpoints for one device. Removal remains possible by generation.
    let mut seen = BTreeMap::new();
    let mut conflict = BTreeSet::new();
    for (key,p) in &view.members {
        if view.removed.contains(key) { continue; }
        for attr in [("member", &p.member), ("endpoint", &p.endpoint), ("login", &p.public_key)] {
            if let Some(other) = seen.insert(attr, key.clone()) {
                conflict.insert(other);
                conflict.insert(key.clone());
            }
        }
    }
    for key in conflict { view.members.remove(&key); }
    Ok(view)
}
