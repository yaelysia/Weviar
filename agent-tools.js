'use strict';

// Dialogs, the inspector and activity feed share the same bound session.
// The caller invalidates scope on navigation, including same-device changes.
function agentTools({ui,node,note,reply,client,current,showOptions,setWorkspace,scope,refresh}) {
    function button(label,action) {
        const b=node('button',label);
        b.type='button';
        b.onclick=action;
        return b;
    }
    const ref=p=>({id:p.project.id,session:p.thread.thread_id});
    const error=e=>note('status',e.message,true);
    function flash(p,action) {
        const key=scope();
        return async()=>{
            if (key!==scope() || p!==current()) return;
            try {await action();}
            catch(e){if (key===scope()) error(e);}
        };
    }
    function closePanel() {
        ui('inspector').hidden=true;
        ui('details').setAttribute('aria-expanded','false');
    }
    function info(p) {
        if (!p || ui('inspector').hidden) return;
        const value=p.live||{};
        const summary=[p.target.name,p.label,p.account].filter(Boolean).join(' · ');
        const selected=(id,reported)=>ui(id).value?ui(id).selectedOptions[0]?.text:reported||ui(id).selectedOptions[0]?.text;
        const lines=[['执行端',summary],['会话',p.thread?.thread_id],['派单',p.task],
            ['模型',selected('model',value.model)],['强度',!ui('effort').hidden&&selected('effort',value.effort)],
            ['权限',p.cc?selected('cc-mode',value.mode):ui('write').selectedOptions[0]?.text],
            ['用量',ui('tokens').textContent]];
        ui('info').replaceChildren(...lines.filter(([,text])=>text).map(([label,text])=>{
            const row=node('div','');
            row.append(node('small',label),node('span',text));
            return row;
        }));
        ui('roots').textContent=[p.binding?'织域项目 · '+p.binding.name:'节点目录 · '+p.target.name,ui('dir').value].filter(Boolean).join('\n');
        for(const d of p.binding?.directories||[]){
            if(d.project.directory_id===p.binding.project.directory_id)continue;
            const access=!d.target?'不可用':d.deviceId===p.target.device?'同节点':'跨设备';
            ui('roots').append(node('p',access+' · '+d.label+'\n'+d.project.working_directory));
        }
        ui('jobs').replaceChildren(...(value.tasks||[]).map(t=>node('p',(t.description||t.id)+' · '+t.status)));
        if (p.task) ui('jobs').append(button('查看本轮任务',()=>ui('receipt').click()));
        if (!ui('jobs').childElementCount) ui('jobs').textContent='暂无上报的后台任务';
        for (const id of ['git','diff']) ui(id).disabled=!ui('dir').value.trim()||!p.panel;
    }
    ui('close').onclick=closePanel;
    ui('details').onclick=()=>{
        if (!ui('inspector').hidden) return closePanel();
        ui('inspector').hidden=false;
        ui('details').setAttribute('aria-expanded','true');
        info(current());
    };
    let workspaceVersion=0;
    function clearWorkspace(){
        ++workspaceVersion;
        ui('changes').replaceChildren();
    }
    function workspace(p,view) {
        const path=ui('dir').value.trim();
        if (!path) throw Error('请先选择工作目录');
        if (!p.panel) throw Error('请先更新执行设备上的织域。');
        return client.manage(p,'agent-workspace',{workspace:path,view});
    }
    function diff(text) {
        const pre=node('pre','','agent-diff');
        for(const line of text.split('\n').slice(0,1500)){
            pre.append(node('span',line+'\n',line.startsWith('+')?'added':line.startsWith('-')?'removed':''));
        }
        if (text.split('\n').length>1500) pre.append('… 其余行已折叠');
        return pre;
    }
    async function git(view) {
        const p=current(), ticket=++workspaceVersion, area=ui('changes');
        const valid=()=>p===current() && ticket===workspaceVersion;
        area.textContent='读取中…';
        try {
            const data=await workspace(p,view);
            if(!valid())return;
            area.replaceChildren();
            if(view==='diff'){
                area.append(node('small',data.limited?'工作区改动较大，仅显示末段':'相对 HEAD 的已跟踪改动，含已有修改'),
                    diff(data.diff||'暂无已跟踪文件改动'));
                return;
            }
            if(!data.git){area.textContent='当前目录不在 Git 工作树中';return;}
            area.append(node('strong',data.branch||'分离的 HEAD'),node('pre',data.status||'工作区干净'));
            if(!p.thread && !p.binding && !p.cc && data.worktrees?.length>1){
                area.append(node('small','切换现有工作树'));
                for(const path of data.worktrees)area.append(button(path,()=>{
                    if(valid() && !ui('dir').disabled && !ui('dir').readOnly) setWorkspace(path);
                }));
            }
        } catch(e){if(valid()) area.textContent=e.message;}
    }
    ui('git').onclick=()=>git('summary');
    ui('diff').onclick=()=>git('diff');
    function insert(text) {
        const field=ui('prompt');
        field.setRangeText(text,field.selectionStart,field.selectionEnd,'end');
        field.focus();
        field.dispatchEvent(new Event('input'));
    }
    ui('mention').onclick=()=>showOptions('引用执行设备文件',async(p,valid)=>{
        const data=await workspace(p,'files');
        const search=node('input',''), list=node('div','','agent-file-list');
        search.placeholder='按路径搜索';
        search.type='search';
        search.oninput=()=>{
            const query=search.value.toLowerCase();
            list.replaceChildren(...data.files.filter(f=>f.toLowerCase().includes(query)).slice(0,80).map(f=>
                button(f,()=>{if(valid()){ui('dialog').close();insert('@'+JSON.stringify(f)+' ');}})));
            if(!list.childElementCount) list.textContent='没有匹配的文件';
        };
        search.oninput();
        requestAnimationFrame(()=>{if(valid())search.focus();});
        return [search,list];
    });
    ui('commands').onclick=()=>showOptions('会话操作',async(p,valid)=>{
        const jump=(name,fn)=>button(name,()=>{if(valid()){ui('dialog').close();fn();}});
        const rows=[jump('/files　引用文件',()=>ui('mention').click()),jump('/diff　查看工作区改动',()=>{
            if(ui('inspector').hidden)ui('details').click();
            ui('diff').click();
        }),jump('/usage　查看限额',()=>ui('quota').click()),jump('/new　新建对话',()=>ui('new').click())];
        if(p.cc) {
            rows.push(node('small','原生命令由 Claude Code 解析，点击后插入草稿'));
            for(const cmd of p.commands||[]){
                const name=cmd.replace(/^\//,'');
                if(/^[\w:.-]{1,80}$/.test(name)) rows.push(jump('/'+name,()=>insert('/'+name+' ')));
            }
        }
        return rows;
    });
    function files(p) {
        ui('files').hidden=!p.files.length;
        ui('files').replaceChildren(...p.files.map((file,i)=>button(file.name+' ×',()=>{
            if (current()===p && !ui('prompt').disabled){p.files.splice(i,1);files(p);}
        })));
    }
    function attach(items) {
        const p=current();
        if(!p || ui('prompt').disabled || ui('add').disabled || !items.length)return;
        const batch=[...p.files,...items];
        if(batch.length>8 || batch.reduce((n,f)=>n+f.size,0)>2*1024*1024)
            return note('status','一次最多 8 个附件，共 2 MiB。大文件请用存储传输后引用。',true);
        if(!p.cc && batch.some(f=>!['image/jpeg','image/webp','image/png'].includes(f.type)))
            return note('status','Codex 接受 PNG、JPEG、WebP。其他文件可用 @ 引用工作区路径。',true);
        p.files=batch;files(p);
    }
    ui('add').onclick=()=>ui('file').click();
    ui('file').onchange=e=>{attach([...e.target.files]);e.target.value='';};
    ui('prompt').onpaste=e=>{
        const items=[...e.clipboardData.files];
        if(items.length){e.preventDefault();attach(items);}
    };
    ui('compose').ondragover=e=>e.preventDefault();
    ui('compose').ondrop=e=>{e.preventDefault();attach([...e.dataTransfer.files]);};
    function encode(p){
        return Promise.all(p.files.map(f=>new Promise((resolve,reject)=>{
            const reader=new FileReader();
            reader.onerror=()=>reject(Error('附件读取失败'));
            reader.onload=()=>resolve(p.cc?{name:f.name,data:reader.result.split(',')[1]}:reader.result);
            reader.readAsDataURL(f);
        })));
    }
    function toolDetails(p,t) {
        return showOptions(t.name,async()=>{
            const data=await client.invoke(p,'tool',{...ref(p),tool:t.id});
            const rows=[node('strong',data.path||data.command||data.name)];
            if(data.before||data.after)rows.push(diff([...(data.before?data.before.split('\n').map(l=>'-'+l):[]),
                ...data.after.split('\n').map(l=>'+'+l)].join('\n')));
            if(data.output)rows.push(node('pre',data.output));
            return rows;
        });
    }
    function approval(p,q) {
        if (q.details?.truncated||q.truncated) return node('p','内容过长，请打开原任务核对完整请求后审批。');
        if(!p.cc) return nodeManagement.ticketForm(p.task,q,()=>refresh(p),async params=>{
            if(p!==current())throw Error('会话已切换');
            await client.manage(p,'codex-task-respond',params);
        });
        const box=node('section','','project-ticket');
        box.append(node('strong',q.name||'等待审批'),node('pre',q.details));
        const answers={};
        if(q.name==='AskUserQuestion'){
            for(const question of JSON.parse(q.details).questions||[]){
                const field=node('input','');
                field.placeholder=question.options?.map(v=>v.label).join(' / ')||'填写回答';
                field.oninput=()=>{answers[question.question]=field.value;};
                box.append(node('label',question.question),field);
            }
        }
        for(const allow of [true,false]){
            const b=button(allow?q.name==='AskUserQuestion'?'提交回答':'允许本次':'拒绝',flash(p,async()=>{
                const response=allow?{behavior:'allow',updatedInput:q.name==='AskUserQuestion'?{...JSON.parse(q.details),answers}:JSON.parse(q.details)}
                    :{behavior:'deny',message:'用户拒绝本次操作'};
                box.inert=true;
                try{
                    await client.invoke(p,'respond',{...ref(p),request_id:q.id,response});
                    refresh(p);
                } catch(e){box.inert=false;throw e;}
            }));
            box.append(b);
        }
        return box;
    }
    function render(p,value,active) {
        if(p!==current())return;
        p.live=value;
        const log=ui('log'), near=log.scrollHeight-log.scrollTop-log.clientHeight<85;
        const steps=ui('steps'), pending=ui('questions');
        const list=value.tools||[];
        const capped=value.tool_count==null && list.length>=(p.cc?30:24);
        const count=value.tool_count??list.length, key=JSON.stringify([count,capped,list]);
        if(key!==p.stepKey){
            p.stepKey=key;
            const group=node('details','');
            group.open=!!steps.firstChild?.open;
            group.append(node('summary','工具活动 · '+(capped?'至少 ':'')+count+'　'+(list[0]?.name||'')));
            if(count>list.length)group.append(node('small','最近 '+list.length+' 次调用'));
            for (const t of list) {
                const label=[t.name,t.detail,t.status].filter(Boolean).join(' · ');
                group.append(p.cc?button(label,()=>toolDetails(p,t)):node('p',label));
            }
            steps.replaceChildren(...(list.length?[group]:[]));
        }
        const partial=active?value.partial||'':'';
        if (partial!==p.partial){
            p.partial=partial;
            ui('partial').replaceChildren(...(partial?[reply(partial)]:[]));
        }
        const requests=value.pending||[];
        const ids=JSON.stringify(requests.map(q=>q.id));
        if(ids!==p.questionKey){
            p.questionKey=ids;
            pending.replaceChildren(...requests.map(q=>approval(p,q)));
        }
        ui('live').hidden=!list.length&&!partial&&!requests.length;
        const ctx=value.context;
        ui('tokens').textContent=ctx?.totalTokens!=null?'上下文约 '+ctx.totalTokens.toLocaleString()+
            (ctx.maxTokens?' / '+ctx.maxTokens.toLocaleString():'')+' tokens':'';
        ui('stop').hidden=!active;
        ui('stop').disabled=!!value.cancel_requested;
        ui('phase').hidden=!active;
        ui('phase').textContent=requests.length?'待处理':value.queued?'排队 '+value.queued:'执行中';
        if(near)log.scrollTop=log.scrollHeight;
        info(p);
    }
    ui('stop').onclick=()=>{
        const p=current(), key=scope();
        ui('stop').disabled=true;
        flash(p,async()=>{
            try{
                if(p.cc) await client.invoke(p,'interrupt',ref(p));
                else await client.manage(p,'codex-task-cancel',{id:p.task});
                if(scope()===key)note('status','已请求中断，正在核对执行状态…');
            }catch(e){if(scope()===key)ui('stop').disabled=false;throw e;}
        })();
    };
    function reset(p){
        clearWorkspace();
        p.live=p.stepKey=p.questionKey=p.partial=null;
        for(const id of ['phase','stop','live']) ui(id).hidden=true;
        for(const id of ['partial','questions','steps','tokens','config'])ui(id).replaceChildren();
        files(p);info(p);
    }
    return {reset,render,files,encode,info,clearWorkspace,closePanel};
}
