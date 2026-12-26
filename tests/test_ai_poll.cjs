'use strict';
const assert=require('node:assert/strict'), fs=require('node:fs'), vm=require('node:vm');
const {checkAsync}=require('./frontend.cjs');
const src=fs.readFileSync('ai-runtime.js','utf8');
const part=(a,b)=>src.slice(src.indexOf(a),src.indexOf(b,src.indexOf(a)));
const request=[], replies=[], home={value:'甲草稿'};
const ctx={
    call:async(op,args)=>{request.push({op,args});return replies.shift()},
    WeviarUI:require('../console-ui.js'), details:new Map(), ended:state=>state==='Completed', RECENT:4,
    by:()=>home, modelBusy:false, homeBusy:false, revision:()=>1,
    homeImages:{items:['甲图'],disable(){},urls(){throw Error('unrelated image')},set(){throw Error('unrelated draft')}},
    move(){},HOME:'home',sync(){},reading:null
};
vm.createContext(ctx);
const run=code=>vm.runInContext(code,ctx);
run(part('    let pastLimit','    function sync()')+part('    async function begin(text','    // 中控栏里'));
checkAsync('旧会话分页、审批后读取和首页草稿相互独立', async () => {
    const closed=Array.from({length:200},(_,i)=>({id:'done'+i,state:'Completed'}));
    const pending=Array.from({length:13},(_,i)=>({id:'pending'+i,state:'WaitingUser'}));
    replies.push({sessions:closed,next:14},{sessions:pending});
    const {rows}=await ctx.listSessions();
    assert.equal(rows.length,213);
    assert.equal(request[1].args.open,true);
    replies.push({sessions:closed.slice(0,10),next:33},{sessions:pending,next:20},
        {sessions:closed.slice(10,24),next:2},{sessions:pending.slice(0,1)});
    assert.equal((await ctx.listSessions()).rows.length,38);
    assert.deepEqual(request.slice(-3).map(r=>[r.args.before,r.args.open]),[[33,undefined],[20,undefined],[2,true]]);
    replies.push({id:'s',state:'Completed',version:1,events:[{seq:1}]});
    const [one,two]=await Promise.all([ctx.readDetail('s'),ctx.readDetail('s')]);
    assert.equal(one,two);
    replies.push({id:'s',state:'Completed',version:2,events:[{seq:2}],after:1});
    const next=await ctx.readDetail('s');
    assert.equal(request.at(-1).args.known_version,1);
    assert.equal(next.events.length,2);
    replies.push({id:'s',same:true,version:2});
    assert.equal(await ctx.readDetail('s'),next);
    // A read issued before approval finishes after the updated session has arrived.
    let finish;
    const fresh={id:'s',version:4,events:[],state:'Completed'};
    replies.push(new Promise(resolve=>{finish=resolve}),{id:'s'},fresh);
    const delayed=ctx.readDetail('s');
    await ctx.decide('approve','s',{ticket:'old'});
    assert.equal(await ctx.readDetail('s'),fresh);
    finish({id:'s',version:3,state:'WaitingUser',approval:{ticket:'old'},events:[]});
    assert.equal(await delayed,fresh);
    assert.equal(ctx.details.get('s'),fresh);
    const observed=[];
    ctx.details.clear();
    Object.assign(ctx,{host:'run',current:'s',busy:false,retitle(){},data:{state:'WaitingUser',events:[]},
        sessions:[{id:'s',state:'Paused'}],active:()=>false,read:(_reset,observing)=>observed.push(observing)});
    run(part('        function observe()','        function mark()'));
    ctx.observe();
    ctx.data.state='Paused';
    ctx.observe();
    ctx.data.version=ctx.sessions[0].version=3;
    ctx.observe();
    assert.deepEqual(observed,[true,true]);
    ctx.sessions[0].version=4;
    ctx.observe();
    assert.deepEqual(observed,[true,true,true]);

    replies.push({id:'q'});
    assert.equal(await ctx.begin('乙任务'),true);
    assert.equal(request.at(-1).args.inline_images,undefined);
    assert.equal(home.value,'甲草稿');
    ctx.homeBusy=true;
    assert.equal(await ctx.begin('丙'),false);
    assert.equal(home.value,'甲草稿');
});
