const assert=require('node:assert/strict'),fs=require('node:fs'),vm=require('node:vm');
const MarkdownIt=require('../vendor/markdown-it.min.js');
const {StreamingMarkdown,hasReferenceDefinition}=require('../streaming-markdown.js');
const md=new MarkdownIt({html:false,linkify:false,breaks:true});
const cases=[
 '# 标题\n\n段落🙂\n下一行\n\n- 第一项\n- 第二项\n\n结尾',
 '标题\n===\n\n| 列 | 值 |\n| --- | --- |\n| A | B |\n\n```python\nprint("中文")\n```\n\n结束\n',
 '[引用][ref]\n\n中间段落\n\n[ref]: https://example.com "标题"\n\n新的段落\n',
 '> 引用\n>\n> - 子列表\n> - 子列表二\n\n---\n\n1. 列表\n\n   续行\n\n2. 另一项\n',
 '先行\r\n\r\n正文\r\n\r\n~~~js\r\n代码\r\n~~~\r\n',
 '- a\n- b\n\n  b 的段落\n\n末尾\n',
 '[foo]: /first\n\n引用 [foo]\n\n[foo]: /second\n\n最后\n',
 '[引用][ref]\r\r第一段\r\r第二段\r\r[ref]: /cr\r',
 '[引用][ref]\n\n保留一\n\n保留二\n\n保留三\n\n[ref]: /late\n',
 '[ref\u2028label]: /unicode\n\n结尾\u2029下一行',
 '[ref\ud800label]: /surrogate\n\n结尾🙂'
];
// Preserve the old predicate's raw UTF-16 and LF-only boundaries. In
// particular, merely checking for "]:" does not avoid the cross-line case.
for(const [text,expected] of [
 ['[]:',false],['[[]:',true],['[\r]:',true],['[\u2028]:',true],['[\u2029]:',true],
 ['[\ud800]:',true],['[🙂]:',true],['[x\r\n]:',false],['[x]no[y]:',true],
 ['['.repeat(65536),false],['['.repeat(65536)+'\n]:',false]
])assert.equal(hasReferenceDefinition(text),expected);
let frames=0;
for(const text of cases)for(const size of [1,3,11,41]){
 const stream=new StreamingMarkdown(md);
 for(let n=1;n<=text.length;n+=size){const part=text.slice(0,n);stream.update(part);assert.equal(stream.blocks.join(''),md.render(part),'Streaming HTML at '+n+' in '+JSON.stringify(text));frames++}
 stream.update(text);assert.equal(stream.blocks.join(''),md.render(text));
 stream.update('完全重写\n\n**新内容**');assert.equal(stream.blocks.join(''),md.render('完全重写\n\n**新内容**'));
}
const stream=new StreamingMarkdown(md);stream.update('第一段\n\n第二段\n\n第三段');const first=stream.blocks[0];const update=stream.update('第一段\n\n第二段\n\n第三段新增');assert.equal(update.retain,1);assert.equal(stream.blocks[0],first);
assert.deepEqual(stream.update(stream.text),{retain:3,html:[]},'An unchanged delivery must not replace any DOM nodes');
const codePrefix='`[example]: literal`\n\n[链接][id]\n\n正文\n\n末尾';
stream.update(codePrefix);
assert.equal(stream.update(codePrefix+'追加').retain,2,'A literal in a completed block should not trigger a full parse');
stream.update(codePrefix+'追加\n\n[id]: /late');
assert.equal(stream.blocks.join(''),md.render(stream.text),'A late definition must still update retained links');

// An open top-level fence only needs one parse until the actual closing marker.
for(const marker of ['~~~', '\x60\x60\x60']){
 const parser=new MarkdownIt({html:false}),original=parser.parse.bind(parser);
 let bytes=0;
 parser.parse=(text,env)=>{bytes+=text.length;return original(text,env)};
 const code=new StreamingMarkdown(parser);
 let text='[link][ref]\n\n[ref]: /initial\n\n'+marker+'js\n';
 for(let i=0;i<128;i++){
  text+='x'.repeat(506)+'<tag>\n';
  code.update(text);
 }
 assert.ok(bytes<text.length);
 assert.equal(code.blocks.join(''),md.render(text));
 for(const chunk of ['  '+marker[0],marker.slice(1),'\n\nend\n']){
  text+=chunk;code.update(text);assert.equal(code.blocks.join(''),md.render(text));
 }
}
// Exercise the real dispatcher: token-only pushes must not touch unrelated UI.
const page=fs.readFileSync('dashboard.html','utf8'),calls=[];
const state={current:{state:{},messages:[]},document:{hidden:false},painting:false,repaint:false,
 mergeSessionHistory:()=>calls.push('history'),renderSummary:()=>calls.push('summary'),renderQuota:()=>calls.push('quota'),renderEvidence:()=>calls.push('evidence'),
 renderNative:()=>calls.push('native'),renderCodexQuestions:()=>calls.push('codex'),renderMessageMode:()=>calls.push('mode'),renderChat:async()=>calls.push('chat'),renderSessionUI:()=>calls.push('session'),renderTokenUsage:()=>calls.push('usage'),renderCaches:()=>calls.push('cache')};
vm.createContext(state);vm.runInContext(page.slice(page.indexOf('let paintRegions='),page.indexOf('\nfunction acceptRealtime(')),state);
(async()=>{
 await state.paintProject(['partial']);assert.deepEqual(calls,['chat']);calls.length=0;
 await state.paintProject(['quota']);assert.deepEqual(calls,['quota','session']);calls.length=0;
 await state.paintProject(['usage_ledger']);assert.deepEqual(calls,['usage']);calls.length=0;
 await state.paintProject(['cache_management']);assert.deepEqual(calls,['cache']);calls.length=0;
 await state.paintProject(['codex_questions']);assert.deepEqual(calls,['codex']);calls.length=0;
 await state.paintProject();assert.ok(calls.includes('evidence')&&calls.includes('native'));
 console.log('PERFORMANCE_STREAMING_MARKDOWN_'+frames+'_FRAMES_AND_REGION_DISPATCH_OK');
})().catch(error=>{console.error(error);process.exitCode=1});
