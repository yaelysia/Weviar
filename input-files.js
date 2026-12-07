'use strict';
const inputAttachments=new Map(),attachmentUploads=new Map(),attachmentErrors=new Map();
let attachmentStamp='',attachmentPreviewVersion=0;
function draftAttachments(){return inputAttachments.get(sessionKey())||[]}
function uploadsPending(){return (attachmentUploads.get(sessionKey())||0)>0}
function clearSentAttachments(key,files){const sent=new Set(files.map(f=>f.id));inputAttachments.set(key,(inputAttachments.get(key)||[]).filter(f=>!sent.has(f.id)));renderInputFiles()}
function attachmentUrl(file,scope,preview=false){const query=new URLSearchParams({id:scope.id,attachment:file.id});if(file.session_id||scope.session)query.set('session',file.session_id||scope.session);return '/api/attachment'+(preview?'-preview':'')+'?'+query}
function fileSize(size){return size>=1048576?(size/1048576).toFixed(1)+' MB':size>=1024?(size/1024).toFixed(1)+' KB':size+' B'}
function attachmentCard(file,scope,remove){
 const card=node('div','attachment-card');
 if(file.kind==='image'){const image=node('img');image.src=attachmentUrl(file,scope);image.alt=file.name;card.append(image)}
 const label=node('div','attachment-name');label.append(node('strong','',file.name),node('div','hint',fileSize(file.size)));card.append(label);
 card.append(sessionButton('预览',()=>openAttachment(file,scope).catch(e=>toast(e.message))));
 if(remove)card.append(sessionButton('移除',remove));return card;
}
function renderInputFiles(){
 const key=sessionKey(),files=draftAttachments(),pending=uploadsPending(),disabled=!!current?.historical;
 $('attach-files').disabled=disabled;$('attachment-picker').disabled=disabled;
 if(pending)$('send-button').disabled=true;
 $('attachment-status').textContent=pending?'正在保存附件…':attachmentErrors.get(key)||'';
 const stamp=JSON.stringify([key,files.map(f=>f.id)]);if(stamp===attachmentStamp)return;attachmentStamp=stamp;
 const scope={id:projectId,session:current?.state.session_id},box=$('input-attachments');box.replaceChildren();
 for(const file of files)box.append(attachmentCard(file,scope,async()=>{
  try{
   await request('/api/attachment-discard',{...scope,attachment:file.id});
   inputAttachments.set(key,(inputAttachments.get(key)||[]).filter(f=>f.id!==file.id));
   attachmentStamp='';renderInputFiles();
  }catch(error){if(sessionKey()===key)toast(error.message)}
 }));
}
function readFileBase64(file){return new Promise((resolve,reject)=>{const reader=new FileReader();reader.onload=()=>resolve(String(reader.result).split(',')[1]);reader.onerror=()=>reject(reader.error||new Error('读取文件失败'));reader.readAsDataURL(file)})}
async function uploadInputFiles(files){
 if(!projectId||!current||current.historical){toast('请先选择运行会话或新建会话');return}
 const scope=runtimeTarget(),key=sessionKey();attachmentUploads.set(key,(attachmentUploads.get(key)||0)+1);attachmentErrors.delete(key);renderInputFiles();
 try{for(const file of files){const data=await readFileBase64(file),value=await request('/api/attachment',{...scope,name:file.name,data});inputAttachments.set(key,[...(inputAttachments.get(key)||[]),value.attachment]);if(sessionKey()===key){attachmentStamp='';renderInputFiles()}}}
 catch(e){attachmentErrors.set(key,e.message);if(sessionKey()===key)toast(e.message)}
 finally{attachmentUploads.set(key,attachmentUploads.get(key)-1);if(sessionKey()===key)renderSessionUI()}
}
async function openAttachment(file,scope){
 const version=++attachmentPreviewVersion,box=$('attachment-preview');box.replaceChildren();$('attachment-title').textContent=file.name;
 if(!$('attachment-dialog').open)$('attachment-dialog').showModal();
 if(file.kind==='image'){const image=node('img','attachment-preview-image');image.src=attachmentUrl(file,scope);image.alt=file.name;box.append(image)}
 else{box.append(node('p','hint','正在读取文件预览…'));const value=await request(attachmentUrl(file,scope,true));if(version!==attachmentPreviewVersion)return;box.replaceChildren(node('pre','',value.text??'此文件不是 UTF-8 文本，可下载后查看，发送时会保留完整文件。'));if(value.truncated)box.append(node('p','hint','这里只显示开头 64 KB，发送的是完整文件。'))}
 const link=node('a','button small','下载原文件');link.href=attachmentUrl(file,scope);link.download=file.name;box.append(link);
}
function decorateMessageFiles(element,item){
 if(element.dataset.filesDecorated)return;element.dataset.filesDecorated='1';
 const box=node('div','message-attachments'),scope={id:projectId,session:item.session_id||current?.state.session_id};
 for(const file of item.attachments||[])box.append(attachmentCard(file,scope));
 for(const source of item.native_images||[]){if(source.type!=='base64'||!['image/png','image/jpeg','image/gif','image/webp'].includes(source.media_type))continue;const image=node('img','attachment-preview-image');image.src='data:'+source.media_type+';base64,'+source.data;image.alt='原生消息图片';box.append(image)}
 if(box.children.length)element.append(box);
}
$('attach-files').addEventListener('click',()=>$('attachment-picker').click());
$('attachment-picker').addEventListener('change',e=>{const files=Array.from(e.target.files||[]);e.target.value='';if(files.length)uploadInputFiles(files)});
$('attachment-close').addEventListener('click',()=>{attachmentPreviewVersion++;$('attachment-dialog').close()});
$('message-input').addEventListener('paste',e=>{
 const files=Array.from(e.clipboardData?.items||[]).filter(i=>i.kind==='file').map(i=>i.getAsFile()).filter(Boolean);if(!files.length)return;
 e.preventDefault();const text=e.clipboardData.getData('text/plain');if(text){e.target.setRangeText(text,e.target.selectionStart,e.target.selectionEnd,'end');e.target.dispatchEvent(new Event('input',{bubbles:true}))}uploadInputFiles(files);
});
$('message-form').addEventListener('dragover',e=>{if(Array.from(e.dataTransfer?.types||[]).includes('Files')){e.preventDefault();$('message-form').classList.add('drag-files')}});
$('message-form').addEventListener('dragleave',e=>{if(!$('message-form').contains(e.relatedTarget))$('message-form').classList.remove('drag-files')});
$('message-form').addEventListener('drop',e=>{const files=Array.from(e.dataTransfer?.files||[]);$('message-form').classList.remove('drag-files');if(files.length){e.preventDefault();uploadInputFiles(files)}});

const fileMention={rows:[],selected:0,version:0,timer:null,composing:false,context:null},fileInput=$('message-input');
function fileMentionContext(value,caret){
 const before=value.slice(0,caret),match=/(?:^|\s)@(?:"([^"]*)|([^\s"]*))$/.exec(before);if(!match)return null;
 const quoted=match[1]!==undefined,query=match[1]??match[2];let end=caret;
 if(quoted){const close=value.indexOf('"',caret);if(close>=0)end=close+1}else end+=/^[^\s"]*/.exec(value.slice(caret))[0].length;
 return {query,from:caret-query.length-(quoted?2:1),to:end};
}
function hideFileMentions(){fileMention.version++;clearTimeout(fileMention.timer);$('file-mention-menu').hidden=true;if(fileInput.getAttribute('aria-controls')==='file-mention-options'){fileInput.setAttribute('aria-expanded','false');fileInput.setAttribute('aria-controls','slash-options');fileInput.removeAttribute('aria-activedescendant')}}
function selectFileMention(index){
 fileMention.selected=index;const children=[...$('file-mention-options').children];children.forEach((el,i)=>{el.classList.toggle('active',i===index);el.setAttribute('aria-selected',String(i===index))});
 if(children[index]){fileInput.setAttribute('aria-activedescendant',children[index].id);children[index].scrollIntoView({block:'nearest'})}
}
function acceptFileMention(index){
 const file=fileMention.rows[index],context=fileMentionContext(fileInput.value,fileInput.selectionStart);if(!file||!context)return;
 const reference='@'+(/[\s"\\]/.test(file)?JSON.stringify(file):file)+' ',value=fileInput.value;
 fileInput.value=value.slice(0,context.from)+reference+value.slice(context.to);const caret=context.from+reference.length;hideFileMentions();fileInput.focus();fileInput.setSelectionRange(caret,caret);fileInput.dispatchEvent(new Event('input',{bubbles:true}));
}
function scheduleFileMentions(){
 const context=fileMentionContext(fileInput.value,fileInput.selectionStart??fileInput.value.length);hideFileMentions();
 if(!context||fileMention.composing||!current||current.historical||document.activeElement!==fileInput)return;
 const version=fileMention.version,scope=runtimeTarget(),key=sessionKey();fileMention.context=context;fileMention.rows=[];$('file-mention-options').replaceChildren();$('file-mention-note').textContent='正在查找云端项目文件…';$('file-mention-menu').hidden=false;
 fileInput.setAttribute('aria-controls','file-mention-options');fileInput.setAttribute('aria-expanded','true');
 fileMention.timer=setTimeout(async()=>{
  try{const query=new URLSearchParams({...scope,query:context.query}),value=await request('/api/file-suggestions?'+query);if(version!==fileMention.version||sessionKey()!==key)return;
   fileMention.rows=value.files;const box=$('file-mention-options');box.replaceChildren();
   value.files.forEach((file,i)=>{const button=node('button','file-mention-option',file);button.id='file-mention-'+i;button.type='button';button.setAttribute('role','option');button.addEventListener('pointerdown',e=>e.preventDefault());button.addEventListener('click',()=>acceptFileMention(i));box.append(button)});
   $('file-mention-note').textContent=value.files.length?'↑ ↓ 选择 · Tab / Enter 插入引用'+(value.more?' · 可继续输入缩小范围':''):'没有匹配文件；仍可直接输入完整路径。';selectFileMention(0);
  }catch(e){if(version===fileMention.version)$('file-mention-note').textContent=e.message}
 },180);
}
fileInput.addEventListener('input',scheduleFileMentions);fileInput.addEventListener('click',scheduleFileMentions);fileInput.addEventListener('focus',scheduleFileMentions);
fileInput.addEventListener('compositionstart',()=>{fileMention.composing=true;hideFileMentions()});fileInput.addEventListener('compositionend',()=>{fileMention.composing=false;scheduleFileMentions()});
fileInput.addEventListener('keyup',e=>{if(['ArrowLeft','ArrowRight','Home','End'].includes(e.key))scheduleFileMentions()});
fileInput.addEventListener('keydown',e=>{if(e.isComposing||fileMention.composing||e.keyCode===229||$('file-mention-menu').hidden)return;if(e.key==='Escape'){e.preventDefault();hideFileMentions();return}if(e.altKey||e.ctrlKey||e.metaKey||e.shiftKey||!fileMention.rows.length)return;if(e.key==='ArrowDown'||e.key==='ArrowUp'){e.preventDefault();selectFileMention((fileMention.selected+(e.key==='ArrowDown'?1:-1)+fileMention.rows.length)%fileMention.rows.length)}else if(e.key==='Enter'||e.key==='Tab'){e.preventDefault();acceptFileMention(fileMention.selected)}});
document.addEventListener('pointerdown',e=>{if(e.target!==fileInput&&!$('file-mention-menu').contains(e.target))hideFileMentions()});
document.addEventListener('focusin',e=>{if(e.target!==fileInput&&!$('file-mention-menu').contains(e.target))hideFileMentions()});
$('message-form').addEventListener('submit',hideFileMentions);
$('message-form').addEventListener('keydown',e=>{
 if(e.target!==fileInput||e.defaultPrevented||e.key!=='Enter'||e.shiftKey||e.ctrlKey||e.altKey||e.metaKey||e.isComposing||fileMention.composing||e.keyCode===229)return;
 e.preventDefault();const send=$('send-button');if(!send.disabled)$('message-form').requestSubmit(send);
});
fileInput.title='Enter 发送，Shift+Enter 换行';
