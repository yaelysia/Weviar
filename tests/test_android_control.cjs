const assert = require('node:assert/strict');
const {Controller, screenPoint} = require('../android-control.js');

const target = {device:'a'.repeat(64),connection:'generation',member:'member',incarnation:'incarnation'};
const observation = {observation_id:'observation',display:{width:1080,height:2400,rotation:0},
    nodes:[{node_ref:'node'}],image:{width:540,height:1200,image_to_screen:[2,0,0,2,0,0]}};
const memory = () => {
    const values = new Map();
    return {getItem:key=>values.get(key),setItem:(key,value)=>values.set(key,value)};
};
const deferred = () => { let resolve; const promise = new Promise(done=>resolve=done); return {promise,resolve}; };

async function check() {
    const blocked = new Controller(async () => ({active:false,owned:false,
        platform:{available:false,reason:'accessibility_not_granted'}}));
    blocked.select(target);
    await blocked.status();
    assert.match(blocked.message,/无障碍/);
    assert.equal(blocked.session,null);
    const cancelled = new Controller(async () => ({original_request_id:'cancelled-input',state:'completed',result:{state:'cancelled',error:{message:'会话已结束'}}}));
    cancelled.select(target);
    cancelled.last={request_id:'cancelled-input'};
    await cancelled.receipt();
    assert.equal(cancelled.last.state,'cancelled');
    assert.equal(cancelled.message,'会话已结束');
    assert.deepEqual(screenPoint(observation.image,observation.display,{x:145,y:320},{left:10,top:20,width:270,height:600}),{x:540,y:1200});
    assert.deepEqual(screenPoint({width:100,height:50,image_to_screen:[0,1,-1,0,200,50]},
        {width:400,height:400},{x:20,y:10},{left:0,top:0,width:100,height:50}),{x:190,y:70});
    assert.throws(()=>screenPoint(observation.image,observation.display,{x:500,y:2},{left:0,top:0,width:270,height:600}));
    assert.throws(()=>screenPoint({width:100,height:100,image_to_screen:[NaN,0,0,1,0,0]},observation.display,{x:1,y:1},{left:0,top:0,width:100,height:100}));

    const calls = [], storage = memory();
    let count = 0;
    const transport = async (operation,args) => {
        calls.push({operation,args});
        if(operation==='android.control.open') return {state:'opened',session_id:'session'};
        if(operation==='android.screen.inspect') return observation;
        if(operation==='android.input.execute') throw new Error('response lost');
        if(operation==='android.input.receipt') return {original_request_id:args.original_request_id,state:'completed',
            result:{state:'system_completed',session_id:'session',observation}};
        throw new Error(operation);
    };
    const model = new Controller(transport,{storage,makeId:()=>String(++count).padStart(32,'0')});
    model.select(target);
    await model.open(); await model.inspect();
    await assert.rejects(model.execute({kind:'click',node_ref:'node'}),/response lost/);
    const original = model.last.request_id;
    assert.equal(model.last.state,'unknown');
    assert.equal(model.observation,null);
    assert.equal(calls.filter(c=>c.operation==='android.input.execute').length,1);
    await model.receipt();
    assert.equal(calls.at(-1).args.original_request_id,original);
    assert.equal(calls.at(-1).args.request_id,undefined,'receipt query must not replace the original mutation ID');
    assert.equal(model.observation,null,'historical receipt must not resurrect a stale observation');
    assert.equal(calls.filter(c=>c.operation==='android.input.execute').length,1);
    const restored = new Controller(transport,{storage});
    restored.select(target);
    assert.equal(restored.last.request_id,original);
    assert.equal(restored.session,null);
    assert.equal(restored.observation,null);
    restored.select({...target,incarnation:'new-enrollment'});
    assert.equal(restored.last,null,'receipt key must not cross reenrollment');

    const pending = deferred(), stoppedCalls = [];
    const stopped = new Controller(async (operation,args) => {
        stoppedCalls.push({operation,args});
        if(operation==='android.input.execute') return pending.promise;
        if(operation==='android.control.close') return {state:'closed',session_id:args.session_id};
        throw new Error(operation);
    },{makeId:()=>String(++count).padStart(32,'0')});
    stopped.select(target); stopped.session='session'; stopped.observation=observation;
    const executing = stopped.execute({kind:'navigate',action:'home'});
    assert.equal(stopped.busy,true);
    await stopped.close();
    assert.equal(stoppedCalls.at(-1).operation,'android.control.close','stop must work while an input response is pending');
    pending.resolve({state:'system_completed',observation});
    await executing;
    assert.equal(stopped.session,null);
    assert.equal(stopped.observation,null,'a late input response must not reopen the stopped session');

    const statusReply = deferred(), inspectReply = deferred();
    const reads = new Controller(async (operation,args) => {
        if(operation==='android.control.status') return statusReply.promise;
        if(operation==='android.screen.inspect') return inspectReply.promise;
        if(operation==='android.control.close') return {state:'closed',session_id:args.session_id};
        throw new Error(operation);
    },{makeId:()=>String(++count).padStart(32,'0')});
    reads.select(target); reads.session='session';
    const readingStatus=reads.status(), readingScreen=reads.inspect();
    await reads.close();
    statusReply.resolve({active:true,owned:true,session_id:'session',platform:{available:true}});
    inspectReply.resolve(observation);
    await Promise.all([readingStatus,readingScreen]);
    assert.equal(reads.session,null,'a status sampled before stop must not restore the closed session');
    assert.equal(reads.observation,null,'an observation sampled before stop must not restore actionable elements');

    const olderStatus = deferred(), newerStatus = deferred();
    let statusCalls = 0;
    const orderedStatus = new Controller(() => ++statusCalls === 1 ? olderStatus.promise : newerStatus.promise);
    orderedStatus.select(target);
    const firstStatus = orderedStatus.status(), secondStatus = orderedStatus.status();
    newerStatus.resolve({active:false,owned:false,platform:{available:false,reason:'locked'}});
    await secondStatus;
    olderStatus.resolve({active:true,owned:true,session_id:'ended-session',platform:{available:true}});
    await firstStatus;
    assert.equal(orderedStatus.session,null,'an older status reply must not revive a session ended on the phone');
    assert.equal(orderedStatus.platform.reason,'locked');

    const receiptReply = deferred();
    const receipts = new Controller(async operation => {
        if(operation==='android.input.receipt') return receiptReply.promise;
        throw new Error(operation);
    });
    receipts.select(target); receipts.last={request_id:'older-input',state:'unknown'};
    const readingReceipt=receipts.receipt();
    receipts.last={request_id:'newer-input',state:'unknown'};
    receiptReply.resolve({state:'completed',result:{state:'system_completed'}});
    await readingReceipt;
    assert.equal(receipts.last.request_id,'newer-input','late receipt must not replace the current input query key');

    const late = deferred(), persisted = memory();
    const answers = [late.promise, {original_request_id:'input', state:'completed', result:{state:'system_completed'}},
        {status:'error',error:{execution:'not_started',message:'offline'}},
        {original_request_id:'different-input',state:'completed',result:{state:'not_started'}},
        {original_request_id:'input',state:'not_found'}];
    const order = new Controller(async () => answers.shift(), {storage:persisted});
    order.select(target); order.last={request_id:'input',state:'unknown'};
    const obsolete = order.receipt();
    await order.receipt();
    late.resolve({original_request_id:'input',state:'unknown'});
    await obsolete;
    assert.equal(order.last.state, 'system_completed');
    await assert.rejects(order.receipt(), /核对失败/);
    await assert.rejects(order.receipt(), /不符/);
    await order.receipt();
    order.select(target);
    assert.deepEqual(order.last,{request_id:'input',state:'system_completed'});

    let writes=0;
    const typed = new Controller(async () => {writes++;return {state:'system_completed',observation};},
        {makeId:()=>String(++count).padStart(32,'0')});
    typed.select(target); typed.session='session'; typed.observation=observation;
    for (const text of ['a'.repeat(16384), '中'.repeat(5461)+'a', '😀'.repeat(4096)]) {
        await typed.execute({kind:'set_text',node_ref:'node',text});
        const saved = typed.last;
        await assert.rejects(typed.execute({kind:'set_text',node_ref:'node',text:text+'中'}), /16384/);
        assert.equal(typed.last, saved);
    }
    await assert.rejects(typed.execute({kind:'set_text',node_ref:'node',text:'a\0b'}), /空字符/);
    assert.equal(writes, 3);

    const replaced = deferred();
    const stale = new Controller(()=>replaced.promise,{makeId:()=>String(++count).padStart(32,'0')});
    stale.select(target);stale.session='session';stale.observation=observation;
    const staleInput=stale.execute({kind:'tap',x:10,y:20});
    stale.invalidate();
    replaced.resolve({state:'system_completed',observation});
    await assert.rejects(staleInput,/连接已经变化/);
    assert.equal(stale.target,null);assert.equal(stale.session,null);assert.equal(stale.observation,null);
    console.log('Android control: transform, original receipt, stop and connection invalidation passed.');
}
check().catch(error=>{console.error(error);process.exitCode=1;});
