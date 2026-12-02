// Optional, version-pinned pending-response experiment. No player type is changed.
// Only three ordinary ProposeAction statement types have been traced so far.
for(const [rva,hex] of [
  [0x1878e0,'405556415441554883ec384d'],[0x183f60,'4c8b1d399ba000498b03493b'],
  [0x18bf80,'48895c240848897424105748'],[0x184240,'40534883ec204c8b055398a0'],
  [0x2f9680,'4883ec288b91d8000000488b'],[0x1853e0,'4c8b05b986a000498b00493b']
])check(rva,hex);
const pendingDiplomacy=new Map(),diploTypes=new Map();
// Primitive identity strings are compared only while the owning session lives;
// no pointer is retained/dereferenced after its callback or across game frames.
const pendingStatementIdentities=new Map(),answeredStatementIdentities=new Map();
const diplomacyWireThreads=new Set();
const sessionlessPassthroughDepth=new Map();
function enterSessionlessPassthrough(tid){sessionlessPassthroughDepth.set(tid,(sessionlessPassthroughDepth.get(tid)||0)+1);}
function leaveSessionlessPassthrough(tid){const n=(sessionlessPassthroughDepth.get(tid)||0)-1;if(n>0)sessionlessPassthroughDepth.set(tid,n);else sessionlessPassthroughDepth.delete(tid);}
const nativePeerByThread=new Map();
const nativePeerSessions=new Set();
let diploSerial=0;
let diplomacyEpoch=null;
stats.diplomacy={held:0,requests:0,responses:0,pumps:0,identity_reads:0,last_responses:[],statements:[],held_automatic_closes:0};
const INITIAL=0x7e9d1c4a;
stats.diplomacy.context_samples=[];
stats.diplomacy.held_validation_cleanup=0;
stats.diplomacy.answered_rehydrations_ignored=0;
stats.diplomacy.human_offers=0;
stats.diplomacy.human_responses=0;
stats.diplomacy.human_closes=[];
stats.diplomacy.unmanaged_native_passthrough=0;
function sampleDiplomacyContext(stage,thread){
  if(stats.diplomacy.context_samples.length>=32)return;
  stats.diplomacy.context_samples.push({stage,thread,list:String(base.add(0xb8daa0).readPointer()),world:String(base.add(0xb8aa68).readPointer())});
}
function statementData(p){
  return {type_hash:p.add(8).readU32(),subtype_hash:p.add(0xc).readU32(),
    initiator:p.add(0x10).readS32(),from:p.add(0x14).readS32(),to:p.add(0x18).readS32(),
    session_id:p.add(0x1c).readS32(),from_mood:p.add(0x20).readS32(),to_mood:p.add(0x24).readS32(),
    response_hash:p.add(0x34).readU32()};
}
const UNILATERAL_TYPES=new Set(['DENOUNCE']);
function knownStatement(p){return diploTypes.has(p.add(8).readU32());}
function unilateralStatement(p){return UNILATERAL_TYPES.has(diploTypes.get(p.add(8).readU32()));}
const HUMAN_DEAL_DIALOG=0x84e9dc8a;
const HUMAN_DEMAND_DIALOG=0x134ca13e;
let probeHumanDealDialog=false;
const sendHumanDealProbe=new NativeFunction(base.add(0x58bfb0),'int',['int','int','int','int','pointer'],{traps:'all'});
Interceptor.attach(base.add(0x188c20),{
  onEnter(args){
    if(!armed||args[1].isNull())return;
    const s=statementData(args[1]);
    if(controlled(s.from)||controlled(s.to)){
      stats.diplomacy.statements.push(s);
      if(stats.diplomacy.statements.length>64)stats.diplomacy.statements.shift();
    }
  }
});
function recordPending(p){
  const s=statementData(p);
  if(s.session_id<0||!(controlled(s.to)||(controlled(s.from)&&s.to===human))||s.response_hash!==INITIAL||!diploTypes.has(s.type_hash)||UNILATERAL_TYPES.has(diploTypes.get(s.type_hash)))return;
  const key=s.session_id+':'+s.to,prior=pendingDiplomacy.get(key);
  const identity=p.toString();
  if(answeredStatementIdentities.get(s.session_id)?.has(identity)){stats.diplomacy.answered_rehydrations_ignored++;return;}
  s.type=diploTypes.get(s.type_hash);
  if(prior&&prior.type_hash===s.type_hash&&prior.from===s.from)return;
  s.ticket=diplomacyEpoch+':'+String(++diploSerial);
  s.recipient_human=s.to===human;
  pendingDiplomacy.set(key,s);pendingStatementIdentities.set(key,identity);
  if(s.recipient_human)stats.diplomacy.human_offers++;else stats.diplomacy.held++;
  send({event:'external_diplomacy_pending',proposal:s});
}
const proposeAddress=base.add(0x18bf80);
const proposeOriginal=new NativeFunction(proposeAddress,'void',['pointer','pointer']);
const closeDiplomacySession=new NativeFunction(base.add(0x184240),'bool',['int']);
check(0x187ed0,'4885c97408095118e963feff');
check(0x189630,'48895c240848897424105748');
check(0x181760,'48895c240848896c24104889');
check(0x18a4d0,'4889742410574883ec208179');
check(0x18c6b0,'48895c24185556574883ec30');
const executeAcceptedDiplomacyAction=new NativeFunction(base.add(0x187ed0),'bool',['pointer','int'],{traps:'all'});
const publishDiplomacyStatement=new NativeFunction(base.add(0x189630),'void',['pointer','pointer'],{traps:'all'});
const promiseHashForWarning=new NativeFunction(base.add(0x18c660),'uint',['uint']);
const makePromiseAction=new NativeFunction(base.add(0x182f40),'pointer',['int','int','uint','int','bool']);
const actionFactories={
  DIPLOMATIC_DELEGATION:new NativeFunction(base.add(0x181c80),'pointer',['int','int','bool']),
  RESIDENT_EMBASSY:new NativeFunction(base.add(0x182420),'pointer',['int','int','bool']),
  DECLARE_FRIEND:new NativeFunction(base.add(0x182700),'pointer',['int','int','bool','bool']),
  RENEW_ALLIANCE:new NativeFunction(base.add(0x181760),'pointer',['int','int','bool'])
};
function ensureProposedAction(statement,s){
  if(!statement.add(0x38).readPointer().isNull())return;
  const other=s.initiator===s.from?s.to:s.from;
  const kind=diploTypes.get(s.type_hash),factory=actionFactories[kind];
  // Match each statement's normal FromVariants reconstruction, including the
  // SetFriend accept/permanent-refusal fields. These are protocol choices.
  // Frida 'bool' parameters take numbers; JS true/false threw "expected an integer" (11-27, all civilizations, turn 128).
  const action=kind==='DECLARE_FRIEND'?factory(s.initiator,other,s.response_hash!==0x164480cd?1:0,s.response_hash===0x8fb405fd?1:0):factory(s.initiator,other,1);
  if(action.isNull())throw new Error('Diplomacy action allocation failed');
  statement.add(0x38).writePointer(action);
}
const proposeReplacement=new NativeCallback(function(statement,session){
    if(!armed||!knownStatement(statement)||unilateralStatement(statement)){proposeOriginal(statement,session);return;}
    const s=statementData(statement);
    if(s.session_id<0){
      stats.diplomacy.unmanaged_native_passthrough++;
      send({event:'native_diplomacy_sessionless_passthrough',path:'propose',statement:s});
      enterSessionlessPassthrough(this.threadId);
      try{proposeOriginal(statement,session);}finally{leaveSessionlessPassthrough(this.threadId);}
      return;
    }
    if(s.response_hash===INITIAL&&controlled(s.to)){
      // Session::Process already owns this as a pending statement. The manual
      // branch has no simulation effect or UI event for a nonlocal AI recipient.
      recordPending(statement);return;
    }
    if(s.response_hash===INITIAL&&nativePeerSessions.delete(s.session_id)){
      ensureProposedAction(statement,s);
    }
    if(s.response_hash===INITIAL&&controlled(s.from)&&s.to===human)recordPending(statement);
    const humanReply=s.from===human&&pendingDiplomacy.has(s.session_id+':'+s.from);
    if((controlled(s.from)||humanReply)&&s.from!==s.initiator){
      const rawProposal=pendingDiplomacy.get(s.session_id+':'+s.from);
      const proposal=rawProposal&&rawProposal.type_hash===s.type_hash?rawProposal:null;
      if(!proposal){
        if(!humanReply&&!controlled(s.initiator)&&s.initiator!==human){
          stats.diplomacy.unmanaged_native_passthrough++;
          send({event:'native_diplomacy_unmanaged_passthrough',path:'propose',statement:s});
          proposeOriginal(statement,session);return;
        }
        throw new Error('Diplomacy response lost its proposal ticket: '+JSON.stringify(s));
      }
      s.proposal_ticket=proposal.ticket;
      s.type=diploTypes.get(s.type_hash);
      s.response=s.response_hash===0x7332f7d6?'POSITIVE':(s.response_hash===0x164480cd?'NEGATIVE':(s.response_hash===0x8fb405fd?'REJECTED_PERMANENT':null));
      const initialIdentity=pendingStatementIdentities.get(s.session_id+':'+s.from);
      if(!initialIdentity)throw new Error('Missing initial diplomacy statement identity');
      if(!answeredStatementIdentities.has(s.session_id))answeredStatementIdentities.set(s.session_id,new Set());
      answeredStatementIdentities.get(s.session_id).add(initialIdentity);
      pendingStatementIdentities.delete(s.session_id+':'+s.from);
      pendingDiplomacy.delete(s.session_id+':'+s.from);
      stats.diplomacy.last_responses.push(s);
      if(stats.diplomacy.last_responses.length>32)stats.diplomacy.last_responses.shift();
      send({event:'external_diplomacy_response_processed',response:s});
      if(humanReply&&controlled(proposal.from)){
        if(!s.response)throw new Error('Unsupported human diplomacy selection');
        ensureProposedAction(statement,s);
        // Preserve the real human UI dispatch. Never grant/model-select a
        // response for the human player, and never substitute their identity.
        proposeOriginal(statement,session);
        s.human_response=true;s.processed_normally=true;
        stats.diplomacy.human_responses++;
        send({event:'external_diplomacy_human_response_processed',response:s});
        return;
      }
      if(proposal.from===human&&s.to===human&&s.initiator===human){
        if(!s.response)throw new Error('Unsupported human-facing diplomacy response');
        if(s.response==='POSITIVE'){
          ensureProposedAction(statement,s);
          // Same accepted-action path and ownership transfer as native AI's
          // initial ProcessAction branch. The external model already chose it.
          if(!executeAcceptedDiplomacyAction(statement.add(0x38).readPointer(),1))throw new Error('Accepted human diplomacy action was rejected');
          statement.add(0x38).writePointer(ptr(0));
        }
        s.subtype_hash=s.response==='POSITIVE'?0x988a4fb4:0x6dce22fe;
        statement.add(0xc).writeU32(s.subtype_hash);
        // The normal base statement emits the result to the real human player.
        // Its UI remains open for the human to dismiss, just like native AI.
        publishDiplomacyStatement(statement,session);
        s.published_to_human=true;
        send({event:'external_diplomacy_human_reply_published',response:s});
        return;
      }
      if(s.response_hash===0x164480cd){
        // Declining a proposal applies no proposed action. The model chose this
        // response; close the normal session, without a native AI evaluation.
        closeDiplomacySession(s.session_id);return;
      }
      if(s.response_hash===0x7332f7d6&&statement.add(0x38).readPointer().isNull()){
        // Direct queue transport skips network deserialization. Recreate the
        // normal action exactly as each statement's FromVariants does.
        ensureProposedAction(statement,s);
      }
    }
    proposeOriginal(statement,session);
},'void',['pointer','pointer']);
callbacks.push(proposeReplacement);Interceptor.replace(proposeAddress,proposeReplacement);
const warningAddress=base.add(0x18c6b0);
const warningOriginal=new NativeFunction(warningAddress,'void',['pointer','pointer']);
const warningReplacement=new NativeCallback(function(statement,session){
    if(!armed||!knownStatement(statement)||unilateralStatement(statement)){warningOriginal(statement,session);return;}
    const s=statementData(statement);
    if(s.session_id<0){
      stats.diplomacy.unmanaged_native_passthrough++;
      send({event:'native_diplomacy_sessionless_passthrough',path:'warning',statement:s});
      enterSessionlessPassthrough(this.threadId);
      try{warningOriginal(statement,session);}finally{leaveSessionlessPassthrough(this.threadId);}
      return;
    }
    if(s.response_hash===INITIAL&&controlled(s.to)){
      recordPending(statement);return;
    }
    if(s.response_hash===INITIAL&&controlled(s.from)&&s.to===human)recordPending(statement);
    const humanReply=s.from===human&&pendingDiplomacy.has(s.session_id+':'+s.from);
    if((controlled(s.from)||humanReply)&&s.from!==s.initiator){
      const rawProposal=pendingDiplomacy.get(s.session_id+':'+s.from);
      const proposal=rawProposal&&rawProposal.type_hash===s.type_hash?rawProposal:null;
      if(!proposal){
        if(!humanReply&&!controlled(s.initiator)&&s.initiator!==human){
          stats.diplomacy.unmanaged_native_passthrough++;
          send({event:'native_diplomacy_unmanaged_passthrough',path:'warning',statement:s});
          warningOriginal(statement,session);return;
        }
        throw new Error('Warning diplomacy response lost its proposal ticket: '+JSON.stringify(s));
      }
      s.proposal_ticket=proposal.ticket;
      s.type=diploTypes.get(s.type_hash);
      s.response=s.response_hash===0x7332f7d6?'POSITIVE':(s.response_hash===0x164480cd?'NEGATIVE':null);
      const initialIdentity=pendingStatementIdentities.get(s.session_id+':'+s.from);
      if(!initialIdentity)throw new Error('Missing initial warning statement identity');
      if(!answeredStatementIdentities.has(s.session_id))answeredStatementIdentities.set(s.session_id,new Set());
      answeredStatementIdentities.get(s.session_id).add(initialIdentity);
      pendingStatementIdentities.delete(s.session_id+':'+s.from);
      pendingDiplomacy.delete(s.session_id+':'+s.from);
      stats.diplomacy.last_responses.push(s);
      if(stats.diplomacy.last_responses.length>32)stats.diplomacy.last_responses.shift();
      send({event:'external_diplomacy_response_processed',response:s});
      if(humanReply&&controlled(proposal.from)){
        if(!s.response)throw new Error('Unsupported human warning diplomacy selection');
        warningOriginal(statement,session);
        s.human_response=true;s.processed_normally=true;
        stats.diplomacy.human_responses++;
        send({event:'external_diplomacy_human_response_processed',response:s});
        return;
      }
      if(proposal.from===human&&s.to===human&&s.initiator===human){
        if(!s.response)throw new Error('Unsupported human-facing warning diplomacy response');
        const promiseHash=promiseHashForWarning(s.type_hash);
        const turn=world.add(0xc0).readS32();
        const action=makePromiseAction(s.to,s.from,promiseHash,turn,s.response_hash===0x164480cd?1:0);
        if(action.isNull())throw new Error('Promise diplomacy action allocation failed');
        if(!executeAcceptedDiplomacyAction(action,1))throw new Error('Accepted human promise diplomacy action was rejected');
        s.subtype_hash=s.response==='POSITIVE'?0x988a4fb4:0x6dce22fe;
        statement.add(0xc).writeU32(s.subtype_hash);
        publishDiplomacyStatement(statement,session);
        s.published_to_human=true;
        send({event:'external_diplomacy_human_reply_published',response:s});
        return;
      }
    }
    warningOriginal(statement,session);
},'void',['pointer','pointer']);
callbacks.push(warningReplacement);Interceptor.replace(warningAddress,warningReplacement);
// Choose the game's manual pending-response branch at this exact decision site.
const siteDiploPending=base.add(0x18bfbb);
Interceptor.attach(base.add(0x2f9680),{
  onEnter(args){
    if(!armed){this.externalPending=false;return;}
    this.externalPending=this.returnAddress.equals(siteDiploPending)&&
      !(sessionlessPassthroughDepth.size&&sessionlessPassthroughDepth.has(this.threadId))&&
      controlled(args[0].add(0xd8).readS32())&&knownStatement(this.context.rdi)&&!unilateralStatement(this.context.rdi);
  },
  onLeave(value){if(this.externalPending)value.replace(0);}
});
const manualHumanRvas=[0x18c04a,0x18c11b,0x181a3c,0x181a84,0x181ea5,0x181ee6,0x182585,0x1825c6,0x182a9c,0x182af0,0x18c9a0];
const manualHumanSites=new Set(manualHumanRvas);
const manualMin=base.add(Math.min(...manualHumanRvas)),manualMax=base.add(Math.max(...manualHumanRvas));
const siteProposeA=base.add(0x18c04a),siteProposeB=base.add(0x18c11b);
const humanAddress=base.add(0x2f9820),humanOriginal=new NativeFunction(humanAddress,'bool',['pointer']);
const manualHumanReplacement=new NativeCallback(function(player){
  if(!armed||player.isNull())return humanOriginal(player);
  const id=player.add(0xd8).readS32();
  if(!players.has(id))return humanOriginal(player);
  const ret=this.returnAddress;
  if(ret.compare(manualMin)<0||ret.compare(manualMax)>0)return humanOriginal(player);
  if(sessionlessPassthroughDepth.size&&sessionlessPassthroughDepth.has(this.threadId))return humanOriginal(player);
  if(!manualHumanSites.has(ret.sub(base).toUInt32()))return humanOriginal(player);
  if(!controlled(id))return humanOriginal(player);
  if((ret.equals(siteProposeA)||ret.equals(siteProposeB))&&unilateralStatement(this.context.rdi))
    return humanOriginal(player);
  if(ret.equals(siteProposeB)&&knownStatement(this.context.rdi)){
    const s=statementData(this.context.rdi);
    if(controlled(s.initiator)&&s.from===s.initiator&&s.to===human)return humanOriginal(player);
  }
  return 1;
},'bool',['pointer']);
callbacks.push(manualHumanReplacement);Interceptor.replace(humanAddress,manualHumanReplacement);
// The normal positive reply dispatch checks its respondent against local origin.
// Substitute only that one synchronous check, never the view or global player ID.
const siteReplyA=base.add(0x18c064),siteReplyB=base.add(0x18a4fa);
const replyLocalAddress=base.add(0x63d180),replyLocalOriginal=new NativeFunction(replyLocalAddress,'int',['pointer']);
const replyLocalReplacement=new NativeCallback(function(game){
    if(requests.size&&requests.has(this.threadId)){stats.identity_reads++;return requests.get(this.threadId);}
    if(armed){
      const ret=this.returnAddress;
      if(ret.equals(siteReplyA)&&knownStatement(this.context.rdi)){
        const id=this.context.rdi.add(0x14).readS32();
        if(controlled(id)){stats.diplomacy.identity_reads++;return id;}
      }
      if(ret.equals(siteReplyB)&&knownStatement(this.context.rdi)){
        const id=this.context.rdi.add(0x10).readS32();
        if(controlled(id)){stats.diplomacy.identity_reads++;return id;}
      }
    }
    return replyLocalOriginal(game);
},'int',['pointer']);
callbacks.push(replyLocalReplacement);Interceptor.replace(replyLocalAddress,replyLocalReplacement);
// The engine closes AI-AI sessions through HandleCloseSession on turn changes.
// Preserve only a live external proposal; an issued/processed model response
// removes its pending ticket first and permits the ordinary close. Human close
// requests, eliminated players and world teardown retain normal cleanup.
check(0x185b20,'405356574883ec308bfa8bf1');
const handleCloseAddress=base.add(0x185b20),handleCloseOriginal=new NativeFunction(handleCloseAddress,'bool',['int','int'],{traps:'all'});
const playerAlive=new NativeFunction(base.add(0x2f9860),'bool',['pointer']);
const handleCloseReplacement=new NativeCallback(function(id,from){
  const waiting=Array.from(pendingDiplomacy.values()).filter(s=>s.session_id===id);
  const pending=waiting[0];
  if(pending)send({event:'external_diplomacy_close_attempt',id,from,caller:String(this.returnAddress.sub(base))});
  if(pending&&controlled(pending.from)&&(controlled(pending.to)||pending.to===human)&&from!==human&&playerAlive(getPlayer(pending.from))&&playerAlive(getPlayer(pending.to))){
    stats.diplomacy.held_automatic_closes++;
    if(stats.diplomacy.held_automatic_closes<=8)send({event:'external_diplomacy_automatic_close_held',id,from,caller:String(this.returnAddress.sub(base))});
    return 0;
  }
  let result;
  if(from===human)humanSessionCloseContexts.add(id);
  try{result=handleCloseOriginal(id,from);}
  finally{if(from===human)humanSessionCloseContexts.delete(id);}
  if(result&&from===human&&dealHumanCloseListener)dealHumanCloseListener(id);
  if(result&&from===human)for(const s of waiting)if(s.to===human&&controlled(s.from)){
    const closed={proposal_ticket:s.ticket,session_id:id,from:human,to:s.from,type:s.type,response:'CLOSED_WITHOUT_RESPONSE'};
    stats.diplomacy.human_closes.push(closed);if(stats.diplomacy.human_closes.length>32)stats.diplomacy.human_closes.shift();
    send({event:'external_diplomacy_human_closed_offer',close:closed});
  }
  if(result)for(const [key,s] of pendingDiplomacy)if(s.session_id===id){pendingDiplomacy.delete(key);pendingStatementIdentities.delete(key);}
  return result;
},'bool',['int','int']);
callbacks.push(handleCloseReplacement);Interceptor.replace(handleCloseAddress,handleCloseReplacement);
// ValidatePending deletes a nonlocal session once its send/execute queues empty,
// without checking the response-waiting list. Report the actual external wait
// only at that cleanup query; ordinary game legality/pending queries are intact.
check(0x188b50,'4183f8027520488b4128488d5128');
const pendingStatementAddress=base.add(0x188b50),pendingStatementOriginal=new NativeFunction(pendingStatementAddress,'bool',['pointer','int','int']);
const pendingStatementReplacement=new NativeCallback(function(session,player,direction){
  if(this.returnAddress.equals(base.add(0x1883c9))&&direction===2){
    const id=session.add(8).readS32();
    const pending=Array.from(pendingDiplomacy.values()).find(s=>s.session_id===id&&s.from===player);
    if(pending&&controlled(pending.from)&&(controlled(pending.to)||pending.to===human)&&playerAlive(getPlayer(pending.from))&&playerAlive(getPlayer(pending.to))){
      stats.diplomacy.held_validation_cleanup++;
      if(stats.diplomacy.held_validation_cleanup<=8)send({event:'external_diplomacy_validation_cleanup_held',id,player});
      return 1;
    }
  }
  return pendingStatementOriginal(session,player,direction);
},'bool',['pointer','int','int']);
callbacks.push(pendingStatementReplacement);Interceptor.replace(pendingStatementAddress,pendingStatementReplacement);
for(const [rva,name] of [[0x183e20,'AbandonSession'],[0x1840a0,'CloseAllOpenSessions'],[0x188660,'SessionDestructor']])Interceptor.attach(base.add(rva),{
  onEnter(args){
    if(!armed)return;
    const id=name==='CloseAllOpenSessions'?null:(name==='SessionDestructor'?args[0].add(8).readS32():args[0].toInt32());
    if(pendingDiplomacy.size)send({event:'external_diplomacy_lifetime_audit',path:name,id,caller:String(this.returnAddress.sub(base)),backtrace:Thread.backtrace(this.context,Backtracer.ACCURATE).slice(0,10).map(a=>String(a.sub(base)))});
    if(name==='SessionDestructor'){
      answeredStatementIdentities.delete(id);
      nativePeerSessions.delete(id);
      for(const [key,s] of pendingDiplomacy)if(s.session_id===id){pendingDiplomacy.delete(key);pendingStatementIdentities.delete(key);send({event:'external_diplomacy_pending_destroyed',proposal:s});}
    }
  }
});
// Hydrate already pending proposals only during the normal Lua session-info query.
// No NativeFunction list walks on an RPC thread and no native pointers retained.
check(0x188cb0,'4889742410574883ec20');
const processDiplomacyQueue=new NativeFunction(base.add(0x188cb0),'bool',['pointer'],{traps:'all'});
const findDiplomacySession=new NativeFunction(base.add(0x1853e0),'pointer',['int']);
check(0x1887a0,'48895c2408574881eca0000000');
check(0x1889b0,'4885d27458574883ec30');
const addToDiplomacyQueue=new NativeFunction(base.add(0x1889b0),'void',['pointer','pointer']);
const addStatementAddress=base.add(0x1887a0);
const addStatementOriginal=new NativeFunction(addStatementAddress,'bool',['pointer','pointer']);
const addStatementReplacement=new NativeCallback(function(session,statement){
  if(armed&&diplomacyWireThreads.has(this.threadId)){
    const from=statement.add(0x14).readS32(),to=statement.add(0x18).readS32();
    const peer=nativePeerByThread.get(this.threadId);
    const nativeDelegation=peer&&from===peer.actor&&to===peer.target&&statement.add(8).readU32()===peer.operation;
    if(controlled(from)&&(controlled(to)||to===human||nativeDelegation)){
      const sessionId=session.add(8).readS32();
      if(nativeDelegation)nativePeerSessions.add(sessionId);
      statement.add(0x1c).writeS32(sessionId);
      if(statement.add(0x10).readS32()===-1)statement.add(0x10).writeS32(session.readS32());
      addToDiplomacyQueue(session,statement);
      return 1;
    }
  }
  return addStatementOriginal(session,statement);
},'bool',['pointer','pointer']);
callbacks.push(addStatementReplacement);Interceptor.replace(addStatementAddress,addStatementReplacement);
suppress(0x434db0,'diplomacy_action_result',['pointer','pointer','int','int'],p=>p.add(0x98).readPointer().add(0xd8).readS32());
// Processing needs GameCore's thread-local context; the UI query thread can
// inspect sessions but cannot execute them. Use the ordinary GameCore Lua entry.
check(0x6d6b70,'40534883ec20488bd9488b0d');
const gcTurnAddress=base.add(0x6d6b70),gcTurnOriginal=new NativeFunction(gcTurnAddress,'int',['pointer']);
const gcTurnReplacement=new NativeCallback(function(lua){
    if(grant&&grant.kind==='probe_human_deal_send'){
      const g=grant;
      const session=findDiplomacySession(g.session);
      if(!probeHumanDealDialog||!controlled(g.player)||localPlayer()!==human||
         session.isNull()||![session.readS32(),session.add(4).readS32()].includes(human)||
         ![session.readS32(),session.add(4).readS32()].includes(g.player))
         throw new Error('Invalid stock GameCore deal probe scope');
      grant=null;
      const result=sendHumanDealProbe(4,g.player,human,0,ptr(0));
      stats.diplomacy.probe_human_send={from:g.player,to:human,session:g.session,result};
      return gcTurnOriginal(lua);
    }
    if(grant&&['deal_quote_response','human_deal_draft'].includes(grant.kind)){
      if(!dealCorePump)throw new Error('External GameCore deal transport unavailable');
      dealCorePump();return gcTurnOriginal(lua);
    }
    if(!grant||grant.kind!=='diplomacy_pump')return gcTurnOriginal(lua);
    const actor=grant.player,id=grant.entity;
    if(!controlled(actor))throw new Error('Diplomacy context invalidated');
    const session=findDiplomacySession(id);
    if(session.isNull()||![session.readS32(),session.add(4).readS32()].includes(actor))throw new Error('Wrong diplomacy pump actor');
    grant=null;stats.diplomacy.pumps++;
    sampleDiplomacyContext('core_pump',this.threadId);
    diplomacyWireThreads.add(this.threadId);
    try{
      for(let count=0;;count++){
        const current=findDiplomacySession(id);
        if(current.isNull()||current.add(0x40).readPointer().equals(current.add(0x40)))break;
        if(count>=32)throw new Error('Diplomacy message drain bound reached');
        const next=current.add(0x40).readPointer().add(0x10).readPointer();
        const probeDeal=probeHumanDealDialog&&next.add(8).readU32()===HUMAN_DEAL_DIALOG&&
          next.add(0x14).readS32()===actor&&next.add(0x18).readS32()===human&&next.add(0x1c).readS32()===id;
        if(!knownStatement(next)&&!probeDeal)throw new Error('Unsupported queued diplomacy statement');
        processDiplomacyQueue(current);
      }
    }
    catch(error){
      send({event:'diplomacy_pump_native_exception',error:String(error),keys:Object.getOwnPropertyNames(error),
        native_context:error.context?{pc:String(error.context.pc),rcx:String(error.context.rcx),rdx:String(error.context.rdx),rax:String(error.context.rax),rbx:String(error.context.rbx)}:null,
        backtrace:error.context?Thread.backtrace(error.context,Backtracer.ACCURATE).map(a=>String(a.sub(base))):[]});
      throw error;
    }
    finally{diplomacyWireThreads.delete(this.threadId);}
    return gcTurnOriginal(lua);
},'int',['pointer']);
callbacks.push(gcTurnReplacement);Interceptor.replace(gcTurnAddress,gcTurnReplacement);
Interceptor.attach(base.add(0x1853e0),{
  onEnter(){this.hydrate=this.returnAddress.equals(base.add(0x694fca));if(this.hydrate&&pendingDiplomacy.size)sampleDiplomacyContext('ui_session_query',this.threadId);},
  onLeave(returnValue){
    if(!this.hydrate||!armed||returnValue.isNull())return;
    const result=ptr(returnValue.toString());
    const sentinel=result.add(0x10);let node=sentinel.readPointer(),count=0;
    while(!node.equals(sentinel)){
      if(++count>128)throw new Error('Unexpected pending statement list');
      const p=node.add(0x10).readPointer();
      if(!p.isNull())recordPending(p);
      node=node.readPointer();
    }
  }
});
for(const entry of [
  {kind:'diplomacy_request',rva:0x1878e0,wrapper:[0x6951d0,0x695317]},
  {kind:'diplomacy_response',rva:0x183f60,wrapper:[0x694660,0x6947a2]}
]){
  const address=base.add(entry.rva),original=new NativeFunction(address,'bool',['int','int','uint','pointer']);
  const replacement=new NativeCallback(function(a,b,op,params){
    const fromWrapper=within(this.returnAddress,...entry.wrapper);
    const id=entry.kind==='diplomacy_request'?a:b,entity=entry.kind==='diplomacy_request'?b:a;
    let scoped=false;
    if(controlled(id)&&fromWrapper){
      if(!grant||grant.kind!==entry.kind||grant.player!==id||grant.entity!==entity||grant.operation!==(op>>>0)){
        send({event:'ungranted_diplomacy_request',player:id,kind:entry.kind,entity,operation:op});return 0;
      }
      if(entry.kind==='diplomacy_response'){
        const s=pendingDiplomacy.get(entity+':'+id);
        if(!s||s.ticket!==grant.ticket)return 0;
      }
      const nativePeer=grant.nativePeer===true;
      grant=null;
      if(localPlayer()!==human)throw new Error('Human/local changed');
      stats.diplomacy[entry.kind==='diplomacy_request'?'requests':'responses']++;
      sampleDiplomacyContext(entry.kind,this.threadId);
      beginScope(id,this);diplomacyWireThreads.add(this.threadId);scoped=true;
      if(nativePeer)nativePeerByThread.set(this.threadId,{actor:a,target:b,operation:op>>>0});
    }
    try{return original(a,b,op,params);}
    finally{if(scoped){nativePeerByThread.delete(this.threadId);diplomacyWireThreads.delete(this.threadId);endScope(this);}}
  },'bool',['int','int','uint','pointer']);
  callbacks.push(replacement);Interceptor.replace(address,replacement);
}
rpc.exports.configurediplomacy=function(hashes,epoch){
  if(diploTypes.size)throw new Error('Diplomacy already configured');
  if(typeof epoch!=='string'||epoch.length<16)throw new Error('Missing diplomacy session nonce');
  diplomacyEpoch=epoch;
  for(const [name,hash] of Object.entries(hashes))diploTypes.set(hash>>>0,name);
};
rpc.exports.pendingdiplomacy=function(){
  if(!armed)return [];
  return Array.from(pendingDiplomacy.values()).map(s=>({...s}));
};
rpc.exports.enablehumandealdialogprobe=function(){
  check(0x58bfb0,'48895c242055564156');
  probeHumanDealDialog=true;
};
rpc.exports.authorizehumandealsendprobe=function(player,session){
  if(!probeHumanDealDialog||!controlled(player)||grant||!Number.isInteger(session))
    throw new Error('Invalid GameCore deal probe grant');
  grant={kind:'probe_human_deal_send',player,session};
};
rpc.exports.authorizediplomacy=function(player,kind,entity,operation,ticket,nativePeer=false){
  if(!controlled(player)||grant)throw new Error('Invalid or outstanding grant');
  if(!['diplomacy_request','diplomacy_response','diplomacy_pump'].includes(kind))throw new Error('Unknown diplomacy request');
  if(kind==='diplomacy_request'&&!diploTypes.has(operation>>>0)&&
      !((probeHumanDealDialog||humanDealDraftEnabled)&&entity===human&&((operation>>>0)===HUMAN_DEAL_DIALOG||(operation>>>0)===HUMAN_DEMAND_DIALOG)))
    throw new Error('Unsupported statement type');
  if(nativePeer&&(kind!=='diplomacy_request'||!diploTypes.has(operation>>>0)||
      !Number.isInteger(entity)||entity<0||entity>=62||controlled(entity)||entity===human)){
    throw new Error('Invalid diplomacy request to native peer');
  }
  if(kind==='diplomacy_response'){
    const s=pendingDiplomacy.get(entity+':'+player);
    if(!s||s.ticket!==ticket)throw new Error('Stale diplomacy proposal');
  }
  grant={player,kind,entity,operation:operation>>>0,ticket,nativePeer};
};
const baseStatus=status;
rpc.exports.status=function(){const s=baseStatus();s.coverage.diplomatic_responses='full_statement_coverage';s.pending_diplomacy=rpc.exports.pendingdiplomacy();return s;};
