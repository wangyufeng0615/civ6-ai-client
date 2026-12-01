// Ephemeral, version-checked command gate for a single explicitly armed AI player.
// This changes neither the local-player field nor game files. Normal game request
// parsing/processing remains in place. Detaching Frida removes all interceptors.
'use strict';
const modules=Process.enumerateModules().filter(m=>/^GameCore_Base(_Mod)?_FinalRelease\.dll$/i.test(m.name));
if(modules.length!==1)throw new Error('Expected one supported Base GameCore module');
const mod = modules[0];
const base = mod.base;
const threads = new Map();
const getCache = new NativeFunction(base.add(0x88c30),'pointer',[]);
let armed = false;
let target = -1;
const stats = {unit:0,city:0,command_gate_bypasses:0,scoped_identity_reads:0};
for (const [rva,name] of [[0x6a525,'city_make_parameters'],[0x6a52c,'city_parameters_result'],[0x6a551,'city_send'],[0x9b1d3,'unit_trace']]) {
  if(name==='unit_trace')continue;
  Interceptor.attach(base.add(rva),{onEnter(){
    if(threads.has(this.threadId))send({trace:name,al:this.context.rax.toUInt32()&255,
      handler:name==='city_make_parameters'?String(this.context.r10.add(0x88).readPointer().sub(base)):null});
  }});
}
function assertBytes(rva, expected) {
  const actual = Array.from(new Uint8Array(base.add(rva).readByteArray(expected.length)));
  if (JSON.stringify(actual)!==JSON.stringify(expected)) throw new Error('Unsupported GameCore bytes at '+rva.toString(16));
}
assertBytes(0x9b130,[0x48,0x89,0x5c,0x24,0x10]);
assertBytes(0x9b174,[0x0f,0x84,0xb8,0x00,0x00,0x00]);
assertBytes(0x6a480,[0x48,0x89,0x5c,0x24,0x10]);
assertBytes(0x6a4bf,[0x80,0x79,0x20,0x00]);
assertBytes(0x51dff0,[0x8b,0x81,0xf8,0x16,0x00,0x00]);
assertBytes(0x4c36c0,[0x48,0x8b,0x81,0x40,0x02,0x00,0x00]);
function within(p,start,end){return p.compare(base.add(start))>=0&&p.compare(base.add(end))<0;}
for(const item of [
  {kind:'unit',entry:0x9b130,branch:0x9b174,accepted:0x9b17a,wrapperStart:0x54a600,wrapperEnd:0x54a6d1},
  {kind:'city',entry:0x6a480,branch:0x6a4bf,accepted:0x6a4d2,wrapperStart:0x518eb0,wrapperEnd:0x518fe8}
]){
  Interceptor.attach(base.add(item.entry),{
    onEnter(args){
      this.allowed=armed && args[0].readU16()===target && within(this.returnAddress,item.wrapperStart,item.wrapperEnd);
      if(this.allowed){
        threads.set(this.threadId,item.kind);stats[item.kind]++;
        this.flag=getCache().add(0x20).readPointer().add(target*8).readPointer().add(0x20);
        this.original=this.flag.readU8();this.flag.writeU8(1);
      }
    },
    onLeave(){if(this.allowed){this.flag.writeU8(this.original);threads.delete(this.threadId);}}
  });
  Interceptor.attach(base.add(item.branch),{
    onEnter(){
      if(armed && threads.get(this.threadId)===item.kind){
        this.context.rip=base.add(item.accepted);
        stats.command_gate_bypasses++;
      }
    }
  });
}
// Request-origin reads only, on the same request thread. No global player field
// is written and normal UI/game reads outside this call still see the human.
for(const rva of [0x51dff0,0x4c36c0]){
  Interceptor.attach(base.add(rva),{
    onLeave(value){if(armed&&threads.has(this.threadId)){value.replace(target);stats.scoped_identity_reads++;}}
  });
}
rpc.exports={
  arm(player){if(!Number.isInteger(player)||player<0||player>=63)throw new Error('Invalid target');target=player;armed=true;return {module:mod.name,base:String(base),target};},
  disarm(){armed=false;target=-1;threads.clear();return stats;},
  status(){return {armed,target,stats};}
};
