const assert=require('node:assert/strict');
const fs=require('node:fs');
const vm=require('node:vm');
const path=require('node:path');

function check(){
 const elements=new Map(),document={activeElement:null,listeners:{},addEventListener(name,action){this.listeners[name]=action}};
 function element(tag='div',className='',text=''){
  return {tagName:tag,className,textContent:text,children:[],listeners:{},attrs:{},value:'',hidden:false,selectionStart:0,selectionEnd:0,
   classList:{toggle(){}},append(...nodes){this.children.push(...nodes)},replaceChildren(...nodes){this.children=nodes},
   setAttribute(name,value){this.attrs[name]=value},removeAttribute(name){delete this.attrs[name]},
   addEventListener(name,action){(this.listeners[name]??=[]).push(action)},dispatchEvent(event){for(const fn of this.listeners[event.type]||[])fn(event)},
   focus(){document.activeElement=this;this.dispatchEvent({type:'focus'})},setSelectionRange(start,end){this.selectionStart=start;this.selectionEnd=end},
   scrollIntoView(){},contains(target){return target===this||this.children.some(c=>c.contains(target))}};
 }
 const $=id=>{if(!elements.has(id))elements.set(id,element());return elements.get(id)};
 const commands=[
  {name:'clear',aliases:['reset','new'],description:'Start a new session with empty context; previous session stays on disk (resumable with /resume)',argumentHint:'[name]'},
  {name:'compact',description:'Free up context by summarizing the conversation so far'},
  {name:'model',description:'Set the AI model for Claude Code',argumentHint:'<model>'},
  {name:'context',description:'Show current context usage'},
  {name:'custom-command',description:'项目自定义的中文说明'},
  {name:'future-command',description:'An unknown native command'}];
 const state={$,node:element,document,Event:class{constructor(type,options){this.type=type;Object.assign(this,options)}},
  projectId:'one',current:{state:{native:{commands}}}};
 $('slash-input-wrap').append($('message-input'),$('slash-menu'));$('slash-menu').append($('slash-options'));
 vm.createContext(state);
 for(const file of ['native-commands.zh-CN.js','slash-commands.js'])vm.runInContext(fs.readFileSync(path.join(__dirname,'..',file),'utf8'),state);
 const input=$('message-input'),read=js=>vm.runInContext(js,state);
 function type(value,caret=value.length){input.value=value;input.setSelectionRange(caret,caret);input.focus();input.dispatchEvent({type:'input'})}
 function key(key,extras={}){const event={type:'keydown',key,prevented:false,preventDefault(){this.prevented=true},...extras};input.dispatchEvent(event);return event}
 type('/');assert.equal($('slash-menu').hidden,false);assert.equal($('slash-options').children.length,commands.length);
 assert.equal($('message-input').attrs['aria-expanded'],'true');
 type('/new');assert.equal(read('slashState.rows[0].name'),'new');
 assert.ok(read('slashState.rows[0].help.description').includes('新会话'));
 assert.equal(key('Tab').prevented,true);assert.equal(input.value,'/new ');
 assert.equal($('slash-menu').hidden,true);assert.equal($('slash-hint').hidden,false);
 assert.ok($('slash-hint').children.some(n=>n.textContent.includes('新会话')));
 type('/mod opus5.5',4);assert.equal(key('Enter').prevented,true);assert.equal(input.value,'/model opus5.5');
 assert.equal(input.selectionStart,'/model '.length);
 type('/新会话');assert.equal(read('slashState.rows[0].name'),'clear');
 key('Enter');assert.equal(input.value,'/clear ');
 type('/context');key('Escape');assert.equal($('slash-menu').hidden,true);
 state.renderSlashCommands();assert.equal($('slash-menu').hidden,true,'Output pushes must not reopen dismissed suggestions');
 input.dispatchEvent({type:'input'});assert.equal($('slash-menu').hidden,false);
 assert.equal(key('Enter',{shiftKey:true}).prevented,false,'Shift+Enter keeps textarea behavior');
 input.dispatchEvent({type:'compositionstart'});assert.equal($('slash-menu').hidden,true);
 assert.equal(key('Enter',{isComposing:true}).prevented,false);
 assert.equal(key('Enter',{keyCode:229}).prevented,false);
 input.value='/压缩';input.setSelectionRange(3,3);input.dispatchEvent({type:'compositionend'});
 assert.equal(read('slashState.rows[0].name'),'compact');
 type('普通问题 /model');assert.equal($('slash-menu').hidden,true);
 type('/model opus5.5');assert.equal($('slash-menu').hidden,true);assert.equal($('slash-hint').hidden,false);
 assert.equal(key('Enter').prevented,false,'Typing command arguments must not be intercepted');
 type('保留已有的草稿\n第二行');state.openSlashCommands();assert.equal(input.value,'保留已有的草稿\n第二行');
 const index=read('slashState.rows.findIndex(r=>r.name==="compact")');state.acceptSlashCommand(index);
 assert.equal(input.value,'/compact 保留已有的草稿\n第二行');
 type('/');key('ArrowDown');const selected=read('slashState.selected');state.renderSlashCommands();
 assert.equal(read('slashState.selected'),selected,'Unchanged output pushes preserve keyboard selection');
 const originalSummary=element('summary');$('slash-menu').append(originalSummary);document.activeElement=originalSummary;state.renderSlashCommands();
 assert.equal($('slash-menu').hidden,false,'Reading original help stays open during output pushes');input.focus();
 const before=input.value;state.current={state:{native:{commands:[{name:'replacement',description:'新的自定义命令'}]}}};state.renderSlashCommands();
 assert.equal(read('slashState.rows.length'),1);assert.equal(read('slashState.rows[0].name'),'replacement');assert.equal(input.value,before);
 state.current={state:{native:{commands:[]}}};state.renderSlashCommands();assert.ok($('slash-empty').textContent.includes('尚未返回'));
 assert.equal(key('Enter').prevented,false,'An empty menu never selects a guessed command');
 assert.ok(state.commandHelp(commands[4]).description.includes('中文说明'));
 assert.ok(state.commandHelp(commands[5]).description.includes('尚无中文说明'));
 assert.equal(state.commandHelp(commands[5]).original,'An unknown native command');
 const dedup=state.commandCandidates([{name:'clear',aliases:['new']},{name:'new',description:'Real command'}],'new');
 assert.equal(dedup.filter(r=>r.name==='new').length,1);assert.equal(dedup.find(r=>r.name==='new').alias,false);
 const projectFile=process.env.WEVIA_SLASH_COMMAND_FIXTURE;
 if(projectFile){
  const live=JSON.parse(fs.readFileSync(projectFile,'utf8')).native?.commands||[];
  const missing=live.filter(c=>!read('Object.hasOwn(nativeCommandZh,'+JSON.stringify(c.name)+')'));
  assert.deepEqual(missing.map(c=>c.name),[],'All currently installed commands must have Chinese help');
  assert.equal(state.commandCandidates(live,'').length,live.length,'Translations must not hide installed commands');
  assert.ok(!state.commandCandidates(live,'new').some(r=>r.name.startsWith('anthropic-skills:')),'A short alias should not suggest unrelated qualified aliases');
  console.log('CURRENT_NATIVE_COMMANDS_ZH_COVERAGE',live.length);
 }
 console.log('SLASH_COMMANDS_FILTER_ALIAS_KEYBOARD_IME_DRAFT_CHECK_OK');
}
check();
