//! Portable domain history. Signatures authorize changes against an observed
//! roster. Members have no parent device and do not inherit its lifetime.
use crate::identity::{hash, hex_id, verify_prefixed, MemberRef, NativeAccess, Profile, SigningIdentity};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// A normal history can always append a withdrawal for every enrollment it
// contains. Reads and transport use the larger envelope, including on a newly
// reconnected node with a full pre-upgrade history.
pub const CHANGE_LIMIT: usize = 2048;
pub const LIMIT: usize = CHANGE_LIMIT * 2;
pub const NORMAL_PROOF_BYTES: usize = 4 << 20;
pub const STORED_PROOF_BYTES: usize = 7 << 20;
pub const CONTEXT: &[u8] = crate::identity::CHECKPOINT_CONTEXT;

/// Desktop previews enforce the withdrawal reserve even before pruning.
/// Native nodes apply it to the final ledger inside the commit lock.
pub enum ReserveCheck { OnMerge, OnCommit }

impl ReserveCheck {
    pub(crate) fn verify(&self, proof: &Proof) -> Result<View> {
        match self {
            Self::OnMerge => proof.verify_with_reserve(),
            Self::OnCommit => proof.verify(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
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
pub enum Change {
    Create(Profile),
    Migrate(Profile),
    Unify { local_heads: BTreeSet<String>, remote: Consent },
    Include(Profile),
    Confirm { members: BTreeSet<Instance> },
    Remove(Instance),
    ControlPort(u16),
    NativeAccess(NativeAccess),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consent {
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
pub struct Checkpoint {
    pub domain: String,
    pub parents: BTreeSet<String>,
    pub actor: Instance,
    pub change: Change,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed {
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
pub struct Proof {
    pub version: u8,
    pub domain: String,
    pub entries: BTreeMap<String, Signed>,
}

#[derive(Clone, Default)]
pub struct View {
    pub members: BTreeMap<Instance, Profile>,
    pub removed: BTreeSet<Instance>,
    pub latest: BTreeMap<String, Profile>,
    conflicts: BTreeSet<Instance>,
    pub witnessed_unions: BTreeSet<(String, String)>,
}

impl View {
    pub fn permits(&self, instance: &Instance) -> bool {
        self.members.contains_key(instance) && !self.removed.contains(instance) && !self.conflicts.contains(instance)
    }

    pub fn conflicted(&self) -> Vec<Profile> {
        self.conflicts.iter().filter_map(|key|self.members.get(key).cloned()).collect()
    }

    pub fn iter_active(&self) -> impl Iterator<Item = &Profile> {
        self.members.iter().filter(|(i, _)| !self.removed.contains(*i) && !self.conflicts.contains(*i))
            .map(|(_, p)| p)
    }

    pub fn active(&self) -> Vec<Profile> {
        self.iter_active().cloned().collect()
    }

    pub fn active_member(&self, member: &MemberRef) -> Option<&Profile> {
        self.iter_active().find(|p| member.matches(p))
    }
}

// A bitset keeps the causal frontier cheap even when a device has been away
// for a long time. The protocol bounds history before allocating this matrix.
type Ancestors = Vec<u64>;

fn contains(set: &Ancestors, i: usize) -> bool {
    set[i / 64] & (1 << (i % 64)) != 0
}

impl Change {
    pub fn required_version(&self) -> u8 {
        match self {
            Self::Create(p) | Self::Migrate(p) | Self::Include(p) => p.wire_version(),
            Self::NativeAccess(_) => 2,
            _ => 1,
        }
    }
}

impl Proof {
    /// The v2 envelope can carry unchanged v1 checkpoints. Older readers reject
    /// v2 explicitly; no old signature or genesis ID is rewritten on upgrade.
    pub fn required_version(&self) -> u8 {
        self.entries.values().map(|e|e.checkpoint.change.required_version()).max().unwrap_or(1)
    }

    pub fn create(profile: Profile, signer: &SigningIdentity) -> Result<Self> {
        profile.validate()?;
        ensure!(profile.member == signer.member(), "创域资料与签名身份不匹配。");
        let checkpoint=Checkpoint {domain:String::new(),parents:BTreeSet::new(),actor:Instance::from(&profile),
            change:Change::Create(profile)};
        let signature=signer.sign_checkpoint(&serde_json::to_vec(&checkpoint)?);
        let entry=Signed {checkpoint,signature};
        let domain=entry.id()?;
        let proof=Self {version:entry.checkpoint.change.required_version(),domain:domain.clone(),entries:BTreeMap::from([(domain,entry)])};
        proof.verify()?;
        Ok(proof)
    }

    /// Caller decides persistence and admission UX. This only builds and checks
    /// one signed causal event, using the same ledger rules as desktop nodes.
    pub fn changed(&self, actor: &MemberRef, change: Change, signer: &SigningIdentity) -> Result<Self> {
        actor.validate()?;
        let view=self.verify()?;
        ensure!(actor.member == signer.member() && view.active_member(actor).is_some(),
            "本机已退出或不属于该织域。");
        let checkpoint=Checkpoint {domain:self.domain.clone(),parents:self.heads(),
            actor:Instance {member:actor.member.clone(),incarnation:actor.incarnation.clone()},change};
        let signature=signer.sign_checkpoint(&serde_json::to_vec(&checkpoint)?);
        let entry=Signed {checkpoint,signature};
        let mut result=self.clone();
        result.version=result.version.max(entry.checkpoint.change.required_version());
        result.entries.insert(entry.id()?,entry);
        result.verify()?;
        Ok(result)
    }
    pub fn union(&mut self, rhs: &Self) -> Result<bool> {
        ensure!(matches!(self.version, 1 | 2) && matches!(rhs.version, 1 | 2), "织域名册版本不匹配。");
        self.version = self.version.max(rhs.version);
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

    /// Anchor a remote proof to the current, verified local view. Only
    /// witnessed unions may import a new root. Independent removals survive
    /// pruning even if a retired signer proposed an unrelated migration.
    pub fn merge_anchored(&self, current: &View, remote: &Self, reserve: ReserveCheck)
        -> Result<(Self, View, bool)> {
        ensure!(remote.canonical()? == remote.domain, "远端织域标识无效。");
        let mut next = self.clone();
        let mut changed = next.union(remote)?;
        let mut view = reserve.verify(&next)?;
        let mut allowed = self.roots();
        let roots = next.roots();
        while allowed.len() < roots.len() {
            let before = allowed.len();
            for (left, right) in &view.witnessed_unions {
                if allowed.contains(left) || allowed.contains(right) {
                    allowed.insert(left.clone());
                    allowed.insert(right.clone());
                }
            }
            if allowed.len() == before { break; }
        }
        if allowed.len() != roots.len() {
            next.retain_roots(&allowed)?;
            changed = next.entries.len() != self.entries.len();
            view = reserve.verify(&next)?;
        }
        ensure!(current.removed.is_subset(&view.removed), "名册更新试图恢复已退役身份。");
        Ok((next, view, changed))
    }

    pub fn verify_with_reserve(&self) -> Result<View> {
        let view = self.verify()?;
        self.check_reserve(&view, serde_json::to_vec(self)?.len())?;
        Ok(view)
    }

    pub(crate) fn check_reserve(&self, view: &View, bytes: usize) -> Result<()> {
        if bytes > NORMAL_PROOF_BYTES || self.entries.len() > CHANGE_LIMIT {
            // The first withdrawal may need every head as a parent.
            let remaining = view.members.keys().filter(|k| !view.removed.contains(*k)).count();
            let reserve = if remaining == 0 { 0 } else { 768 * remaining + 67 * self.heads().len() };
            ensure!(self.entries.len() + remaining <= LIMIT && bytes + reserve <= STORED_PROOF_BYTES,
                "织域没有足够空间保存所有现有身份的撤权记录。");
        }
        Ok(())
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

    pub fn roots(&self) -> BTreeSet<String> {
        self.entries.iter().filter(|(_, e)|matches!(e.checkpoint.change,Change::Create(_)|Change::Migrate(_)))
            .map(|(id, _)|id.clone()).collect()
    }

    /// Keep complete causal events derived exclusively from accepted genesis
    /// records. An offline legacy cohort may supply a valid local withdrawal
    /// in the same packet as a foreign union that still lacks a witness.
    pub fn retain_roots(&mut self, allowed:&BTreeSet<String>) -> Result<()> {
        let mut children = BTreeMap::<String,Vec<String>>::new();
        for (id,e) in &self.entries {
            for p in &e.checkpoint.parents { children.entry(p.clone()).or_default().push(id.clone()); }
        }
        let mut drop:Vec<_> = self.roots().difference(allowed).cloned().collect();
        while let Some(id)=drop.pop() {
            if self.entries.remove(&id).is_some() {
                drop.extend(children.remove(&id).unwrap_or_default());
            }
        }
        self.domain=self.canonical()?;
        Ok(())
    }

    pub fn verify(&self) -> Result<View> {
        ensure!(matches!(self.version, 1 | 2) && self.version >= self.required_version()
            && !self.entries.is_empty() && self.entries.len() <= LIMIT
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
                        Change::ControlPort(port) => ensure!(*port != 0, "成员控制端口无效。"),
                        Change::NativeAccess(access) => access.validate()?,
                        Change::Confirm{members} => ensure!(members.len()<=LIMIT,"成员检查点过大。"),
                        Change::Remove(i) => ensure!(hex_id(&i.member, 64)
                            && hex_id(&i.incarnation, 32), "退役身份无效。"),
                        Change::Unify {local_heads, remote} => {
                            ensure!(!local_heads.is_empty() && !remote.heads.is_empty()
                                && local_heads.union(&remote.heads).eq(c.parents.iter())
                                && c.domain != remote.domain && remote.target == c.domain,
                                "原网络迁入确认无效。");
                            verify_prefixed(&remote.actor.member, crate::identity::MIGRATION_CONTEXT, &remote.message()?, &remote.signature)?;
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
            if self.entries.len()>CHANGE_LIMIT && !matches!(c.change,Change::Remove(_)) {
                // Independently signed final slots on disconnected devices are
                // both valid. Enforce the issuing frontier's ordinary budget.
                ensure!(ancestors.iter().map(|word|word.count_ones() as usize).sum::<usize>()<CHANGE_LIMIT,
                    "织域普通变更历史已满，保留空间只用于撤权。");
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
        // Decode each native identity once per verification. Binding checks
        // still use the exact signed causal past, not the final active set.
        let native_keys = ordered.iter().map(|entry| match &entry.change {
            Change::Create(p)|Change::Migrate(p)|Change::Include(p) => p.native_access.as_ref(),
            Change::NativeAccess(value) => Some(value),
            _ => None,
        }.map(NativeAccess::ca_key_id).transpose()).collect::<Result<Vec<_>>>()?;
        let mut previous: Option<(&str,View)> = None;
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
            let mut v = match previous.take() {
                Some((head,view)) if c.parents.len()==1 && c.parents.contains(head) => view,
                _=>resolve(&ordered,&closure,&closure[i])?,
            };
            ensure!(v.permits(&c.actor), "成员身份无权签署此织域变更。");
            match &c.change {
                Change::Include(p) => {
                    let key = Instance::from(p);
                    ensure!(!v.removed.contains(&key), "不能重放已退役的入域身份。");
                    if p.native_access.is_some() { validate_native_binding(&ordered,&closure[i],&key,&native_keys,i)?; }
                    ensure!(!v.members.iter().any(|(other, existing)| v.permits(other) && other != &key
                        && (other.member == key.member || existing.endpoint == p.endpoint
                            || existing.same_login(p))), "旧成员身份尚未退役。");
                    if let Some(prev) = v.members.get(&key) {
                        ensure!(prev == p, "相同入域身份对应多个设备资料。");
                    }
                    v.members.insert(key,p.clone());
                }
                Change::Confirm{members} => {
                    let observed:BTreeSet<_> = v.iter_active().map(Instance::from).collect();
                    ensure!(*members==observed, "成员检查点与核验时的织域名册不一致。");
                }
                Change::ControlPort(port) => {
                    v.members.get_mut(&c.actor).context("缺少成员自身的连接资料。")?.set_control_port(*port)?;
                }
                Change::NativeAccess(access) => {
                    validate_native_binding(&ordered,&closure[i],&c.actor,&native_keys,i)?;
                    v.members.get_mut(&c.actor).context("缺少成员自身的连接资料。")?.bind_native(access)?;
                }
                Change::Remove(key) => {
                    ensure!(v.members.contains_key(key), "无法退役未知的入域身份。");
                    v.removed.insert(key.clone());
                }
                _ => unreachable!(),
            }
            if v.conflicts.is_empty(){previous=Some((ids[i],v));}
        }
        let all=vec![u64::MAX;width];
        check_domain(&all,&self.domain)?;
        let mut view=resolve(&ordered,&closure,&all)?;
        for &(i,_,_) in &unions {
            let c=ordered[i];
            if let Change::Unify{local_heads,remote}=&c.change {
                let mut trusted=true;
                for (signer,frontier) in [(&c.actor,local_heads),(&remote.actor,&remote.heads)] {
                    let unseen=ordered.iter().enumerate().any(|(r,change)|
                        matches!(&change.change,Change::Remove(target) if target==signer && view.removed.contains(target))
                            && !contains(&closure[r],i));
                    if !unseen {continue;}
                    // A previously trusted member on this side can confirm the
                    // union just as it can confirm an ordinary roster change.
                    // A foreign genesis or the withdrawn signer alone cannot.
                    let prior=resolve(&ordered,&closure,&basis(frontier)?)?;
                    let witnessed=ordered.iter().enumerate().any(|(j,entry)|
                        matches!(&entry.change,Change::Confirm{..}) && contains(&closure[j],i)
                            && entry.actor!=*signer && prior.permits(&entry.actor)
                            && ordered.iter().enumerate().all(|(r,change)|
                                !matches!(&change.change,Change::Remove(target) if *target==entry.actor &&
                                    view.removed.contains(target)) || contains(&closure[r],j)));
                    if !witnessed {
                        trusted=false;
                        break;
                    }
                }
                if trusted { view.witnessed_unions.insert((c.domain.clone(),remote.domain.clone())); }
            }
        }
        Ok(view)
    }
}

fn validate_native_binding(ordered:&[&Checkpoint], basis:&Ancestors, owner:&Instance, keys:&[Option<String>], index:usize)->Result<()> {
    let key=keys[index].as_ref().context("原生身份缺少密钥。")?;
    // Inspect the signed causal history, including retired and conflicting
    // bindings. A resolved profile alone keeps only one of concurrent values.
    for (i,entry) in ordered.iter().enumerate().filter(|(i,_)|contains(basis,*i)) {
        let (other, previous)=match &entry.change {
            Change::Create(p)|Change::Migrate(p)|Change::Include(p)=> (Instance::from(p),p.native_access.as_ref()),
            Change::NativeAccess(value)=>(entry.actor.clone(),Some(value)),
            _=>continue,
        };
        if other != *owner && previous.is_some() {
            ensure!(keys[i].as_ref() != Some(key),"原生 CA 密钥已绑定其他入域身份，请生成新的接入密钥。");
        }
    }
    Ok(())
}

fn resolve(ordered: &[&Checkpoint], closure: &[Ancestors], subset: &Ancestors) -> Result<View> {
    let mut retired_at = BTreeMap::<&Instance, Vec<usize>>::new();
    for (i,c) in ordered.iter().enumerate().filter(|(i,_)| contains(subset, *i)) {
        if let Change::Remove(key) = &c.change { retired_at.entry(key).or_default().push(i); }
    }
    // Every Remove has already been checked against the signer's authorized
    // causal history. A later offline withdrawal cannot undo a committed
    // removal. Otherwise replicas that applied it first reject every merge,
    // leaving old SSH grants active on the other partition.

    // Whole-roster confirmations outlive the device that first processed an
    // admission. Start from independently verifiable enrollments, then apply
    // confirmations signed by already recognized identities until no new
    // identities qualify. Self-confirming an unknown enrollment cannot extend
    // trust. All decisions use the causal proof, independent of delivery order.
    let mut grants: BTreeMap<Instance, Vec<(usize,&Profile)>>=BTreeMap::new();
    let mut accepted=BTreeSet::new();
    for (i,c) in ordered.iter().enumerate().filter(|(i,_)|contains(subset,*i)) {
        let p=match &c.change {
            Change::Create(p) | Change::Migrate(p) => { accepted.insert(Instance::from(p)); p }
            Change::Include(p)=>p,
            _=>continue,
        };
        grants.entry(Instance::from(p)).or_default().push((i,p));
    }
    loop {
        let before=accepted.len();
        for (i,c) in ordered.iter().enumerate().filter(|(i,_)|contains(subset,*i)) {
            if !accepted.contains(&c.actor) || !within_fence(&c.actor,i,&retired_at,closure) {continue;}
            match &c.change {
                Change::Include(p)=>{accepted.insert(Instance::from(p));}
                Change::Confirm{members}=>accepted.extend(members.iter().cloned()),
                _=>(),
            }
        }
        if accepted.len()==before {break;}
    }
    let mut view=View::default();
    view.removed.extend(retired_at.keys().map(|target| (**target).clone()));
    let mut latest=BTreeMap::new();
    for (key,versions) in grants {
        if !accepted.contains(&key){continue;}
        let profile=versions[0].1;
        // Concurrent approvals of incompatible descriptors for one identity
        // cannot grant SSH. Keep the retirement target addressable so this
        // one conflict does not prevent unrelated withdrawals from syncing.
        if versions.iter().any(|(_,p)|*p!=profile) && !view.removed.contains(&key) {
            view.conflicts.insert(key.clone());
        }
        let valid=versions.iter().any(|(i,_)|retired_at.iter().all(|(other,rs)|
            other.member!=key.member || **other==key || rs.iter().all(|r|
                contains(&closure[*i],*r) || contains(&closure[*r],*i))));
        if valid {
            let last=versions.last().unwrap().0;
            if latest.get(&profile.endpoint).is_none_or(|old|*old<last){
                latest.insert(profile.endpoint.clone(),last);
                view.latest.insert(profile.endpoint.clone(),profile.clone());
            }
            view.members.insert(key,profile.clone());
        }
    }
    for (i,c) in ordered.iter().enumerate().filter(|(i,_)| contains(subset,*i)) {
        if !within_fence(&c.actor,i,&retired_at,closure) { continue; }
        if let Some(p)=view.members.get_mut(&c.actor) {
            match &c.change {
                Change::ControlPort(port) => p.set_control_port(*port)?,
                Change::NativeAccess(access) => {
                    // Concurrent incompatible bindings make only this member
                    // unavailable; valid retirements must still merge.
                    if p.bind_native(access).is_err() && !view.removed.contains(&c.actor) {
                        view.conflicts.insert(c.actor.clone());
                    }
                }
                _ => continue,
            }
            if let Some(latest)=view.latest.get_mut(&p.endpoint) {
                if p.same_enrollment(latest) { *latest=p.clone(); }
            }
        }
    }
    let mut seen = BTreeMap::new();
    let mut conflict = std::mem::take(&mut view.conflicts);
    for (key,p) in &view.members {
        if view.removed.contains(key) { continue; }
        let mut attrs = vec![("member", p.member.clone()), ("endpoint", p.endpoint.clone())];
        if let Some(ssh) = &p.ssh_access { attrs.push(("login", ssh.public_key.clone())); }
        if let Some(native) = &p.native_access { attrs.push(("native_key", native.ca_key_id()?)); }
        for attr in attrs {
            if let Some(other) = seen.insert(attr, key.clone()) {
                conflict.insert(other);
                conflict.insert(key.clone());
            }
        }
    }
    view.conflicts=conflict;
    Ok(view)
}

fn within_fence(actor:&Instance, index:usize, withdrawals:&BTreeMap<&Instance,Vec<usize>>, closure:&[Ancestors])->bool {
    withdrawals.get(actor).is_none_or(|rows|rows.iter().all(|&r|index==r || contains(&closure[r],index)))
}
