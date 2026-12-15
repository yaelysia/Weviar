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

enum Transfer { Read(BoxWriter), Write(BoxReader) }

impl NativeNode {
    /// The caller owns task persistence/resource accounting. This API performs
    /// exactly one stream attempt and never chooses another execution node.
    pub fn data_get(&self,target:CallTarget,request:DataRequest,writer:BoxWriter)->Result<DataReceipt> {
        self.transfer_data(target,request,Transfer::Read(writer))
    }
    pub fn data_put(&self,target:CallTarget,request:DataRequest,reader:BoxReader)->Result<DataReceipt> {
        self.transfer_data(target,request,Transfer::Write(reader))
    }
    fn transfer_data(&self,target:CallTarget,request:DataRequest,transfer:Transfer)->Result<DataReceipt> {
        target.member.validate()?;
        if let Some(relay)=&target.via_member {relay.member.validate()?;}
        let budget=request.validate()?;
        let lease=running_lease(&self.inner)?.context("原生节点尚未启动。")?;
        let mut trace=self.inner.diagnostics.begin(lease.epoch,"outbound_data",Some(request.request_id.clone()));
        let result=self.runtime.block_on(async {
            timeout(budget,async {
                check_call_state(&self.inner,&target,lease.epoch)?;
                let key = serde_json::to_string(&(&target.member, target.via_member.as_ref().map(|r|&r.member)))?;
                let slot = self.inner.links.slot(lease.epoch, &target, true, &key)?;
                trace.phase("waiting_data_dial");
                let guard = slot.acquire().await?;
                let (connection,authenticated,via)=connect_authenticated(self.inner.clone(),&lease,&target,&slot,&mut trace)
                    .await.inspect_err(|_| slot.failed())?;
                drop(guard);
                // Data streams share their own transport, never the RPC client.
                let _connection=PendingConnection {connection,established:false};
                trace.phase("data_http_connect");
                let mut client=DataClient::connect(authenticated,self.inner.trust.clone()).await?;
                let mut changes=self.inner.trust.changes();
                check_route(&self.inner,&target,lease.epoch,via.as_ref())?;
                trace.phase("data_transfer");
                let exchange=async {
                    match transfer {
                        Transfer::Read(mut writer)=>client.get(request,&mut *writer).await,
                        Transfer::Write(reader)=>client.put(request,reader).await,
                    }
                };
                tokio::pin!(exchange);
                let receipt=loop {
                    tokio::select! {
                        result=&mut exchange=>break result?,
                        changed=changes.changed()=>{
                            ensure!(changed.is_ok(),"数据连接成员监视已停止。");
                            check_route(&self.inner,&target,lease.epoch,via.as_ref())?;
                        }
                    }
                };
                check_route(&self.inner,&target,lease.epoch,via.as_ref())?;
                Ok::<_,anyhow::Error>(receipt)
            }).await.context("数据传输超时，结果未知且未自动重放。")?
        });
        match &result {
            Ok(receipt)=>trace.finish(if receipt.state==crate::storage::DataState::Completed {"ok"} else {"unknown"},None),
            Err(error)=>trace.finish("failed",Some(&format!("{error:#}"))),
        }
        result
    }
}
