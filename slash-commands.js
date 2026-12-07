'use strict';
const slashInput=$('message-input'),slashMenu=$('slash-menu'),slashList=$('slash-options');
const slashState={project:'',source:null,entries:[],rows:[],selected:0,key:'',dismissed:null,forced:false,composing:false};
function commandHelp(command){
 const help=nativeCommandZh[command.name],original=String(command.description||'');
 return {description:help?.description||(/[\u3400-\u9fff]/.test(original)?original:'此命令尚无中文说明，可展开原始说明查看。'),
   hint:help?.hint??command.argumentHint??command.argument_hint??'',original};
}
function commandMatch(name,query){
 if(!query)return 1;
 const value=name.toLowerCase();if(value===query)return 0;if(value.startsWith(query))return 1;if(value.includes(query))return 2;
 let at=0;for(const c of value)if(c===query[at])at++;
 return at===query.length?3:null;
}
function commandCandidates(commands,query){
 const needle=query.toLowerCase(),found=new Map();
 for(const command of commands){
  if(typeof command.name!=='string'||!command.name||/[\s/]/.test(command.name))continue;
  const help=commandHelp(command),names=[command.name,...(Array.isArray(command.aliases)?command.aliases.filter(a=>typeof a==='string'&&a&&!/[\s/]/.test(a)):[])];
  for(const name of new Set(names)){
   const alias=name!==command.name;if(alias&&!needle)continue;
   let score=commandMatch(name,needle);
   if(alias&&score!==0&&score!==1)continue;
   if(score===null&&!alias&&needle&&help.description.toLowerCase().includes(needle))score=4;
   if(score===null)continue;
   const row={name,command,help,alias,score},previous=found.get(name);
   if(!previous||previous.alias&&!alias)found.set(name,row);
  }
 }
 return [...found.values()].sort((a,b)=>a.score-b.score||Number(a.alias)-Number(b.alias)||a.name.localeCompare(b.name,'en'));
}
function commandContext(value,caret,forced=false){
 const match=/^([ \t]*)\/([^\s]*)/.exec(value);
 if(match){const from=match[1].length,to=match[0].length;return {query:match[2],from,to,complete:caret>=from&&caret<=to}}
 return forced?{query:'',from:0,to:0,complete:true}:null;
}
function nativeCommandSource(){return current?.activity?.native?.commands||current?.state?.native?.commands||null}
function hideSlashCommands(){
 slashMenu.hidden=true;slashInput.setAttribute('aria-expanded','false');slashInput.removeAttribute('aria-activedescendant');
}
function dismissSlashCommands(){slashState.dismissed=slashState.key;slashState.forced=false;hideSlashCommands()}
function selectSlashRow(index,scroll=false){
 slashState.selected=index;
 const children=[...slashList.children];
 for(let i=0;i<children.length;i++){children[i].classList.toggle('active',i===index);children[i].setAttribute('aria-selected',String(i===index))}
 const row=slashState.rows[index],element=children[index];
 if(!row||!element){slashInput.removeAttribute('aria-activedescendant');$('slash-original-text').textContent='';return}
 slashInput.setAttribute('aria-activedescendant',element.id);$('slash-original-text').textContent=row.help.original||'原生命令未提供说明。';
 if(scroll)element.scrollIntoView({block:'nearest'});
}
function showCommandHint(context,commands){
 const box=$('slash-hint');
 const command=context&&commands.find(c=>c.name===context.query||Array.isArray(c.aliases)&&c.aliases.includes(context.query));
 box.hidden=!command||context.complete;
 if(!box.hidden){const help=commandHelp(command);box.replaceChildren(node('strong','','/'+context.query),node('span','',help.description));if(help.hint)box.append(node('span','slash-argument','参数：'+help.hint))}
}
function renderSlashCommands(){
 if(slashState.project!==projectId){slashState.project=projectId;slashState.source=null;slashState.key='';slashState.dismissed=null;slashState.forced=false;hideSlashCommands()}
 const commands=nativeCommandSource()||[],context=commandContext(slashInput.value,slashInput.selectionStart??slashInput.value.length,slashState.forced);
 showCommandHint(context,commands);
 const focused=document.activeElement===slashInput||slashMenu.contains(document.activeElement);
 if(slashState.composing||!context?.complete||!focused&&!slashState.forced){hideSlashCommands();return}
 const key=projectId+':'+context.query+':'+context.from+':'+context.to;
 if(slashState.dismissed===key){hideSlashCommands();return}
 if(slashState.source!==commands||slashState.key!==key){
  slashState.source=commands;slashState.key=key;slashState.rows=commandCandidates(commands,context.query);slashState.selected=0;slashList.replaceChildren();
  for(let i=0;i<slashState.rows.length;i++){
   const row=slashState.rows[i],option=node('button','slash-option'),heading=node('span','slash-option-heading');
   option.type='button';option.id='slash-option-'+i;option.setAttribute('role','option');option.tabIndex=-1;
   heading.append(node('strong','','/'+row.name));if(row.alias)heading.append(node('span','slash-alias','/'+row.command.name+' 的别名'));
   option.append(heading,node('span','slash-description',row.help.description));
   if(row.help.hint)option.append(node('span','slash-argument',row.help.hint));
   option.addEventListener('pointerdown',e=>e.preventDefault());
   option.addEventListener('click',()=>acceptSlashCommand(i));slashList.append(option);
  }
 }
 $('slash-empty').hidden=!!slashState.rows.length;
 $('slash-empty').textContent=commands.length?'没有匹配的命令；可以按命令名称、别名或中文功能查找。':'当前会话尚未返回命令列表，连接后会自动更新。';
 $('slash-count').textContent=slashState.rows.length+' 项';
 $('slash-original').hidden=!slashState.rows.length;
 $('slash-note').textContent=slashState.forced&&!/^\s*\//.test(slashInput.value)&&slashInput.value?'选择后将命令放到开头，现有输入保留为参数。':'↑ ↓ 选择 · Tab / Enter 补全 · Esc 收起 · 点击发送执行';
 slashMenu.hidden=false;slashInput.setAttribute('aria-expanded','true');selectSlashRow(slashState.selected);
}
function acceptSlashCommand(index){
 const row=slashState.rows[index];if(!row)return;
 const context=commandContext(slashInput.value,slashInput.selectionStart??slashInput.value.length,slashState.forced);if(!context?.complete)return;
 const head=slashInput.value.slice(0,context.from),tail=slashInput.value.slice(context.to),space=!tail||!/^\s/.test(tail)?' ':'';
 const value=head+'/'+row.name+space+tail,caret=head.length+row.name.length+1+(space?1:/^[ \t]/.test(tail)?1:0);
 slashInput.value=value;slashInput.focus();slashInput.setSelectionRange(caret,caret);
 slashState.forced=false;hideSlashCommands();slashInput.dispatchEvent(new Event('input',{bubbles:true}));
}
function openSlashCommands(){
 slashState.project=projectId;slashState.dismissed=null;slashState.forced=true;slashInput.focus();renderSlashCommands();
}
slashInput.addEventListener('input',()=>{if(slashState.composing)return;slashState.dismissed=null;slashState.forced=false;renderSlashCommands()});
slashInput.addEventListener('focus',()=>renderSlashCommands());
slashInput.addEventListener('click',()=>renderSlashCommands());
slashInput.addEventListener('compositionstart',()=>{slashState.composing=true;hideSlashCommands()});
slashInput.addEventListener('compositionend',()=>{slashState.composing=false;slashState.dismissed=null;renderSlashCommands()});
slashInput.addEventListener('keyup',e=>{if(['ArrowLeft','ArrowRight','Home','End'].includes(e.key))renderSlashCommands()});
slashInput.addEventListener('keydown',e=>{
 if(e.isComposing||slashState.composing||e.keyCode===229||slashMenu.hidden)return;
 if(e.key==='Escape'){e.preventDefault();dismissSlashCommands();return}
 if(e.altKey||e.ctrlKey||e.metaKey||e.shiftKey||!slashState.rows.length)return;
 if(e.key==='ArrowDown'||e.key==='ArrowUp'){
  e.preventDefault();const step=e.key==='ArrowDown'?1:-1;selectSlashRow((slashState.selected+step+slashState.rows.length)%slashState.rows.length,true);
 }else if(e.key==='Tab'||e.key==='Enter'){e.preventDefault();acceptSlashCommand(slashState.selected)}
});
document.addEventListener('pointerdown',e=>{if(!$('slash-input-wrap').contains(e.target)&&!$('native-commands').contains(e.target))dismissSlashCommands()});
document.addEventListener('focusin',e=>{if(!$('slash-input-wrap').contains(e.target)&&!$('native-commands').contains(e.target))hideSlashCommands()});
$('message-form').addEventListener('submit',()=>{slashState.forced=false;hideSlashCommands();$('slash-hint').hidden=true});
$('native-commands').addEventListener('click',openSlashCommands);
