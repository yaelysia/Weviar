'use strict';
// Keep completed top-level blocks; retain two trailing containers because an
// incomplete paragraph can become a continuation of the preceding list.
// Reference definitions can affect earlier blocks, so a new definition in
// the tail or a change to a document with references requires a full parse.
function hasReferenceDefinition(text){
 let open=-1;
 for(let i=0;i<text.length;i++){
  const c=text[i];
  if(c==='\n')open=-1;
  else if(c==='['){if(open<0)open=i}
  else if(c===']'){
   if(open>=0&&i-open>1&&text[i+1]===':')return true;
   open=-1;
  }
 }
 return false;
}
class StreamingMarkdown {
 constructor(markdown){this.markdown=markdown;this.reset()}
 reset(){this.text='';this.starts=[];this.blocks=[];this.env={}}
 update(text){
  if(text===this.text)return {retain:this.blocks.length,html:[]};
  if(!text.startsWith(this.text)||this.env.references)this.reset();
  let retain=Math.max(0,this.blocks.length-2),start=this.starts[retain]||0,tail=text.slice(start);
  if(start&&hasReferenceDefinition(tail)){
   this.reset();retain=0;start=0;tail=text;
  }
  let tokens=this.markdown.parse(tail,this.env);
  if(start&&this.env.references){
   this.reset();retain=0;start=0;tail=text;tokens=this.markdown.parse(tail,this.env);
  }
  const starts=[];
  for(let i=0;i<tokens.length;i++)if(tokens[i].level===0&&tokens[i].map&&tokens[i].nesting!==-1)starts.push(i);
  const html=starts.map((begin,index)=>this.markdown.renderer.render(tokens.slice(begin,starts[index+1]??tokens.length),this.markdown.options,this.env));
  const lines=[0];for(const match of tail.matchAll(/\r\n?|\n/g))lines.push(match.index+match[0].length);
  this.starts.length=this.blocks.length=retain;
  for(let i=0;i<starts.length;i++){
   this.starts.push(start+lines[tokens[starts[i]].map[0]]);
   this.blocks.push(html[i]);
  }
  this.text=text;
  return {retain,html};
 }
}
function updateStreamingBody(body,state,text,prepare){
 const update=state.parser.update(text);
 const fragment=document.createDocumentFragment();
 for(const nodes of state.nodes.splice(update.retain))for(const child of nodes)body.removeChild(child);
 for(const html of update.html){
  const template=document.createElement('template');template.innerHTML=html;
  const nodes=Array.from(template.content.childNodes);fragment.append(template.content);state.nodes.push(nodes);
 }
 if(prepare)prepare(fragment);
 body.append(fragment);
}
if(typeof module!=='undefined')module.exports={StreamingMarkdown,hasReferenceDefinition};
