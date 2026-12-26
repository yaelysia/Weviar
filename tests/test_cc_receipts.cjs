'use strict';
const assert = require('node:assert/strict'), fs = require('node:fs'), vm = require('node:vm');
const src = fs.readFileSync('cc-chat.js','utf8');
const data = new Map(), context = {
    project:'work',chat:{session:'a',pendingKey:'cc:pending:work:a',pending:[],claimed:new Set()},
    editor:{value:'sent'},composerLoaded:true,renderPending(){},updateComposer(){},
    sessionStorage:{setItem:(k,v)=>data.set(k,v),getItem:k=>data.get(k),removeItem:k=>data.delete(k)}
};
vm.createContext(context);
const run = code => vm.runInContext(code,context);
run(fs.readFileSync('native-commands.zh-CN.js','utf8'));
for(const command of ['tasks','resume','permissions','model'])assert.ok(context.terminalSlashCommand('/'+command));
for(const command of ['agents','__remote-workflow','workflow-launch-exec','unknown'])assert.ok(!context.terminalSlashCommand('/'+command));
run(src.slice(src.indexOf('const draftVersions='),src.indexOf('function draftScope(')));
run(src.slice(src.indexOf('function settleDraft('),src.indexOf('function renderPending(')));
for(const changed of [false,true]){
    const owner=context.chat, key=context.draftKey();
    const entry={text:'sent',key,id:'test'+changed};
    owner.pending.push(entry);
    context.savePending(owner);context.rememberDraft();
    context.chat={session:'b'};context.editor.value='other';
    if(changed)run('draftVersions.set("cc:draft:work:a","new-edit")');
    assert.ok(context.finishAttempt(owner,entry,{accepted:true,cursor:{after:5}}));
    assert.equal(data.get(key),changed?'sent':undefined);
    assert.equal(context.readPending(owner.pendingKey).pending.at(-1).cursor.after,5);
    assert.equal(context.editor.value,'other');
    context.chat=owner;context.editor.value='sent';
}
