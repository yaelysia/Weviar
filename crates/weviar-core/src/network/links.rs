//! QUIC transport is reusable only after negotiating the multi-stream ALPN.
//! Every new stream still authenticates the original member and target.
use super::*;
use iroh::endpoint::Connection;

#[derive(Default)]
pub(super) struct Links {
    slots: Mutex<BTreeMap<(u64, bool, String), Arc<Slot>>>,
}

pub(super) struct Slot {
    member: MemberRef,
    relay: Option<MemberRef>,
    gate: AsyncMutex<()>,
    failures: AtomicU64,
    link: Mutex<Option<(Connection, Option<MemberRef>, u64)>>,
    used: AtomicU64,
}

// A locally open QUIC connection can outlive the route to the peer. Only
// retire the cached reference when setup of a fresh stream fails or times out.
// In-flight sibling streams own their handles and must not be interrupted.
pub(super) struct Reuse<'a> {
    slot: &'a Slot,
    network: u64,
    id: usize,
    confirmed: bool,
    withdrawn: Option<&'a AtomicBool>,
}

impl Reuse<'_> {
    pub(super) fn confirm(mut self) {
        self.confirmed = true;
    }
}

impl Drop for Reuse<'_> {
    fn drop(&mut self) {
        if self.confirmed || self.withdrawn.is_some_and(|flag| flag.load(Ordering::Relaxed)) { return; }
        let mut link = self.slot.link.lock().unwrap();
        if link.as_ref().is_some_and(|(conn, _, network)| {
            *network == self.network && conn.stable_id() == self.id
        }) {
            link.take();
        }
    }
}

impl Links {
    pub(super) fn slot(
        &self,
        epoch: u64,
        target: &CallTarget,
        data: bool,
        key: &str,
    ) -> Result<Arc<Slot>> {
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| anyhow!("原生连接表不可用。"))?;
        let key = (epoch, data, key.to_owned());
        if let Some(slot) = slots.get(&key) {
            slot.used.store(unix_ms(), Ordering::Relaxed);
            return Ok(slot.clone());
        }
        if slots.len() >= CONTROL_CONNECTIONS * 2 {
            // Only drop our cache reference; streams may still own the connection.
            let idle = slots
                .iter()
                .filter(|(_, slot)| Arc::strong_count(slot) == 1)
                .min_by_key(|(_, slot)| slot.used.load(Ordering::Relaxed))
                .map(|(key, _)| key.clone())
                .context("原生拨号并发已达上限。")?;
            slots.remove(&idle);
        }
        let slot = Arc::new(Slot {
            member: target.member.clone(),
            relay: target.via_member.as_ref().map(|r| r.member.clone()),
            gate: AsyncMutex::new(()),
            failures: AtomicU64::new(0),
            link: Mutex::new(None),
            used: AtomicU64::new(unix_ms()),
        });
        slots.insert(key, slot.clone());
        Ok(slot)
    }

    pub(super) fn retain(&self, active: &BTreeSet<MemberRef>) {
        self.slots.lock().unwrap().retain(|_, slot| {
            let keep = active.contains(&slot.member)
                && slot.relay.as_ref().is_none_or(|r| active.contains(r));
            let mut cached = slot.link.lock().unwrap();
            if !keep
                || cached
                    .as_ref()
                    .is_some_and(|(_, via, _)| via.as_ref().is_some_and(|r| !active.contains(r)))
            {
                if let Some((link, _, _)) = cached.take() {
                    link.close(0u32.into(), b"route invalidated");
                }
            }
            keep
        });
    }
}

impl Slot {
    // Only waiters in the same failed round share the failure. Cancellation of
    // the leader drops its guard without poisoning requests with longer budgets.
    pub(super) async fn acquire(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let round = self.failures.load(Ordering::Acquire);
        let guard = self.gate.lock().await;
        ensure!(
            self.failures.load(Ordering::Acquire) == round,
            "本轮原生连接建立失败，未提交请求。"
        );
        Ok(guard)
    }

    pub(super) fn failed(&self) {
        self.failures.fetch_add(1, Ordering::Release);
    }

    pub(super) fn reuse<'a>(&'a self, network: u64, withdrawn: Option<&'a AtomicBool>)
        -> Option<(Connection, Option<MemberRef>, Reuse<'a>)> {
        self.link
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(c, _, generation)| *generation == network && c.close_reason().is_none())
            .map(|(c, via, _)| (c.clone(), via.clone(), Reuse {
                slot: self, network, id: c.stable_id(), confirmed: false, withdrawn,
            }))
    }

    pub(super) fn remember(&self, connection: &Connection, via: Option<MemberRef>, network: u64) {
        if connection.alpn() == iroh_transport::MULTI_ALPN {
            let mut link = self.link.lock().unwrap();
            if link.as_ref().is_none_or(|(old, _, generation)| {
                *generation < network || (*generation == network && (old.close_reason().is_some()
                    || iroh_transport::direct::carried(connection) && !iroh_transport::direct::carried(old)))
            }) {
                *link = Some((connection.clone(), via, network));
            }
        }
    }
}

pub(super) fn close_legacy(connection: &Connection) {
    if connection.alpn() != iroh_transport::MULTI_ALPN {
        connection.close(0u32.into(), b"single-stream native call ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A timed-out setup releases the route for redial. A concurrent stream
    // can still send bytes, and a late failure cannot retire a newer route.
    #[tokio::test]
    async fn unfinished_reuse_discards_only_the_old_cache_entry() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let client = iroh_transport::bind([10;32], true).await?;
            let server = iroh_transport::bind([11;32], true).await?;
            let target = CallTarget {
                member: MemberRef { endpoint: server.id().to_string(), member: "a".repeat(64), incarnation: "b".repeat(32) },
                direct_addresses: vec![], relay_url: None, via_member: None,
            };
            let slot = Links::default().slot(1,&target,false,"peer")?;
            let (outbound, inbound) = tokio::join!(
                client.connect(server.addr(), iroh_transport::MULTI_ALPN),
                async {server.accept().await.unwrap().await}
            );
            let (conn, peer) = (outbound?, inbound?);
            slot.remember(&conn, None, 1);
            let (mut writer, _reader) = conn.open_bi().await?;
            let withdrawn = AtomicBool::new(false);
            let optional = slot.reuse(1, Some(&withdrawn)).unwrap();
            withdrawn.store(true, Ordering::Relaxed);
            drop(optional);
            let (_,_,late) = slot.reuse(1,None).unwrap();
            drop(slot.reuse(1,None).unwrap());
            assert!(slot.reuse(1,None).is_none());
            writer.write_all(b"ok").await?;
            let (_,mut reader) = peer.accept_bi().await?;
            let mut data = [0;2];
            reader.read_exact(&mut data).await?;
            assert_eq!(data,*b"ok");
            slot.remember(&conn,None,2);
            drop(late);
            slot.reuse(2,None).unwrap().2.confirm();
            assert!(slot.reuse(2,None).is_some());
            client.close().await;
            server.close().await;
            Ok::<_,anyhow::Error>(())
        }).await?
    }

    #[tokio::test]
    async fn failed_round_releases_waiters_and_cancellation_does_not_poison_next_dial() {
        let member = MemberRef {
            endpoint: "a".repeat(64),
            member: "b".repeat(64),
            incarnation: "c".repeat(32),
        };
        let slot = Slot {
            member,
            relay: None,
            gate: AsyncMutex::new(()),
            failures: AtomicU64::new(0),
            link: Mutex::new(None),
            used: AtomicU64::new(0),
        };
        let leader = slot.acquire().await.unwrap();
        let waiter = slot.acquire();
        tokio::pin!(waiter);
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("waiter skipped the current dial"),
            _ = tokio::task::yield_now() => {}
        }
        slot.failed();
        drop(leader);
        assert!(waiter.await.is_err());
        drop(slot.acquire().await.unwrap());
        assert!(slot.acquire().await.is_ok());
    }
}
