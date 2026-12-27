const assert=require('node:assert/strict'), {controls,content,loadScripts,checkAsync}=require('./frontend.cjs');
function harness(filename){
 const {$,node}=controls(),calls=[];
 const state={projectId:'one',current:{},node,$,time:x=>x,toast:x=>calls.push(x),request:async(path,payload)=>{calls.push([path,payload]);return {refreshing:true}}};
 loadScripts(state,filename);
 return {state,calls,text:el=>content(el,' ')};
}
checkAsync('Usage periods and cache revisions control totals and cleanup', async () => {
 const u=harness('usage-ui.js'),s=u.state;
 const counts={input_tokens:2,cache_creation_input_tokens:3,cache_read_input_tokens:100,output_tokens:8,total_tokens:113};
 s.current={usage_ledger:{report:{checked_at:'date',earliest_at:'first',periods:[{id:'cycle',messages:1,...counts,models:[],days:[],partial_coverage:true},{id:'today',messages:0,total_tokens:0,models:[],days:[]}]}}};
 s.renderTokenUsage();assert.match(u.text(s.$('usage-ledger-body')),/113/);assert.match(u.text(s.$('usage-ledger-body')),/覆盖不完整/);
 s.$('usage-period').value='today';s.$('usage-period').dispatchEvent({type:'change'});assert.doesNotMatch(u.text(s.$('usage-ledger-body')),/113/);
 s.current.usage_ledger.error='SSH unavailable';s.renderTokenUsage();assert.match(s.$('usage-status').textContent,/保留上次/);
 await s.$('usage-refresh').click();assert.equal(u.calls[0][0],'/api/token-usage');assert.equal(s.$('usage-refresh').disabled,true);
 const c=harness('cache-ui.js'),t=c.state;
 const report={revision:'v1',total_bytes:200,cleanable_bytes:100,entries:[{id:'a',name:'snapshot',cleanable:true,bytes:100,reason:'completed'},{id:'b',name:'baseline',cleanable:false,bytes:100,reason:'current'}]};
 t.current={cache_management:{report}};t.renderCaches();assert.equal(t.$('cache-clean').disabled,true);
 let list=t.$('cache-body').children.find(row=>row.tag==='div');let check=list.children[0].children[0];assert.equal(list.children[1].children[0].disabled,true);
 check.checked=true;check.dispatchEvent({type:'change'});assert.equal(t.$('cache-clean').disabled,false);assert.match(t.$('cache-clean').textContent,/1 项/);
 t.current.cache_management.busy=true;t.renderCaches();assert.equal(t.$('cache-clean').disabled,true);
 t.current.cache_management.busy=false;t.renderCaches();assert.equal(t.$('cache-clean').disabled,false);
 t.request=async(path,payload)=>{c.calls.push([path,payload]);return {report,busy:true}};await t.cacheAction('clean');assert.deepEqual(JSON.parse(JSON.stringify(c.calls[0])),['/api/caches',{id:'one',action:'clean',revision:'v1',items:['a']}]);
 t.current.cache_management={report:{...report,revision:'v2'}};t.renderCaches();assert.equal(t.$('cache-clean').disabled,true);

});
