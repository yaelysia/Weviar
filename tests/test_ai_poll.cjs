'use strict';
const assert=require('node:assert/strict'), fs=require('node:fs'), vm=require('node:vm');
const src=fs.readFileSync('ai-runtime.js','utf8');
const part=(a,b)=>src.slice(src.indexOf(a),src.indexOf(b,src.indexOf(a)));
const request=[], replies=[], home={value:'甲草稿'};
const ctx={
    call:async(op,args)=>{request.push({op,args});return replies.shift()},
    details:new Map(), ended:state=>state==='Completed', RECENT:4,
    by:()=>home, modelBusy:false, homeBusy:false, revision:()=>1,
    homeImages:{items:['甲图'],disable(){},urls(){throw Error('unrelated image')},set(){throw Error('unrelated draft')}},
    move(){},HOME:'home',sync(){}
};
vm.createContext(ctx);
const run=code=>vm.runInContext(code,ctx);
run(part('    let pastLimit','    function sync()')+part('    async function begin(text','    // 中控栏里'));
(async()=>{
    const closed=Array.from({length:200},(_,i)=>({id:'done'+i,state:'Completed'}));
    const pending=Array.from({length:13},(_,i)=>({id:'pending'+i,state:'WaitingUser'}));
    replies.push({sessions:closed,next:14},{sessions:pending});
    const {rows}=await ctx.listSessions();
    assert.equal(rows.length,213);
    assert.equal(request[1].args.open,true);
    replies.push({id:'s',state:'Completed',version:1,events:[{seq:1}]});
    const [one,two]=await Promise.all([ctx.readDetail('s'),ctx.readDetail('s')]);
    assert.equal(one,two);
    replies.push({id:'s',state:'Completed',version:2,events:[{seq:2}],after:1});
    const next=await ctx.readDetail('s');
    assert.equal(request.at(-1).args.known_version,1);
    assert.equal(next.events.length,2);
    replies.push({id:'s',same:true,version:2});
    assert.equal(await ctx.readDetail('s'),next);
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
})().catch(error=>{console.error(error);process.exitCode=1});
