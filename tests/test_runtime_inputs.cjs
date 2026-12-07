const assert=require('node:assert/strict'),fs=require('node:fs'),vm=require('node:vm');
async function check(){
 const a='11111111-1111-4111-8111-111111111111',b='22222222-2222-4222-8222-222222222222',elements=new Map(),calls=[];
 function node(tag='div',cls='',text=''){return {tagName:tag,className:cls,textContent:text,value:'',dataset:{},style:{},hidden:false,children:[],listeners:{},attrs:{},selectionStart:0,selectionEnd:0,checked:false,
  classList:{contains(name){return cls.split(/\s+/).includes(name)},add(){},remove(){},toggle(){}},append(...values){this.children.push(...values)},prepend(...values){this.children.unshift(...values)},replaceChildren(...values){this.children=values},
  setAttribute(k,v){this.attrs[k]=v},getAttribute(k){return this.attrs[k]},removeAttribute(k){delete this.attrs[k]},addEventListener(name,fn){(this.listeners[name]??=[]).push(fn)},
  closest(){return null},scrollIntoView(){},contains(el){return el===this||this.children.includes(el)},focus(){state.document.activeElement=this},setSelectionRange(from,to){this.selectionStart=from;this.selectionEnd=to},
  getBoundingClientRect(){return {top:500,bottom:530,right:700,height:300}},dispatchEvent(e){for(const fn of this.listeners[e.type]||[])fn(e)},showModal(){this.open=true},close(){this.open=false},showPopover(){this.open=true},hidePopover(){this.open=false},click(){for(const fn of this.listeners.click||[])fn({target:this})}}}
 const $=id=>{if(!elements.has(id))elements.set(id,node());return elements.get(id)};
 const state={$,node,URL,URLSearchParams,setTimeout,clearTimeout,console,Event:class{constructor(type){this.type=type}},projectId:'project',messageModes:new Map(),messageSending:new Set(),
  current:{id:'project',route_id:'project',config:{model:'project-default',effort:'medium'},state:{session_id:a,cli_alive:true,native:{generation:'first'}},activity:{native:{models:[{value:'opus',resolvedModel:'native-opus',displayName:'Opus',supportedEffortLevels:['medium','high']}]},tools:[],tasks:[]},runtime:{session_id:a,generation:'first',applied:{model:'native-opus',effort:'high'}}},
  location:{origin:'http://127.0.0.1:18765',href:'http://127.0.0.1:18765/',search:''},window:{history:{replaceState(){}},innerWidth:1000,innerHeight:800,addEventListener(){}},document:{body:node(),activeElement:null,createElement:tag=>node(tag),addEventListener(){}},
  labels:{},time:x=>x,compact:x=>x,toast(){},settingsMessage(){},poll:async()=>{},paintProject:async()=>{},stopRealtime(){},busy:false,chatStamp:'',operation:async()=>{},
  request:async(path,payload)=>{calls.push({path,payload});let runtime=state.current.runtime;if(path==='/api/runtime-apply'){const settings=payload.settings;runtime={...runtime,applied:{...runtime.applied,...settings}};if(settings.model)runtime.applied.model='native-'+settings.model}return {attachment:{id:'uploaded',name:'test.txt',size:3,kind:'file',session_id:payload.session},runtime}}};
 vm.createContext(state);for(const name of ['session-ui.js','runtime-ui.js','input-files.js','update-ui.js'])vm.runInContext(fs.readFileSync(name,'utf8'),state);
 const run=code=>vm.runInContext(code,state);run('selectedSessionId='+JSON.stringify(a));
 assert.equal(state.sessionRequest('/api/attachment',{id:'project',session:b}).payload.session,b,'Captured upload scope is not replaced by the newly selected session');
 assert.ok(state.sessionRequest('/api/file-suggestions?session='+b).path.includes('session='+b));
 assert.equal(state.currentRuntime().applied.effort,'high');state.current.state.native.generation='second';assert.equal(Object.keys(state.currentRuntime()).length,0);state.current.state.native.generation='first';
 state.current.runtime.generation=null;delete state.current.state.native.generation;assert.equal(state.currentRuntime().applied.effort,'high','Missing generation normalizes to the uninitialized null generation');state.current.runtime.generation=state.current.state.native.generation='first';
 state.current.activity.native.models.push({value:'haiku',resolvedModel:'native-haiku',displayName:'Haiku',supportedEffortLevels:['low','medium']});
 state.renderRuntimeUI();assert.equal($('runtime-open').textContent,'Opus ▾');assert.equal($('runtime-effort-open').textContent,'高 ▾');
 const beforePicker=calls.length;state.openModelPicker();assert.equal($('runtime-picker').open,true);
 state.modelKeyboard({key:'End',preventDefault(){},stopPropagation(){}});
 assert.deepEqual(calls.slice(beforePicker).map(call=>call.path),['/api/models-refresh'],'Opening the menu only reads model metadata, without settings or model messages');
 await state.modelKeyboard({key:'Enter',preventDefault(){},stopPropagation(){}});
 assert.equal($('runtime-picker').open,false,'Choosing immediately closes the menu without an Apply step');
 assert.equal(state.currentRuntime().applied.model,'native-haiku');assert.equal(state.currentRuntime().applied.effort,null,'An unsupported effort is reset to native default');
 assert.equal(calls.at(-1).path,'/api/runtime-apply');assert.equal(calls.at(-1).payload.settings.model,'haiku');assert.equal(state.current.config.model,'project-default');
 state.openModelPicker('runtime','effort');await state.chooseModelOption(2);assert.equal(calls.at(-1).payload.settings.effort,'medium');assert.equal(Object.hasOwn(calls.at(-1).payload.settings,'model'),false,'Effort selection does not silently switch the model');
 const beforeProject=calls.length;
 $('cfg-model').value='haiku';$('cfg-effort').value='medium';state.openModelPicker('project');
 await state.chooseModelOption(0);
 assert.equal($('cfg-model').value,'opus');assert.equal(state.current.config.model,'project-default','Project picker only edits the draft, never saves or modifies current session');assert.ok(calls.slice(beforeProject).every(call=>call.path==='/api/models-refresh'));
 state.openModelPicker('project');state.modelKeyboard({key:'Escape',preventDefault(){},stopPropagation(){}});assert.equal($('runtime-picker').open,false);
 state.openModelPicker('project');$('runtime-custom-model').value='custom-provider/model';$('runtime-custom-form').listeners.submit[0]({preventDefault(){}});assert.equal($('cfg-model').value,'custom-provider/model','Custom IDs remain available without a separate settings page');
 const normalRequest=state.request;state.request=async()=>{throw Error('CLI readback failed')};state.openModelPicker();await state.chooseModelOption(0);
 assert.equal(state.currentRuntime().applied.model,'native-haiku','A failed apply does not claim the requested model took effect');assert.equal($('runtime-notice').hidden,false);assert.equal($('runtime-message').textContent,'CLI readback failed');
 state.request=normalRequest;
 let finishSetting;state.request=()=>new Promise(resolve=>{finishSetting=resolve});const pendingSetting=state.applyRuntimeSelection({effort:'low'},state.runtimeTarget());
 state.current.state.session_id=b;state.renderRuntimeUI();assert.equal($('send-button').disabled,false,'Saving one session does not block sending in another');finishSetting({runtime:{session_id:a,generation:'first',applied:{model:'old-session'}}});await pendingSetting;state.current.state.session_id=a;
 assert.equal(state.currentRuntime().applied.model,'native-haiku','An in-flight result never overwrites a different selected session');state.request=normalRequest;
 state.current.state.cli_alive=false;state.current.state.phase='stopped';state.current.state.fresh_session=true;
 state.current.state.launch_settings={model:'haiku',effort:'low'};state.renderRuntimeUI();
 assert.equal($('runtime-open').disabled,false,'A new session can choose its model before the CLI starts');
 assert.equal($('runtime-effort-open').disabled,false);assert.equal($('runtime-effort-open').textContent,'低 ▾');assert.equal($('extensions-open').disabled,true,'Live-only extension actions still require a CLI');
 state.openModelPicker();assert.equal($('runtime-picker').open,true);state.closeModelPicker();
 state.current.state.fresh_session=false;state.current.state.launch_pending=true;state.current.state.launch_settings={effort:'high'};
 assert.deepEqual(JSON.parse(JSON.stringify(state.runtimeSelection())),{model:'native-haiku',effort:'high'},'A stopped effort-only override preserves the last native model display');
 state.current.state.launch_pending=false;state.current.state.launch_settings={model:'stale-model',effort:'medium'};state.current.runtime.applied.effort='xhigh';
 assert.deepEqual(JSON.parse(JSON.stringify(state.runtimeSelection())),{model:'native-haiku',effort:'xhigh'},'Stale launch choices do not hide native readback on resume');
 state.current.state.phase='starting';state.renderRuntimeUI();assert.equal($('runtime-open').disabled,true,'Startup cannot silently lose a selection made after launch arguments were captured');
 state.current.state.phase='stopped';state.current.historical=true;state.renderRuntimeUI();assert.equal($('runtime-open').disabled,true,'Unattached historical views are not edited as new sessions');
 state.current.historical=false;state.current.state.cli_alive=true;state.current.state.phase='idle';state.renderRuntimeUI();
 state.current.updates={phase:'available',installed_version:'2.1.319',available_version:'2.1.321',update_available:true,installation:'native',checked_at:123,settings:{auto_check:true,interval_hours:6}};
 state.current.activity.native.claude_code_version='2.1.318';$('updates-open').click();
 assert.equal($('updates-installed').textContent,'2.1.319');assert.equal($('updates-running').textContent,'2.1.318','Installed and running versions are distinct');assert.equal($('updates-install').disabled,false);
 state.current.state.cli_alive=false;state.renderUpdatesUI();assert.equal($('updates-running').textContent,'会话未运行','A fresh session does not look like an unreported running binary');state.current.state.cli_alive=true;
 $('updates-hours').value='12';state.current.updates.phase='installing';state.renderUpdatesUI();assert.equal($('updates-hours').value,'12','Pushed progress does not overwrite update settings drafts');assert.equal($('updates-install').disabled,true);
 state.current.state.cli_alive=false;state.current.state.phase='stopped';state.current.activity.native={claude_code_version:'2.1.319',models:[{value:'fable',displayName:'Fable 5.1'},{value:'haiku',displayName:'Haiku 5.5'}]};
 state.current.model_catalog={cli_version:'2.1.321',checked_at:1,models:[{value:'fable',displayName:'Fable 5.2'},{value:'haiku',displayName:'Haiku 5.5'}]};
 state.openModelPicker();state.modelKeyboard({key:'End',preventDefault(){},stopPropagation(){}});
 state.current.model_catalog={...state.current.model_catalog,checked_at:2,models:[{value:'fable',displayName:'Fable 5.2'},{value:'claude-fable-5-1',displayName:'Fable 5.1'},{value:'haiku',displayName:'Haiku 5.5'}]};state.renderRuntimeUI();
 assert.equal(run('modelPicker.rows[modelPicker.cursor].value'),'haiku','Pushed catalog refresh retains the focused model when rows are inserted');assert.equal(state.document.activeElement,$('runtime-options').children[2]);
 $('runtime-custom').open=true;$('runtime-custom-model').value='custom/draft';$('runtime-custom-model').focus();state.current.model_catalog.models.push({value:'another',displayName:'Another'});state.renderRuntimeUI();
 assert.equal($('runtime-custom').open,true);assert.equal($('runtime-custom-model').value,'custom/draft');assert.equal(state.document.activeElement,$('runtime-custom-model'),'Refresh preserves custom ID input focus and draft');
 assert.equal(state.availableModels()[0].displayName,'Fable 5.2','Fresh sessions use installed CLI models instead of old session snapshots');
 state.current.state.cli_alive=true;state.renderRuntimeUI();assert.equal(state.availableModels()[0].displayName,'Fable 5.1');assert.ok($('runtime-models-status').textContent.includes('2.1.319'),'An older running session retains its actual native catalog and explains the version');
 assert.equal(state.availableModels('project')[0].displayName,'Fable 5.2','Project defaults use the installed CLI catalog');state.current.activity.native.claude_code_version='2.1.321';state.renderRuntimeUI();assert.equal(state.availableModels()[0].displayName,'Fable 5.2');
 state.closeModelPicker();await new Promise(resolve=>setTimeout(resolve,0));
 let finishCatalog;state.request=(path,payload)=>{calls.push({path,payload});return new Promise(resolve=>{finishCatalog=resolve})};const pendingCatalog=state.refreshModelCatalog(true);
 const pushed={...state.current.model_catalog,checked_at:3};state.current.model_catalog=pushed;finishCatalog({model_catalog:{checked_at:2,refreshing:true,models:[]}});await pendingCatalog;
 assert.equal(state.current.model_catalog,pushed,'An older HTTP reply cannot overwrite a newer pushed catalog');state.request=normalRequest;
 const context=state.fileMentionContext('请查看 @src/中文',12);assert.ok(context&&context.query.startsWith('src/'));
 $('message-input').value='看 @sr 之后';$('message-input').selectionStart='看 @sr'.length;run('fileMention.rows=["src/中文 文件.py"]');state.acceptFileMention(0);
 assert.equal($('message-input').value,'看 @"src/中文 文件.py"  之后','Completion preserves the remaining message and quotes paths with spaces');
 $('file-mention-menu').hidden=false;const before=$('message-input').value;for(const fn of $('message-input').listeners.keydown)fn({key:'Enter',isComposing:true});assert.equal($('message-input').value,before,'IME Enter is never consumed');
 run('inputAttachments.set(sessionKey(),[{id:"sent",kind:"file",name:"one",size:1},{id:"new",kind:"file",name:"two",size:1}])');
 state.clearSentAttachments(state.sessionKey(),[{id:'sent'}]);assert.equal(state.draftAttachments()[0].id,'new','A newly added file survives completion of an older send');
 run('selectedSessionId='+JSON.stringify(b));state.current.state.session_id=b;assert.equal(state.draftAttachments().length,0);
 run('selectedSessionId='+JSON.stringify(a));state.current.state.session_id=a;assert.equal(state.draftAttachments()[0].id,'new');
 let release;state.readFileBase64=()=>new Promise(resolve=>{release=resolve});const uploading=state.uploadInputFiles([{name:'test.txt'}]);
 run('selectedSessionId='+JSON.stringify(b));state.current.state.session_id=b;release('YWJj');await uploading;
 assert.equal(calls.at(-1).payload.session,a,'Upload in progress remains assigned to its original session');assert.equal(state.draftAttachments().length,0);
 run('selectedSessionId='+JSON.stringify(a));state.current.state.session_id=a;assert.equal(state.draftAttachments().at(-1).id,'uploaded');
 console.log('RUNTIME_READBACK_GENERATION_UPLOAD_SCOPE_DRAFT_IME_FILE_COMPLETION_CHECK_OK');
 let submits=0;$('message-form').requestSubmit=button=>{assert.equal(button,$('send-button'));submits++};$('send-button').disabled=false;
 const enter=extra=>{const event={target:$('message-input'),key:'Enter',defaultPrevented:false,preventDefault(){this.defaultPrevented=true},...extra};for(const fn of $('message-form').listeners.keydown)fn(event);return event};
 assert.equal(enter({}).defaultPrevented,true);assert.equal(submits,1,'Enter submits through the existing form');
 for(const extra of [{shiftKey:true},{ctrlKey:true},{altKey:true},{metaKey:true},{isComposing:true},{keyCode:229},{defaultPrevented:true},{target:$('runtime-custom-model')}])enter(extra);
 assert.equal(submits,1,'Newlines, IME, consumed completion keys and other fields do not submit');
 run('fileMention.composing=true');enter({});run('fileMention.composing=false');assert.equal(submits,1);
 $('send-button').disabled=true;enter({});assert.equal(submits,1,'Disabled send cannot be bypassed with Enter');
 console.log('ENTER_SEND_SHIFT_NEWLINE_IME_COMPLETION_CHECK_OK');
}
check().catch(e=>{console.error(e);process.exitCode=1});
