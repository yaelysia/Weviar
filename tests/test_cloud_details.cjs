'use strict';
const fs=require('node:fs'),vm=require('node:vm'),assert=require('node:assert/strict');
const root='.';
const nodes=fs.readFileSync(root+'/nodes.js','utf8'),management=fs.readFileSync(root+'/management.js','utf8');
const elements=new Map();
function element(tag='div',text='',className=''){return {tagName:tag.toUpperCase(),textContent:text,className,value:'',style:{},children:[],listeners:{},isConnected:true,scrollTop:0,hidden:false,append(...x){this.children.push(...x)},replaceChildren(...x){this.children=x},setAttribute(){},addEventListener(k,v){this.listeners[k]=v},showModal(){this.open=true},close(){this.open=false},querySelectorAll(selector){const list=[];for(const child of this.children)if(child&&typeof child==='object'){if(selector==='button'&&child.tagName==='BUTTON')list.push(child);if(selector[0]==='.'&&child.className.split(' ').includes(selector.slice(1)))list.push(child);list.push(...child.querySelectorAll(selector))}return list},querySelector(s){return this.querySelectorAll(s)[0]}}}
const get=id=>{if(!elements.has(id))elements.set(id,element());return elements.get(id)};
const el=(tag,cls,...children)=>{const e=element(tag,'',cls);e.append(...children);return e};
const content=e=>e==null?'':typeof e!=='object'?String(e):(e.textContent||'')+e.children.map(content).join('');
function cloud(name,history=true){return {name,policy:{zone:'UTC',reset:'00:00',upload_day_limit:1048576},usage:{upload:{today:4096,bytes:8192,day_remaining:1044480,speed:12},download:{today:1024,bytes:2048,speed:8}},history:history?[{date:'2026-12-10',upload:8192,download:2048}]:[]}}
let remote={...cloud('remote-fixture'),label:'owner-fixture · remote-fixture'};
const s={$:get,document:{getElementById:get,addEventListener(){}},snapshot:{local:{name:'local'},storage_devices:[{id:'peer/fixture',connection:'generation'}]},findPeer:()=>({name:'remote'}),peerName:p=>p.name,create:element,el,button:(name,f,cls)=>{const x=element('button',name,cls||'');x.listeners.click=f;return x},resourceBytes:x=>String(x),small:x=>element('small',x),rowCell:(...x)=>el('td','',...x),bar:()=>el('div','meter'),makeTable:(head,rows,cls)=>el('table',cls,el('thead','',...head),...rows),api:async p=>p.operation==='cloud-summary'?{remotes:[remote]}:{quota:{total:10000,used:2000,free:8000}},clearTimeout(){},setTimeout(){},window:{WeviarUI:{}},layout:{},load(){},show(){}};
vm.createContext(s);
const fragments=nodes.slice(nodes.indexOf('const cloudPartStamps'),nodes.indexOf('function capacityCell('))+'\n'+nodes.slice(nodes.indexOf('function formatLimit('),nodes.indexOf('function editCloudPolicy('));
vm.runInContext(fragments,s);
vm.runInContext(management,s);
async function flush(){for(let i=0;i<12;i++)await Promise.resolve()}
(async()=>{
 const local=cloud('local-fixture');get('cloud-details').append(s.cloudDetail());s.updateCloudDetails(get('cloud-details'),local);
 const localText=content(get('cloud-details'));
 const localChart=get('cloud-details').querySelector('.traffic-chart'),localRow=localChart.children[0];
 const localDisclosure=get('cloud-details').querySelector('.history-disclosure'),localScroll=get('cloud-details').querySelector('.history-scroll');localDisclosure.open=true;localScroll.scrollTop=123;
 vm.runInContext("nodeManagement.open('fixture','cloud')",s);await flush();
 const body=get('management-body'),limits=body.querySelector('.cloud-limit-detail'),chart=body.querySelector('.traffic-chart');
 assert(limits.children.length>0);assert.equal(chart.children.length,1);assert(content(limits).includes('owner-fixture · remote-fixture'));assert(content(limits).includes('1048576'));assert.equal(body.querySelector('.history-empty').hidden,true);assert.equal(body.querySelector('.history-disclosure').hidden,false);assert.equal(content(get('cloud-details')),localText);
 s.updateCloudDetails(get('cloud-details'),local);assert.equal(localChart.children[0],localRow);assert.equal(localDisclosure.open,true);assert.equal(localScroll.scrollTop,123);
 local.history.push({date:'2026-12-11',upload:100,download:200});s.updateCloudDetails(get('cloud-details'),local);assert.equal(localChart.children.length,2);assert.equal(localDisclosure.open,true);assert.equal(localScroll.scrollTop,123);assert.equal(chart.children.length,1);
 remote=cloud('remote-empty',false);vm.runInContext("nodeManagement.open('fixture','cloud')",s);await flush();assert.equal(body.querySelector('.traffic-chart').hidden,true);assert.equal(body.querySelector('.history-disclosure').hidden,true);assert.equal(body.querySelector('.history-empty').hidden,false);
 console.log('CLOUD_DETAIL_MANAGEMENT_AND_LOCAL_ISOLATION_CHECK_OK');
})().catch(e=>{console.error(e);process.exitCode=1});
