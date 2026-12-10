'use strict';
function renderResetCards(quota){
 const value=quota?.limit_resets,box=$('reset-cards-list');
 const stamp=JSON.stringify([value,quota?.checked_at,(value?.grants||[]).map(grant=>!!grant.ends_at&&Date.parse(grant.ends_at)<=Date.now())]);
 if(box.resetCardsStamp===stamp)return;box.resetCardsStamp=stamp;box.replaceChildren();
 if(!value||value.eligible!==true){
  $('reset-cards-detail').textContent=value?.ineligible_reason==='surface'?'当前 CLI 查询入口不提供重置卡数量，不代表没有卡。请在 VPS 浏览器的官方使用情况页查看。':'尚无法确认重置卡信息；可刷新订阅额度，或在 VPS 浏览器查看。';return;
 }
 const grants=value.grants||[];
 $('reset-cards-detail').textContent=grants.length?'查询时间 '+time(quota.checked_at,true)+' · 兑换由你在 VPS 内的官方页面确认。':'接口当前未返回重置卡；可在 VPS 浏览器核对。';
 for(const grant of grants){
  const title=grant.gives_back_weekly?'Fable 重置卡':({session:'五小时重置卡',weekly:'周额度重置卡',full:'完整额度重置卡'}[grant.type]||grant.label||'额度重置卡');
  const row=node('div','reset-card-row');row.append(node('strong','',title+' · 剩余 '+grant.resets_left+' 次'));
  const expired=grant.ends_at&&Date.parse(grant.ends_at)<=Date.now();
  row.append(node('div','hint',(grant.ends_at?time(grant.ends_at,true)+(expired?' 已到期':' 到期'):'未提供到期时间')+(grant.paused?' · 暂停使用':'')));
  box.append(row);
 }
}
