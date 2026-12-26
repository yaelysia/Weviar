//! Platform storage registration uses the existing service-owned runtime.
use super::*;
use crate::storage::{StorageDispatcher, StorageProvider};

impl NativeNode {
    pub fn set_storage_provider(&self, provider: Arc<dyn StorageProvider>) -> Result<()> {
        let storage=Arc::new(StorageDispatcher::new(MemberRef::from(&self.inner.profile),&self.inner.directory,provider)?);
        self.inner.dispatcher.set_storage(storage)?;
        self.inner.handler.register_capabilities(crate::storage::capability_entries())?;
        Ok(())
    }

    pub fn storage_changed(&self) {
        if let Some(storage)=self.inner.dispatcher.storage() {storage.changed();}
    }
}

use crate::storage::{BoxReader, BoxWriter, DataClient, DataReceipt, DataRequest};

enum Transfer { Read(BoxWriter), Attachment(BoxWriter), Write(BoxReader) }

impl NativeNode {
    /// The caller owns task persistence/resource accounting. This API performs
    /// exactly one stream attempt and never chooses another execution node.
    pub fn data_get(&self,target:CallTarget,request:DataRequest,writer:BoxWriter)->Result<DataReceipt> {
        self.runtime.block_on(self.transfer_data(target,request,Transfer::Read(writer),None))
    }

    /// Android owns a private sink and verifies the final size before publication.
    pub fn receive_attachment(&self, target: CallTarget, request: DataRequest, writer: BoxWriter) -> Result<DataReceipt> {
        self.runtime.block_on(self.transfer_data(target, request, Transfer::Attachment(writer), None))
    }

    /// Optional range read. Sending or dropping the signal withdraws just this
    /// attempt, including during dial or a stalled body. None means discard the
    /// private sink, which may contain a partial response. No remote write or
    /// shared connection is cancelled. A completed receipt still needs the
    /// caller's range and version checks before publication.
    pub fn data_get_cancellable(&self, target: CallTarget, request: DataRequest, writer: BoxWriter,
        withdrawn: tokio::sync::oneshot::Receiver<()>) -> Result<Option<DataReceipt>> {
        ensure!(matches!(request.operation, crate::storage::DataOperation::Read { .. }),
            "仅支持撤回只读数据请求。");
        self.runtime.block_on(async {
            // Mark an intentional withdrawal before dropping a pending stream
            // handshake. An ordinary timeout must still retire a stale route.
            let cancelled = AtomicBool::new(false);
            let attempt = self.transfer_data(target,request,Transfer::Read(writer),Some(&cancelled));
            tokio::pin!(attempt);
            tokio::select! {
                biased;
                _ = withdrawn => {
                    cancelled.store(true, Ordering::Relaxed);
                    Ok(None)
                }
                result = &mut attempt => result.map(Some),
            }
        })
    }

    pub fn data_put(&self,target:CallTarget,request:DataRequest,reader:BoxReader)->Result<DataReceipt> {
        self.runtime.block_on(self.transfer_data(target,request,Transfer::Write(reader),None))
    }
    async fn transfer_data(&self,target:CallTarget,request:DataRequest,transfer:Transfer,
        withdrawn:Option<&AtomicBool>)->Result<DataReceipt> {
        target.member.validate()?;
        if let Some(relay)=&target.via_member {relay.member.validate()?;}
        let budget=request.validate()?;
        let lease=running_lease(&self.inner)?.context("原生节点尚未启动。")?;
        let mut trace=self.inner.diagnostics.begin(lease.epoch,"outbound_data",Some(request.request_id.clone()));
        let renewable = matches!(transfer, Transfer::Attachment(_));
        let handshake = if renewable { budget.min(Duration::from_secs(30)) } else { budget };
        let result = async {
            let (_connection, mut client, via) = timeout(handshake, async {
                check_call_state(&self.inner,&target,lease.epoch)?;
                let key = serde_json::to_string(&(&target.member, target.via_member.as_ref().map(|r|&r.member)))?;
                let slot = self.inner.links.slot(lease.epoch, &target, true, &key)?;
                trace.phase("waiting_data_dial");
                let guard = slot.acquire().await?;
                let (connection,authenticated,via)=connect_authenticated(self.inner.clone(),&lease,&target,&slot,&mut trace,withdrawn)
                    .await.inspect_err(|_| slot.failed())?;
                drop(guard);
                // Data streams share their own transport, never the RPC client.
                let _connection=PendingConnection {connection,established:false};
                trace.phase("data_http_connect");
                let client = DataClient::connect(authenticated, self.inner.trust.clone()).await?;
                Ok::<_, anyhow::Error>((_connection, client, via))
            }).await.context("数据连接建立超时。")??;

            // DataClient checks the remaining absolute deadline on ordinary
            // requests. Only attachment bodies renew their lease on progress.
            if renewable { client = client.with_progress_lease(); }
            let mut changes = self.inner.trust.changes();
            check_route(&self.inner, &target, lease.epoch, via.as_ref())?;
            trace.phase("data_transfer");
            let exchange = async {
                match transfer {
                    Transfer::Read(mut writer) | Transfer::Attachment(mut writer) => client.get(request, &mut *writer).await,
                    Transfer::Write(reader) => client.put(request, reader).await,
                }
            };
            tokio::pin!(exchange);
            let mut lifecycle = tokio::time::interval(Duration::from_secs(1));
            let receipt = loop {
                tokio::select! {
                    result = &mut exchange => break result?,
                    changed = changes.changed() => ensure!(changed.is_ok(), "数据连接成员监视已停止。"),
                    // A stopped service must also interrupt a blocked local sink.
                    _ = lifecycle.tick(), if renewable => {},
                }
                check_route(&self.inner, &target, lease.epoch, via.as_ref())?;
            };
            check_route(&self.inner, &target, lease.epoch, via.as_ref())?;
            Ok::<_, anyhow::Error>(receipt)
        }.await;
        match &result {
            Ok(receipt)=>trace.finish(if receipt.state==crate::storage::DataState::Completed {"ok"} else {"unknown"},None),
            Err(error)=>trace.finish("failed",Some(&format!("{error:#}"))),
        }
        result
    }
}
