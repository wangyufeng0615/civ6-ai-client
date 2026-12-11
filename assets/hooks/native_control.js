// Experimental Windows XP2 backend. No local-player/observer field is written.
// Only arm()'s explicitly nonhuman players are held; human requests are passed on.
'use strict';
const mod=Process.getModuleByName('GameCore_XP2_FinalRelease.dll');
const base=mod.base;
const executable=Process.getModuleByName('CivilizationVI.exe');
const players=new Map(), requests=new Map();
let armed=false, human=-1, grant=null, world=null, invalidated=null;
// One-shot batch grants for a single wave dispatch: each entry authorizes exactly one matching request.
let grants=[];
const nativeFallbackTurns=new Map();
let dealHumanCloseListener=null;
let dealCorePump=null;
let humanDealDraftEnabled=false;
const humanSessionCloseContexts=new Set();
const stats={suppressed:{},held:0,requests:0,identity_reads:0,native_diplomacy:{}};
const diplomacyLogged=new Set();
const callbacks=[];
function check(rva,hex){
  const bytes=Array.from(new Uint8Array(base.add(rva).readByteArray(hex.length/2))).map(x=>x.toString(16).padStart(2,'0')).join('');
  if(bytes!==hex)throw new Error('Unsupported XP2 code at '+rva.toString(16)+': '+bytes);
}
for(const [rva,hex] of [
  [0x4005b0,'40535741554883ec30'],[0x401050,'40574883ec70488bf9'],
  [0x4012f0,'48895c2420555657'],[0x4015d0,'48895c2420555657'],
  [0x5c4a0,'405541574881ecb8020000'],[0x5de40,'488bc4885010'],
  [0x77720,'48895c2410'],[0xd1e90,'48895c2410'],
  [0xd1a30,'48895c2410'],[0x77600,'48895c2410'],
  [0xb3840,'48895c2408574881ec90'],[0xb39f0,'4881ec98000000488b01'],
  [0x696cc0,'8b81f8160000c3'],[0x63d180,'488b8140020000'],
  [0x2f9820,'4883ec28'],[0x44f00,'']
  ,[0x402c50,'83b908010000ff0f94c0c3']
  ,[0x63e160,'40534883ec2080b9a402000000'],[0x63dea0,'40534883ec2080b9a402000000']
  ,[0x99160,'48895c24084889742410']
  ,[0x591510,'48895c24084889742410']
  ,[0x4fa9a0,'40555357488d6c24b94881ec'],[0x418860,'405541544157488d6c24b948']
  ,[0x4182b0,'4053574881ecd8000000488b']
])if(hex)check(rva,hex);
const getPlayer=new NativeFunction(base.add(0x44f00),'pointer',['int']);
const isHuman=new NativeFunction(base.add(0x2f9820),'bool',['pointer']);
const getCache=new NativeFunction(base.add(0xbf4d0),'pointer',[]);
const getLocal=new NativeFunction(base.add(0x63d180),'int',['pointer']);
const wake=new NativeFunction(base.add(0x4afb0),'void',['uint8']);
const worldPtrAddr=base.add(0xb8aa68);
function localPlayer(){return getLocal(worldPtrAddr.readPointer());}
function owner(manager){return manager.add(0x90).readPointer().add(0xd8).readS32();}
function invalidate(reason){
  if(!armed)return;
  armed=false;grant=null;grants=[];nativeFallbackTurns.clear();invalidated=reason;
  for(const s of players.values()){s.native_pass=false;s.suppressed_activate=false;}
  roGuardActive=false;roLuaStates.clear();
  if(typeof resetCongressState==='function')resetCongressState();
  send({event:'context_invalidated',reason});
}
function controlled(id){
  if(armed&&!worldPtrAddr.readPointer().equals(world))invalidate('Game instance replaced');
  return armed&&players.has(id)&&!players.get(id).native_pass;
}
// Invalidate before any old world or cache data is destroyed. A new save can
// reuse the same player IDs and even the same memory addresses.
for(const rva of [0x63e160,0x63dea0,0x99160])Interceptor.attach(base.add(rva),{
  onEnter(){invalidate('World/cache teardown at '+rva.toString(16));}
});
// Audit event-driven diplomatic AI separately. Suppressing the turn manager
// does not prove these independently called response/evaluation paths are held.
for(const [rva,name] of [[0x434a70,'ProcessAction'],[0x434ed0,'ProcessDeal']])Interceptor.attach(base.add(rva),{
  onEnter(args){
    const id=args[0].add(0x98).readPointer().add(0xd8).readS32();
    if(!controlled(id))return;
    const key=id+':'+name;
    stats.native_diplomacy[key]=(stats.native_diplomacy[key]||0)+1;
    if(!diplomacyLogged.has(key)){
      diplomacyLogged.add(key);
      send({event:'native_diplomacy_path_observed',player:id,path:name,
            action:name==='ProcessAction'?args[1].add(8).readU32():args[1].toInt32()});
    }
  }
});
function beginScope(id,context){
  context.flag=getCache().add(0x20).readPointer().add(id*8).readPointer().add(0x20);
  context.oldFlag=context.flag.readU8();context.flag.writeU8(1);
  requests.set(context.threadId,id);context.scoped=true;
}
function endScope(context){
  if(context.scoped){
    if(!invalidated)context.flag.writeU8(context.oldFlag);
    requests.delete(context.threadId);context.scoped=false;
  }
}
function suppress(rva,name,signature,identify,onSuppressed){
  const address=base.add(rva),original=new NativeFunction(address,'void',signature);
  const replacement=new NativeCallback(function(...args){
    const id=identify(args[0]);
    if(controlled(id)){
      stats.suppressed[name]=(stats.suppressed[name]||0)+1;
      if(onSuppressed)onSuppressed(id);
      return;
    }
    original(...args);
  },'void',signature);
  callbacks.push(replacement);Interceptor.replace(address,replacement);
}
// These roots dispatch strategic, city, diplomatic and unit controllers. Keep
// ordinary economy, yields, movement rules and the player's type unchanged.
// begin_turn (0x4005b0) is internally self-balanced on world->turn_mgr+0x108 (+1 on entry, -1 on exit).
suppress(0x4005b0,'begin_turn',['pointer'],owner,null);
// do_turn (0x401050): only suppress when we own this turn (post-arm, not native_pass).
// If arm() raced a pre-arm in-flight turn (generation===0 && !suppressed_activate), pass through
// so vanilla AI subtasks finish and invoke deactivate() to decrement world->turn_mgr+0x108.
const doTurnAddr=base.add(0x401050),doTurnOrig=new NativeFunction(doTurnAddr,'void',['pointer']);
const doTurnRep=new NativeCallback(function(manager){
  const id=owner(manager);
  const s=armed?players.get(id):null;
  if(s&&controlled(id)){
    if(s.generation>0||s.suppressed_activate){
      stats.suppressed.do_turn=(stats.suppressed.do_turn||0)+1;
      if(!s.released)s.do_turn_generation=s.generation;
      return;
    }
    s.native_pass=true;s.released=true;s.activated=true;
    stats.pre_active_native_pass=(stats.pre_active_native_pass||0)+1;
    send({event:'late_pre_active_native_pass',player:id,hook:'do_turn'});
  }
  doTurnOrig(manager);
},'void',['pointer']);
callbacks.push(doTurnRep);Interceptor.replace(doTurnAddr,doTurnRep);
// activate (0x4012f0): increments world->turn_mgr+0x108 via 0x402d90.
// Track exact suppression in s.suppressed_activate so deactivate() enforces a 1:1 balance invariant.
const activateAddr=base.add(0x4012f0),activateOrig=new NativeFunction(activateAddr,'void',['pointer','bool']);
const activateRep=new NativeCallback(function(manager,arg1){
  const id=owner(manager);
  const s=armed?players.get(id):null;
  if(s&&controlled(id)){
    if(s.generation>0){
      stats.suppressed.activate=(stats.suppressed.activate||0)+1;
      s.activated=true;
      s.suppressed_activate=true;
      s.activated_generation=s.generation;
      return;
    }
    s.native_pass=true;s.released=true;s.activated=true;s.suppressed_activate=false;
    stats.pre_active_native_pass=(stats.pre_active_native_pass||0)+1;
    send({event:'late_pre_active_native_pass',player:id,hook:'activate'});
  }else if(s){
    s.activated=true;
    s.suppressed_activate=false;
  }
  activateOrig(manager,arg1);
},'void',['pointer','bool']);
callbacks.push(activateRep);Interceptor.replace(activateAddr,activateRep);
// deactivate (0x4015d0): decrements world->turn_mgr+0x108 via 0x401890 (which safely clamps at 0).
// INVARIANT: suppress deactivate() IF AND ONLY IF we suppressed the matching activate()
// (s.suppressed_activate===true). Every turn where vanilla activate() ran (pre-arm, race, or
// native_pass fallback) MUST run vanilla deactivate() so world->turn_mgr+0x108 never leaks >0.
const deactivateAddr=base.add(0x4015d0),deactivateOrig=new NativeFunction(deactivateAddr,'void',['pointer','bool']);
const deactivateRep=new NativeCallback(function(manager,arg1){
  const id=owner(manager);
  const s=armed?players.get(id):null;
  if(s&&controlled(id)&&s.suppressed_activate){
    stats.suppressed.deactivate=(stats.suppressed.deactivate||0)+1;
    s.activated=false;
    s.suppressed_activate=false;
    return;
  }
  if(s){
    s.activated=false;
    s.suppressed_activate=false;
    if(s.native_pass){
      s.native_pass=false;
      stats.native_pass_deactivated=(stats.native_pass_deactivated||0)+1;
    }
    stats.deactivate_passthrough=(stats.deactivate_passthrough||0)+1;
  }
  deactivateOrig(manager,arg1);
},'void',['pointer','bool']);
callbacks.push(deactivateRep);Interceptor.replace(deactivateAddr,deactivateRep);
// Completion callbacks run independently of the turn controller. Leaving the
// normal research/civic queue empty lets the external model choose its next item.
suppress(0x4fa9a0,'queue_next_tech',['pointer','int'],p=>p.add(0x98).readPointer().add(0xd8).readS32());
suppress(0x418860,'queue_next_civic',['pointer','int'],p=>p.add(0x90).readPointer().add(0xd8).readS32());
suppress(0x4182b0,'purchase_and_slot_policies',['pointer','int'],p=>p.add(0x90).readPointer().add(0xd8).readS32());
// The Prophet/Apostle completes its ordinary game operation before these AI
// callbacks choose a religion or belief. Only the choice callbacks are held.
const holdReligionChoices=typeof civaiHoldReligionChoices!=='undefined'&&civaiHoldReligionChoices;
if(holdReligionChoices){
  check(0x4ee820,'40554156488bec4883ec784c8bf1488b0d33c269');
  check(0x4eebd0,'48894c240841554883ec504c8be9488b89980000');
  const religionOwner=ai=>{
    const p=ai.add(0x98).readPointer();
    return p.isNull()?-1:p.add(0xd8).readS32();
  };
  suppress(0x4ee820,'choose_founded_religion',['pointer'],religionOwner);
  suppress(0x4eebd0,'choose_religion_belief',['pointer'],religionOwner);
}
// The award queue reserves an eligible person before the stock automatic
// recruit. Keep that reservation for the controlled player's explicit choice.
const holdGreatPersonAwards=typeof civaiHoldGreatPersonAwards!=='undefined'&&civaiHoldGreatPersonAwards;
// Persons the controlled player explicitly recruited or patronized (player:person), consumed on award.
const greatPersonAllowed=new Set();
const queueSpan=new NativeFunction(base.add(0x72a920),'pointer',['pointer']);
function dumpQueue(manager,label){
  // Diagnostic only (CIVAI_TRACE_GP=1): the award queue the stock loop at 0x209fd0 walks.
  try{
    const span=queueSpan(manager.add(0xf0));
    const begin=span.readPointer(),end=span.add(8).readPointer();
    const rows=[];
    for(let e=begin;e.compare(end)<0&&rows.length<400;e=e.add(0x18))rows.push([0,4,8,0xc,0x10,0x14].map(o=>e.add(o).readS32()));
    send({event:'great_person_queue',label,rows});
  }catch(error){send({event:'great_person_queue_error',label,error:String(error)});}
}
if(holdGreatPersonAwards){
  check(0x20d950,'40565741564883ec40488bf1448bf2418bc8');
  check(0x20a020,'e82b3900004883c318');
  check(0x20a124,'750d448bc78bd5488bcee81d38000048c7');
  check(0x30dfd0,'e87bf9efffe9b70d0000');
  const address=base.add(0x20d950);
  const original=new NativeFunction(address,'void',['pointer','int','int'],{traps:'all'});
  const automatic=[base.add(0x20a025),base.add(0x20a133)];
  const replacement=new NativeCallback(function(manager,player,person){
    if(controlled(player)){
      const caller=this.returnAddress.sub(base).toString();
      const key=player+':'+person;
      if(greatPersonAllowed.has(key)){
        greatPersonAllowed.delete(key);
        send({event:'great_person_award_allowed',player,person,caller});
        const trace=typeof civaiTraceGreatPersonAward!=='undefined'&&civaiTraceGreatPersonAward;
        if(trace)dumpQueue(manager,'before_allowed_award');
        // The explicit award runs the original inside this replacement. Automatic awards it triggers
        // from the stock loop (0x209fd0) / per-person check (0x20a040) re-entered 0x20d950 without
        // interception (11-18: five extra Great Scientists). Attaching to those two callers only for
        // the duration of this award makes the nested calls reach this replacement and be held.
        const guards=[0x209fd0,0x20a040].map(rva=>Interceptor.attach(base.add(rva),{onEnter(){
          stats.great_person_scans=(stats.great_person_scans||0)+1;
        }}));
        Interceptor.flush();
        try{original(manager,player,person);}
        finally{for(const g of guards)g.detach();Interceptor.flush();}
        if(trace)dumpQueue(manager,'after_allowed_award');
        return;
      }
      // Any award the controlled player did not explicitly request is held, whatever the caller
      // (11-18: three extra Great Scientists were awarded through a caller outside the known two).
      const automaticCaller=automatic.some(c=>c.equals(this.returnAddress));
      const counter=automaticCaller?'auto_recruit_great_person':'unrequested_great_person';
      stats.suppressed[counter]=(stats.suppressed[counter]||0)+1;
      // Drop the held person's reservation for this player (queue entry field +0x10), as if the
      // automatic claim had been passed. A reservation held for many turns coincided with the engine
      // spinning at turn 132 (11-18). Points stay with the player; an explicit recruit needs no reservation.
      let released=false;
      try{
        const span=queueSpan(manager.add(0xf0));
        for(let e=span.readPointer(),end=span.add(8).readPointer();e.compare(end)<0;e=e.add(0x18)){
          if(e.readS32()===person&&e.add(0x10).readS32()===player){e.add(0x10).writeS32(-1);released=true;}
        }
      }catch(error){send({event:'great_person_reservation_error',player,person,error:String(error)});}
      send({event:'external_great_person_waiting',player,person,caller,automatic_caller:automaticCaller,reservation_released:released});
      return;
    }
    original(manager,player,person);
  },'void',['pointer','int','int']);
  callbacks.push(replacement);
  Interceptor.replace(address,replacement);
  if(typeof civaiTraceGreatPersonAward!=='undefined'&&civaiTraceGreatPersonAward){
    // Diagnostic only: calls into the other great-people functions, to find a second award path.
    let traced=0;
    for(const rva of [0x20c350,0x20a160,0x208fd0,0x20e250,0x20cbe0,0x20dec0,0x210000,0x20d430,0x209af0])
      Interceptor.attach(base.add(rva),{onEnter(args){
        if(traced>=1500)return;
        const v=[0,1,2,3].map(i=>args[i].toInt32());
        if(v.slice(1).includes(1)||v.slice(1).some(x=>x>=125&&x<=140)){
          traced++;send({event:'great_person_trace',rva:rva.toString(16),args:v,caller:this.returnAddress.sub(base).toString()});
        }
      }});
  }
}
const doneAddress=base.add(0x402c50),doneOriginal=new NativeFunction(doneAddress,'bool',['pointer']);
const doneReplacement=new NativeCallback(function(manager){
  const id=owner(manager);
  if(!controlled(id))return doneOriginal(manager);
  const s=players.get(id);
  if(s.generation===0&&!s.suppressed_activate)return doneOriginal(manager);
  if(s.released)return 1;
  s.done_generation=s.generation;
  return 0;
},'bool',['pointer']);
callbacks.push(doneReplacement);Interceptor.replace(doneAddress,doneReplacement);
const automationAddress=base.add(0x5c4a0);
const automationOriginal=new NativeFunction(automationAddress,'void',['pointer']);
const automationReplacement=new NativeCallback(function(p){
  const id=p.add(0xd8).readS32();
  if(controlled(id)){
    const s=players.get(id);
    if((s.generation>0||s.suppressed_activate)&&!s.released){stats.held++;return;}
  }
  automationOriginal(p);
},'void',['pointer']);
callbacks.push(automationReplacement);Interceptor.replace(automationAddress,automationReplacement);
Interceptor.attach(base.add(0x5de40),{
  onEnter(args){
    const id=args[0].add(0xd8).readS32();
    if(!armed)return;
    if(id===human){
      const active=(args[1].toInt32()&255)!==0;
      const prior=args[0].add(0x288).readU8()!==0;
      if(!active&&prior){
        if(!worldPtrAddr.readPointer().equals(world)){invalidate('Game instance replaced');return;}
        stats.human_turn_ends=(stats.human_turn_ends||0)+1;
        send({event:'human_turn_ended',player:id,ts:Date.now()});
      }
      return;
    }
    if(!players.has(id))return;
    if(!worldPtrAddr.readPointer().equals(world)){invalidate('Game instance replaced');return;}
    const active=(args[1].toInt32()&255)!==0;
    const prior=args[0].add(0x288).readU8()!==0;
    if(active&&!prior){
      const state=players.get(id);state.generation++;state.released=false;state.suppressed_activate=false;
      const fb=nativeFallbackTurns.get(id)||0;
      if(fb>0){
        if(fb<=1)nativeFallbackTurns.delete(id);else nativeFallbackTurns.set(id,fb-1);
        state.native_pass=true;state.released=true;
        stats.native_fallback_turns=(stats.native_fallback_turns||0)+1;
        send({event:'native_fallback_turn_started',player:id,generation:state.generation});
      }else{
        state.native_pass=false;
        send({event:'external_turn',player:id,generation:state.generation,ai_processing_count:readAiProcessingCount()});
      }
    }
    if(!active&&prior){
      const state=players.get(id);
      const wasFallback=!!state.native_pass;
      // Do NOT clear state.native_pass here: GameCore dispatches PlayerTurnDeactivated ->
      // deactivate() (0x4015d0) AFTER SetTurnActive(false) onEnter(), and vanilla deactivate()
      // must execute to decrement world->turn_mgr+0x108 back to 0. native_pass is cleared inside
      // deactivate() (and always reset on the next SetTurnActive(true) above).
      send({event:'external_turn_deactivated',player:id,released:state.released,native_fallback:wasFallback});
    }
  }
});
function within(address,start,end){return address.compare(base.add(start))>=0&&address.compare(base.add(end))<0;}
for(const item of [
  {kind:'unit_operation',entry:0xd1e90,wrapper:[0x6c3150,0x6c3221]},
  {kind:'production',entry:0x77720,wrapper:[0x691b80,0x691cb8]},
  {kind:'unit_command',entry:0xd1a30,wrapper:[0x6c2e90,0x6c2fe8]},
  {kind:'city_command',entry:0x77600,wrapper:[0x691ad0,0x691b7c]},
  {kind:'set_government',entry:0xb3840,wrapper:[0x6adc50,0x6adcb2],component:true},
  {kind:'set_policies',entry:0xb39f0,wrapper:[0x6adde0,0x6ae340],component:true,operation:0},
  {kind:'player_operation',entry:0x591510,executableReturn:typeof civaiPlayerOperationReturn==='number'?civaiPlayerOperationReturn:0x1b8a4a}
]){
  const playerOperation=item.kind==='player_operation';
  const wrapStart=item.wrapper?base.add(item.wrapper[0]):null;
  const wrapEnd=item.wrapper?base.add(item.wrapper[1]):null;
  const execRet=playerOperation?executable.base.add(item.executableReturn):null;
  Interceptor.attach(base.add(item.entry),{
    onEnter(args){
      if(!armed)return;
      const id=playerOperation?args[1].toInt32():(item.component?args[0].readPointer().readS32():args[0].readU16());
      if(!players.has(id))return;
      const ret=this.returnAddress;
      const fromWrapper=playerOperation?ret.equals(execRet):(ret.compare(wrapStart)>=0&&ret.compare(wrapEnd)<0);
      if(!fromWrapper||!controlled(id))return;
      const entity=(item.component||playerOperation)?id:args[0].add(4).readU32();
      const operation=item.operation===undefined?args[playerOperation?2:1].toUInt32():item.operation;
      const single=grant&&grant.player===id&&grant.kind===item.kind&&grant.entity===entity&&grant.operation===operation;
      const bi=single?-1:grants.findIndex(g=>g.player===id&&g.kind===item.kind&&g.entity===entity&&g.operation===operation);
      if(!single&&bi<0){
        send({event:'ungranted_request',player:id,kind:item.kind,entity,operation});return;
      }
      if(single)grant=null;else grants.splice(bi,1);
      if(localPlayer()!==human)throw new Error('Local player changed; refusing request');
      beginScope(id,this);stats.requests++;
    },
    onLeave(){if(this.scoped)endScope(this);}
  });
}
// Event requests need their origin to match their owner. Substitute this read
// only inside the authorized synchronous request; never write the global ID.
// When diplomacy hooks are active, replyLocalReplacement replaces 0x63d180 directly
// (avoiding stacking attach+replace on the same ultra-hot GetLocalPlayer address).
const localReadRvas=(typeof civaiDiplomacyEnabled!=='undefined'&&civaiDiplomacyEnabled)?[0x696cc0]:[0x696cc0,0x63d180];
for(const rva of localReadRvas)Interceptor.attach(base.add(rva),{
  onLeave(value){if(requests.size&&requests.has(this.threadId)){value.replace(requests.get(this.threadId));stats.identity_reads++;}}
});
// Read-only Crash Airbag (Windows x64 VEH -> HavokScript luaL_error clean unwind).
// Active ONLY while Rust holds the RAII read-only guard during snapshot.observe / snapshot.query.
// Installed after all GameCore addon check() validations complete so Frida does not flush
// earlier GameCore hooks before addon byte-signature checks run.
let roGuardActive=false,roCaughtCount=0,roAirbagInitDone=false,roAirbagInstalled=false;
const roLuaStates=new Map();
let roMsgPtr=null;
stats.readonly_av_caught=[];
function installReadonlyAirbag(){
  if(roAirbagInitDone)return;
  roAirbagInitDone=true;
  const havokMod=Process.findModuleByName('HavokScript_FinalRelease.dll');
  const hksPcallAddr=havokMod?havokMod.findExportByName('?hksi_lua_pcall@@YAHPEAUlua_State@@HHH@Z'):null;
  const hksErrorAddr=havokMod?havokMod.findExportByName('?luaL_error@@YAHPEAUlua_State@@PEBDZZ'):null;
  if(!hksPcallAddr||!hksErrorAddr)return;
  roMsgPtr=Memory.allocUtf8String('CIVAI_NATIVE_AV_CAUGHT');
  const modEnd=base.add(mod.size);
  Interceptor.attach(hksPcallAddr,{
    onEnter(args){
      if(!roGuardActive)return;
      const tid=this.threadId;
      let stk=roLuaStates.get(tid);
      if(!stk){stk=[];roLuaStates.set(tid,stk);}
      stk.push(args[0]);
      this._roTracked=true;
    },
    onLeave(){
      if(!this._roTracked)return;
      const stk=roLuaStates.get(this.threadId);
      if(stk){stk.pop();if(!stk.length)roLuaStates.delete(this.threadId);}
    }
  });
  Process.setExceptionHandler(details=>{
    if(!roGuardActive||details.type!=='access-violation')return false;
    if(roCaughtCount>=8)return false;
    const faultAddr=details.address;
    if(faultAddr.compare(base)<0||faultAddr.compare(modEnd)>=0)return false;
    const stk=roLuaStates.get(details.threadId);
    if(!stk||!stk.length)return false;
    const L=stk[stk.length-1];
    if(!L||L.isNull())return false;
    let errJmp=NULL;
    try{errJmp=L.add(0x90).readPointer();}catch(_){return false;}
    if(errJmp.isNull())return false;
    roCaughtCount++;
    const rva='0x'+faultAddr.sub(base).toString(16);
    const memOp=details.memory?String(details.memory.operation||''):'';
    const memAddr=details.memory?String(details.memory.address||''):'';
    if(stats.readonly_av_caught.length<32)stats.readonly_av_caught.push({rva,op:memOp,addr:memAddr,ts:Date.now()});
    send({event:'readonly_av_caught',rva,op:memOp,addr:memAddr});
    const newRsp=details.context.rsp.sub(8);
    newRsp.writePointer(faultAddr);
    details.context.rsp=newRsp;
    details.context.rcx=L;
    details.context.rdx=roMsgPtr;
    details.context.rip=hksErrorAddr;
    return true;
  });
  roAirbagInstalled=true;
}
function readAiProcessingCount(){
  if(!armed||invalidated||!world||world.isNull())return null;
  try{
    const tm=world.add(0x250).readPointer();
    return (tm&&!tm.isNull())?tm.add(0x108).readS32():null;
  }catch(_){return null;}
}
function status(){return {armed,human,local:invalidated?null:localPlayer(),invalidated,ai_processing_count:readAiProcessingCount(),players:Object.fromEntries(players),grant,grants_left:grants.length,stats,coverage:{turn_ai_roots:true,completion_research_and_civic:true,completion_policy_selection:true,automatic_great_person_recruitment:holdGreatPersonAwards,automatic_religion_selection:holdReligionChoices,diplomatic_responses:'audit_only',readonly_crash_airbag:roAirbagInstalled},module:mod.name,base:String(base)};}
rpc.exports={
  arm(ids,humanId){
    if(armed)throw new Error('Already armed');
    const lp=localPlayer();
    const isObserverSeat=(humanId===1000||humanId===-1);
    if(lp!==humanId||(!isObserverSeat&&!isHuman(getPlayer(humanId))))throw new Error('Human/local mismatch (lp='+lp+',humanId='+humanId+')');
    if(!Array.isArray(ids)||!ids.length||ids.some(id=>!Number.isInteger(id)||id<0||id>=62||id===humanId||isHuman(getPlayer(id))))throw new Error('Refusing human or invalid target');
    human=humanId;world=base.add(0xb8aa68).readPointer();
    nativeFallbackTurns.clear();
    players.clear();
    for(const id of ids){
      const active=getPlayer(id).add(0x288).readU8()!==0;
      // If a controlled AI is already mid-turn when arm() attaches, vanilla activate()
      // has already incremented world->turn_mgr's active AI processing counter (+0x108).
      // Pass through this one in-progress turn via native_pass (with suppressed_activate=false)
      // so vanilla deactivate() runs 0x401890 to decrement +0x108 back to 0.
      players.set(id,{generation:0,released:true,activated:active,suppressed_activate:false,activated_generation:0,do_turn_generation:0,done_generation:0,native_pass:active});
      if(active){
        stats.pre_active_native_pass=(stats.pre_active_native_pass||0)+1;
        send({event:'arm_pre_active_native_pass',player:id});
      }
    }
    armed=true;
    // Post-arm barrier re-check: close any cross-thread window where GameCore flipped TurnActive
    // 0->1 between reading +0x288 above and setting armed=true.
    for(const id of ids){
      const s=players.get(id);
      if(s&&!s.native_pass&&s.generation===0&&!s.suppressed_activate&&getPlayer(id).add(0x288).readU8()!==0){
        s.native_pass=true;s.released=true;s.activated=true;
        stats.pre_active_native_pass=(stats.pre_active_native_pass||0)+1;
        send({event:'arm_pre_active_native_pass',player:id,late_barrier:true});
      }
    }
    installReadonlyAirbag();
    return status();
  },
  authorize(player,kind,entity,operation){
    if(!controlled(player)||grant)throw new Error('Invalid or outstanding grant');
    if(!['unit_operation','production','unit_command','city_command','set_government','set_policies','player_operation'].includes(kind))throw new Error('Unsupported request');
    grant={player,kind,entity,operation:operation>>>0};
  },
  authorizebatch(player,list){
    if(!controlled(player)||grant||grants.length)throw new Error('Invalid or outstanding grant');
    if(!Array.isArray(list)||!list.length||list.length>64)throw new Error('Invalid batch grant');
    const next=[];
    for(const g of list){
      if(!Array.isArray(g)||g.length!==3)throw new Error('Invalid batch grant entry');
      const [kind,entity,operation]=g;
      if(!['unit_operation','production','unit_command','city_command'].includes(kind)||!Number.isInteger(entity)||!Number.isInteger(operation))throw new Error('Unsupported batch request');
      next.push({player,kind,entity,operation:operation>>>0});
    }
    grants=next;
    return grants.length;
  },
  cleargrant(){grant=null;grants=[];if(typeof clearUnbuiltCongressTransfer==='function')clearUnbuiltCongressTransfer();},
  allowgreatperson(player,person){
    if(!controlled(player)||!Number.isInteger(person))throw new Error('Invalid great person allowance');
    greatPersonAllowed.add(player+':'+person);
  },
  release(player,generation){
    if(!controlled(player)||players.get(player).generation!==generation)throw new Error('Wrong turn lease');
    players.get(player).released=true;
    wake(1);
  },
  fallbacknextturn(player,turns){
    if(!armed||!players.has(player)||!Number.isInteger(turns)||turns<1||turns>5)throw new Error('Invalid native fallback request');
    nativeFallbackTurns.set(player,turns);
    return {player,turns};
  },
  setreadonlyguard(enabled){
    installReadonlyAirbag();
    roGuardActive=!!enabled;
    if(!roGuardActive){roLuaStates.clear();}else{roCaughtCount=0;}
    return {active:roGuardActive,ready:roAirbagInstalled};
  },
  status,
  disarm(){armed=false;grant=null;grants=[];nativeFallbackTurns.clear();for(const s of players.values()){s.native_pass=false;s.suppressed_activate=false;}roGuardActive=false;roLuaStates.clear();if(typeof resetCongressState==='function')resetCongressState();try{if(!invalidated)wake(1);}catch(_){}return {armed,grant,invalidated};}
};
