// Opt-in, version-pinned deal response transport. No price/acceptance policy.
for(const [rva,hex] of [[0x434ed0,'44884c24204c89442418'],[0x58b920,'48895c241048896c2418'],[0x58bfb0,'48895c242055564156'],[0x58a2e0,'48895c240848896c2410']])check(rva,hex);
const dealWaits=new Map(),dealReceiveContexts=new Map(),dealInflightResponses=new Map();
const dealQuoteSending=new Map(),dealQuoteOffers=new Map();
const humanDraftSending=new Map();
const nativeDraftsInSend=new Map();
let dealEpoch=null,dealSerial=0,dealExecutionSerial=0,dealDraftEnabled=false;
stats.deals={held:0,sync_rejected:0,requests:[],responses:[],executions:[],unsupported:[],cancellations:[],race_cancellations:[],quote_sends:[],quote_responses:[],quote_commits:[],drafts:[],native_drafts:[],human_drafts:[]};
function dealKey(from,to){return from+':'+to;}
function tradeEvent(event,data){send({event,...data});}
function dealFault(reason){stats.deals.fault=reason;tradeEvent('external_deal_fault',{reason});}
function dealRaceCancelled(reason,data){
  const row={reason,turn:dealTurn(),...(data||{})};
  stats.deals.last_race_cancellation=row;
  stats.deals.race_cancellations.push(row);
  if(stats.deals.race_cancellations.length>32)stats.deals.race_cancellations.shift();
  tradeEvent('external_deal_race_cancelled',row);
}
function clearStaleHumanDealState(reverseKey,staleTicket,reason){
  if(!staleTicket)return;
  const cur=dealWaits.get(reverseKey);
  if(cur&&cur.ticket===staleTicket){dealWaits.delete(reverseKey);cancelDealTicket(cur,reason);}
  const curOffer=dealQuoteOffers.get(reverseKey);
  if(curOffer&&curOffer.proposal&&curOffer.proposal.ticket===staleTicket){
    dealQuoteOffers.delete(reverseKey);cancelDealTicket(curOffer.proposal,reason);
  }
}
function isOneSidedBareInspect(action,from,to,deal){
  if(from!==human||action!==7)return false;
  if(deal.isNull())return true;
  const fromItems=nativeCountItemsFrom(deal,from,to,anyDealItem,-1);
  const toItems=nativeCountItemsFrom(deal,to,from,anyDealItem,-1);
  return fromItems===0||toItems===0;
}
const findPairDealSession=new NativeFunction(base.add(0x185410),'pointer',['int','int']);
check(0x58aa10,'48895c24084889742410');check(0x57f100,'4c8bdc41564883ec50');
check(0x18b420,'48895c24084889742410574883ec70');
check(0x57efc0,'48895c241855574154415641574883ec20');
check(0x6cf3bc,'38500eb801000000c701010000000f95');
check(0x58c037,'83fb0b750d66c7470d0001bb04000000eb6b83fb07740583fb04');
const getNativeWorkingDeal=new NativeFunction(base.add(0x58aa10),'pointer',['int','int','int']);
const nativeDealsEqual=new NativeFunction(base.add(0x57f100),'bool',['pointer','pointer']);
const nativeCountItemsFrom=new NativeFunction(base.add(0x57efc0),'int',['pointer','int','int','int','int']);
const anyDealItem=0xc4facbf2|0;
const dealGiftOffset=0xe;
// CvDeal equality reads the item pointer vector at these offsets.
function nativeDealItemCount(deal){
  if(deal.isNull())return null;
  const bytes=deal.add(0x18).readPointer().sub(deal.add(0x10).readPointer());
  const size=bytes.toInt32();
  if(size<0||size%Process.pointerSize!==0||!bytes.equals(ptr(size)))return null;
  return size/Process.pointerSize;
}
// Same getters used by Game.GetCurrentGameTurn / Player.GetTreasury().
// GetGoldBalance converts this signed fixed-point value through float32.
check(0x6d3cd0,'8b81c0000000c3');
check(0x6edfd3,'488b9080070000');check(0x6f7faa,'8b90a8000000');
function dealTurn(){return world.add(0xc0).readS32();}
function dealGold(player){return Math.fround(getPlayer(player).add(0x780).readPointer().add(0xa8).readS32()/256);}
function dealBalances(a,b){return {a_gold:dealGold(a),b_gold:dealGold(b)};}
function cancelDealTicket(proposal,reason){
  const rk=dealKey(proposal.to,proposal.from);
  const inf=dealInflightResponses.get(rk);
  if(inf&&inf.ticket===proposal.ticket)dealInflightResponses.delete(rk);
  if(!stats.deals.cancellations.some(c=>c.ticket===proposal.ticket)){
    stats.deals.cancellations.push({ticket:proposal.ticket,reason});
    if(stats.deals.cancellations.length>64)stats.deals.cancellations.shift();
    tradeEvent('external_deal_cancelled',{proposal,reason});
  }
}
function clearDealSession(id,reason){
  const processing=new Set(Array.from(dealReceiveContexts.values()).filter(c=>c.proposal).map(c=>c.proposal.ticket));
  for(const [key,p] of dealWaits)if(p.session_id===id){dealWaits.delete(key);if(!processing.has(p.ticket))cancelDealTicket(p,reason);}
  for(const [key,o] of dealQuoteOffers)if(o.proposal.session_id===id){dealQuoteOffers.delete(key);cancelDealTicket(o.proposal,reason);}
  for(const [key,q] of dealQuoteSending)if(q.proposal.session_id===id){dealQuoteSending.delete(key);}
}
dealHumanCloseListener=function(id){
  clearDealSession(id,'CLOSED_WITHOUT_RESPONSE');
};
Interceptor.attach(base.add(0x188660),{onEnter(args){
  if(!armed)return;const id=args[0].add(8).readS32();
  clearDealSession(id,humanSessionCloseContexts.has(id)?'CLOSED_WITHOUT_RESPONSE':'SESSION_ENDED_WITHOUT_HUMAN_ACCEPT');
}});
const receiveDealOriginal=new NativeFunction(base.add(0x58b920),'int',['int','int','int','pointer','bool'],{traps:'all'});
const receiveDealReplacement=new NativeCallback(function(action,from,to,deal,flag){
    if(!controlled(from)&&!controlled(to))return receiveDealOriginal(action,from,to,deal,flag);
    const thread=Process.getCurrentThreadId(),context={action,from,to};
    const previousContext=dealReceiveContexts.get(thread);dealReceiveContexts.set(thread,context);
    try{
    const outbound=nativeDraftsInSend.get(dealKey(from,to));
    if(outbound&&action===outbound.action){
      const expected=getNativeWorkingDeal(0,from,to);
      if(outbound.received||expected.isNull()||deal.isNull()||!nativeDealsEqual(expected,deal)){
        dealFault('Native opponent received different or duplicate draft terms');return 9;
      }
      outbound.received=true;
    }
    const returning=nativeDraftsInSend.get(dealKey(to,from));
    if(controlled(to)&&[3,4,5,6,7].includes(action)){
      const key=dealKey(from,to);
      const offer=dealQuoteOffers.get(key);
      if(offer){dealQuoteOffers.delete(key);cancelDealTicket(offer.proposal,'REPLACED_BY_NEW_PROPOSAL');}
      const previous=dealWaits.get(key);
      if(previous){dealWaits.delete(key);cancelDealTicket(previous,'REPLACED_BY_NEW_PROPOSAL');}
      const inflightQuote=dealQuoteSending.get(dealKey(to,from));
      if(inflightQuote&&previous&&inflightQuote.proposal.ticket===previous.ticket){dealQuoteSending.delete(dealKey(to,from));}
      const session=findPairDealSession(from,to);
      if(from===human&&[6,7].includes(action)&&session.isNull()){
        const reply=action===6?10:2;
        context.sync_reject_result=reply;
        stats.deals.sync_rejected=(stats.deals.sync_rejected||0)+1;
        tradeEvent('external_deal_sync_rejected',{from,to,action,result:reply,reason:'SESSIONLESS_QUOTE'});
      }else if(isOneSidedBareInspect(action,from,to,deal)){
        context.sync_reject_result=2;
        stats.deals.sync_rejected=(stats.deals.sync_rejected||0)+1;
        tradeEvent('external_deal_sync_rejected',{from,to,action,result:2,reason:'ONE_SIDED_BARE_INSPECT'});
      }else{
        const request={from,to,action,ticket:dealEpoch+':'+String(++dealSerial),session_id:session.isNull()?null:session.add(8).readS32(),turn:dealTurn(),received_ms:Date.now()};
        dealWaits.set(key,request);stats.deals.requests.push(request);
        if(stats.deals.requests.length>32)stats.deals.requests.shift();
        tradeEvent('external_deal_pending',{request:{...request,age_ms:0}});
        if(returning&&action===3&&returning.received){
          context.nativeDraftCounter={ticket:request.ticket,itemCount:nativeDealItemCount(deal)};
        }
      }
    }
    if(returning&&returning.received&&[1,2,8,12].includes(action)){
      if(returning.reply){dealFault('Duplicate native reply to model draft');return 9;}
      if(action===1){
        const offered=getNativeWorkingDeal(0,to,from);
        if(offered.isNull()||deal.isNull()||!nativeDealsEqual(offered,deal)){
          dealFault('Native acceptance does not match the exact consented terms');return 9;
        }
      }
      context.nativeDraftReply=returning;
      // The model already selected the entire offer. This is its exact reply,
      // not a new AI evaluation of terms or a different choice for the sender.
      context.external_response=true;
    }
    if(action===1&&from===human&&controlled(to)){
      const key=dealKey(from,to);
      const offer=dealQuoteOffers.get(key);
      const session=findPairDealSession(from,to);
      if(!offer||offer.turn!==dealTurn()||session.isNull()||session.add(8).readS32()!==offer.proposal.session_id){
        if(offer){dealQuoteOffers.delete(key);cancelDealTicket(offer.proposal,'EXPIRED_OR_STALE_OFFER');}
        dealRaceCancelled('Human deal acceptance has no current model offer',{from,to,action});
        return 2;
      }
      const quoted=getNativeWorkingDeal(0,to,from);
      if(quoted.isNull()||deal.isNull()||!nativeDealsEqual(quoted,deal)){
        dealFault('Human acceptance terms differ from the model offer');return 9;
      }
      context.human_quote_accept=true;context.proposal=offer.proposal;
      context.balances_before=dealBalances(to,from);context.executions=0;
      dealQuoteOffers.delete(key);
    }
    if([1,2,8,12].includes(action)){
      const proposal=dealWaits.get(dealKey(to,from));
      if(proposal){
        const allowed=dealInflightResponses.get(dealKey(from,to));
        if(controlled(from)&&(!allowed||allowed.ticket!==proposal.ticket||allowed.action!==action)){
          dealFault('Deal response without its exact external grant');return 9;
        }
        if(allowed)dealInflightResponses.delete(dealKey(from,to));
        context.proposal=proposal;
        // Only the execution branch at 58b9e2 may bypass the native AI
        // evaluator for an explicitly authorized, already chosen response.
        context.external_response=controlled(from);
      }
      if(action===8){
        const abandoned=dealWaits.get(dealKey(from,to));
        if(abandoned){dealWaits.delete(dealKey(from,to));cancelDealTicket(abandoned,'CLOSED_WITHOUT_RESPONSE');}
        const abandonedOffer=dealQuoteOffers.get(dealKey(from,to));
        if(abandonedOffer){dealQuoteOffers.delete(dealKey(from,to));cancelDealTicket(abandonedOffer.proposal,'CLOSED_WITHOUT_RESPONSE');}
      }
    }
    const result=receiveDealOriginal(action,from,to,deal,flag);
    const c=context;
    if(c.nativeDraftReply){
      c.nativeDraftReply.reply={from,to,action,result,normal_receive:true};
    }
    if(c.nativeDraftCounter){
      const incoming=getNativeWorkingDeal(1,to,from);
      returning.reply={from,to,action,result,normal_receive:true,counter_ticket:c.nativeDraftCounter.ticket,
                       item_count:c.nativeDraftCounter.itemCount,
                       matches_incoming:!deal.isNull()&&!incoming.isNull()&&!!nativeDealsEqual(deal,incoming)};
    }
    if(c.human_quote_accept){
      const commit={ticket:c.proposal.ticket,from,to,action,result,normal_receive:true,turn:dealTurn(),before:c.balances_before,after:dealBalances(to,from),executions:c.executions};
      if(![6,7].includes(c.proposal.action))commit.session_id=c.proposal.session_id;
      stats.deals.quote_commits.push(commit);if(stats.deals.quote_commits.length>32)stats.deals.quote_commits.shift();
      tradeEvent(![6,7].includes(c.proposal.action)?'external_human_draft_acceptance':'external_deal_quote_human_acceptance',{commit});
    }
    if(c?.proposal){
      const key=dealKey(c.proposal.from,c.proposal.to);
      if(dealWaits.get(key)?.ticket===c.proposal.ticket)dealWaits.delete(key);
      const response={from:c.from,to:c.to,action:c.action,ticket:c.proposal.ticket,result,normal_receive:true};
      stats.deals.responses.push(response);if(stats.deals.responses.length>32)stats.deals.responses.shift();
      tradeEvent('external_deal_response_processed',{response});
    }
    return result;
    }finally{if(previousContext)dealReceiveContexts.set(thread,previousContext);else dealReceiveContexts.delete(thread);}
},'int',['int','int','int','pointer','bool']);
Interceptor.replace(base.add(0x58b920),receiveDealReplacement);callbacks.push(receiveDealReplacement);
const evaluateDealOriginal=new NativeFunction(base.add(0x434ed0),'int',['pointer','int','pointer','bool']);
const evaluateDealReplacement=new NativeCallback(function(ai,action,deal,flag){
  const id=ai.add(0x98).readPointer().add(0xd8).readS32();
  if(controlled(id)){
    const c=dealReceiveContexts.get(Process.getCurrentThreadId());
    if(c&&c.to===id&&typeof c.sync_reject_result==='number'){
      return c.sync_reject_result;
    }
    stats.deals.held++;return 9; // Normal PENDING protocol value.
  }
  return evaluateDealOriginal(ai,action,deal,flag);
},'int',['pointer','int','pointer','bool']);
Interceptor.replace(base.add(0x434ed0),evaluateDealReplacement);callbacks.push(evaluateDealReplacement);
// IsAI is changed only at the normal Deal.Receive branch for a ticketed model
// response. No actual player bit, cache flag, local player or general query changes.
const siteDealExec=base.add(0x58b9e2);
Interceptor.attach(base.add(0x2f9680),{
  onEnter(){
    if(dealReceiveContexts.size===0){this.executionOnly=false;return;}
    const c=dealReceiveContexts.get(this.threadId);
    this.executionOnly=!!(c&&(c.external_response||c.human_quote_accept))&&this.returnAddress.equals(siteDealExec);
  },
  onLeave(ret){if(this.executionOnly)ret.replace(0);}
});
const sendDealOriginal=new NativeFunction(base.add(0x58bfb0),'int',['int','int','int','int','pointer'],{traps:'all'});
function finishDealQuote(q){
  if(q.finished||!q.send_completed||!q.ui_seen)return;
  q.finished=true;
  const response={ticket:q.proposal.ticket,from:q.player,to:q.target,action:q.operation,responding_to_deal_action:q.proposal.action,turn:q.turn,normal_ui_quote:true,no_effect:q.no_effect,send_result:q.send_result,before:q.before,after:q.after};
  stats.deals.quote_responses.push(response);if(stats.deals.quote_responses.length>32)stats.deals.quote_responses.shift();
  const key=dealKey(q.target,q.player);
  if(dealWaits.get(key)?.ticket===q.proposal.ticket)dealWaits.delete(key);
  dealQuoteSending.delete(dealKey(q.player,q.target));
  tradeEvent('external_deal_quote_published',{response});
}
const makeDealOriginal=new NativeFunction(base.add(0x18b420),'void',['pointer','pointer'],{traps:'all'});
const makeDealReplacement=new NativeCallback(function(statement,session){
  if(!armed||statement.add(8).readU32()!==0x84e9dc8a)return makeDealOriginal(statement,session);
  const from=statement.add(0x14).readS32(),to=statement.add(0x18).readS32();
  const action=statement.add(0x80).readS32(),responding=statement.add(0x84).readS32();
  if(from===human&&controlled(to)&&statement.add(0x34).readU32()===0x164480cd){
    const key=dealKey(from,to),offer=dealQuoteOffers.get(key);
    if(offer&&offer.proposal.action!==7&&offer.proposal.session_id===statement.add(0x1c).readS32()){
      const balances=dealBalances(to,from),execution=dealExecutionSerial;
      dealQuoteOffers.delete(key);
      makeDealOriginal(statement,session);
      const after=dealBalances(to,from);
      if(execution!==dealExecutionSerial||balances.a_gold!==after.a_gold||balances.b_gold!==after.b_gold){
        dealFault('Human refusal changed the deal economy');return;
      }
      cancelDealTicket(offer.proposal,'REJECTED');return;
    }
  }
  if(controlled(from)&&to===human&&[3,4,5].includes(action)){
    const draft=humanDraftSending.get(dealKey(from,to));
    if(draft&&action===draft.proposal.action&&responding===draft.responding&&
        draft.proposal.session_id===statement.add(0x1c).readS32()&&!draft.ui_seen){
      makeDealOriginal(statement,session);draft.ui_seen=true;return;
    }
  }
  if(controlled(from)&&to===human&&(responding===7||responding===6)){
    const q=dealQuoteSending.get(dealKey(from,to));
    const pending=dealWaits.get(dealKey(to,from));
    if(!q||!pending||pending.ticket!==q.proposal.ticket||pending.action!==responding||q.operation!==action||statement.add(0x1c).readS32()!==q.proposal.session_id){
      stats.deals.ignored_quote_messages=(stats.deals.ignored_quote_messages||0)+1;return;
    }
    if(action===1)dealQuoteOffers.set(dealKey(to,from),{player:from,target:to,proposal:{...q.proposal},turn:q.turn});
    makeDealOriginal(statement,session);q.ui_seen=true;finishDealQuote(q);return;
  }
  makeDealOriginal(statement,session);
},'void',['pointer','pointer']);
Interceptor.replace(base.add(0x18b420),makeDealReplacement);callbacks.push(makeDealReplacement);
function sendHumanDealDraft(g){
  const from=g.player,to=g.entity,key=dealKey(from,to),reverse=dealKey(to,from);
  const session=findPairDealSession(from,to),outgoing=getNativeWorkingDeal(0,from,to);
  const parent=dealWaits.get(reverse);
  if(!humanDealDraftEnabled||!controlled(from)||to!==human||localPlayer()!==human||g.turn!==dealTurn()||
      session.isNull()||session.add(8).readS32()!==g.session||nativeDealItemCount(outgoing)!==g.item_count||
      (parent?.ticket??null)!==g.parent_ticket||dealQuoteOffers.has(reverse)||
      (parent&&(parent.session_id!==g.session||parent.turn!==g.turn||![3,4,6,7].includes(parent.action)))){
    grant=null;
    clearStaleHumanDealState(reverse,g.parent_ticket,'RACE_CANCELLED');
    dealRaceCancelled('Stale human deal session or draft',{from,to,session:g.session,parent_ticket:g.parent_ticket});
    return;
  }
  const proposal={from,to,action:g.operation,ticket:dealEpoch+':'+String(++dealSerial),session_id:g.session,turn:g.turn};
  const draft={player:from,target:to,proposal,turn:g.turn,responding:parent?.action??0,ui_seen:false};
  // Native Send marks one-way PROPOSED offers as gifts, but skips that
  // classification for ADJUSTED. Keep the real counter action and session.
  const giftCounter=!!parent&&nativeCountItemsFrom(outgoing,from,to,anyDealItem,-1)===g.item_count
      &&nativeCountItemsFrom(outgoing,to,from,anyDealItem,-1)===0;
  const balances=dealBalances(from,to),execution=dealExecutionSerial;
  const thread=Process.getCurrentThreadId();
  humanDraftSending.set(key,draft);diplomacyWireThreads.add(thread);
  try{
    if(giftCounter)outgoing.add(dealGiftOffset).writeU8(1);
    const result=sendDealOriginal(g.operation,from,to,draft.responding,ptr(0));
    if(result!==1){
      const afterFail=dealBalances(from,to);
      if(balances.a_gold!==afterFail.a_gold||balances.b_gold!==afterFail.b_gold||execution!==dealExecutionSerial){
        dealFault('Engine refused to send the human deal draft after modifying deal economy');return;
      }
      grant=null;
      clearStaleHumanDealState(reverse,g.parent_ticket,'RACE_CANCELLED');
      dealRaceCancelled('Engine refused to send the human deal draft',{from,to,session:g.session,parent_ticket:g.parent_ticket,send_result:result});
      return;
    }
    let opened=false,processed=false;
    for(;;){
      const s=findDiplomacySession(g.session);
      if(s.isNull()||s.add(0x40).readPointer().equals(s.add(0x40)))break;
      const next=s.add(0x40).readPointer().add(0x10).readPointer();
      const row=statementData(next);
      if((row.type_hash!==HUMAN_DEAL_DIALOG&&row.type_hash!==HUMAN_DEMAND_DIALOG)||row.from!==from||row.to!==to||row.session_id!==g.session){
        const afterMsg=dealBalances(from,to);
        if(balances.a_gold!==afterMsg.a_gold||balances.b_gold!==afterMsg.b_gold||execution!==dealExecutionSerial){
          dealFault('Unexpected message in the human deal session modified deal economy');return;
        }
        grant=null;
        clearStaleHumanDealState(reverse,g.parent_ticket,'RACE_CANCELLED');
        dealRaceCancelled('Unexpected message in the human deal session',{from,to,session:g.session,parent_ticket:g.parent_ticket});
        return;
      }
      const action=next.add(0x80).readS32();
      const opening=!parent&&action===0&&row.response_hash===INITIAL&&next.add(0x84).readS32()===0&&!opened&&!processed;
      const offering=action===g.operation&&next.add(0x84).readS32()===draft.responding&&!processed;
      if(!opening&&!offering){
        const afterAct=dealBalances(from,to);
        if(balances.a_gold!==afterAct.a_gold||balances.b_gold!==afterAct.b_gold||execution!==dealExecutionSerial){
          dealFault('Unexpected trade action in the human deal session modified deal economy');return;
        }
        grant=null;
        clearStaleHumanDealState(reverse,g.parent_ticket,'RACE_CANCELLED');
        dealRaceCancelled('Unexpected trade action in the human deal session',{from,to,session:g.session,parent_ticket:g.parent_ticket});
        return;
      }
      if(action===0)opened=true;else processed=true;
      processDiplomacyQueue(s);
    }
    const incoming=getNativeWorkingDeal(1,to,from),current=getNativeWorkingDeal(0,from,to);
    const after=dealBalances(from,to);
    if(balances.a_gold!==after.a_gold||balances.b_gold!==after.b_gold||execution!==dealExecutionSerial){
      dealFault('Human deal draft unexpectedly executed or changed gold');return;
    }
    if(!draft.ui_seen||incoming.isNull()||current.isNull()||nativeDealItemCount(incoming)!==g.item_count||
        (giftCounter&&incoming.add(dealGiftOffset).readU8()!==1)||
        !nativeDealsEqual(incoming,current)||findDiplomacySession(g.session).isNull()){
      clearStaleHumanDealState(reverse,g.parent_ticket,'RACE_CANCELLED');
      dealRaceCancelled('Human deal draft raced with UI close or table edit',{from,to,session:g.session,parent_ticket:g.parent_ticket});
      return;
    }
    if(parent){
      if(dealWaits.get(reverse)?.ticket!==parent.ticket){
        dealQuoteOffers.delete(reverse);
        dealRaceCancelled('Human counteroffer parent changed during delivery',{from,to,session:g.session,parent_ticket:g.parent_ticket});
        return;
      }
      dealWaits.delete(reverse);cancelDealTicket(parent,'COUNTEROFFERED');
    }
    dealQuoteOffers.set(reverse,draft);
    const receipt={...proposal,parent_ticket:g.parent_ticket,send_result:result,normal_ui:true};
    stats.deals.human_drafts.push(receipt);if(stats.deals.human_drafts.length>32)stats.deals.human_drafts.shift();
    tradeEvent('external_deal_draft_delivered',{draft:receipt});
    if(giftCounter)tradeEvent('external_human_gift_counter_delivered',{proposal});
  }finally{
    humanDraftSending.delete(key);diplomacyWireThreads.delete(thread);
  }
}
dealCorePump=function(){
  const g=grant;
  if(g.kind==='human_deal_draft'){sendHumanDealDraft(g);return;}
  const reverse=dealKey(g.entity,g.player);
  const p=dealWaits.get(reverse);
  if(!controlled(g.player)||g.kind!=='deal_quote_response'||!p||p.ticket!==g.ticket||![6,7].includes(p.action)||p.from!==human||p.session_id===null||g.turn!==dealTurn()){
    grant=null;
    clearStaleHumanDealState(reverse,g.ticket,'RACE_CANCELLED');
    dealRaceCancelled('Stale or invalid external quote pump',{from:g.player,to:g.entity,ticket:g.ticket});
    return;
  }
  const session=findPairDealSession(p.from,p.to),incoming=getNativeWorkingDeal(1,g.player,g.entity),outgoing=getNativeWorkingDeal(0,g.player,g.entity);
  if(session.isNull()||session.add(8).readS32()!==p.session_id||incoming.isNull()||outgoing.isNull()||!nativeDealsEqual(incoming,outgoing)){
    grant=null;
    clearStaleHumanDealState(reverse,p.ticket,'RACE_CANCELLED');
    dealRaceCancelled('Quote session/working terms changed',{from:g.player,to:g.entity,ticket:p.ticket});
    return;
  }
  const q={player:g.player,target:g.entity,proposal:{...p},operation:g.operation,turn:g.turn,before:dealBalances(g.player,g.entity),execution_serial:dealExecutionSerial,ui_seen:false,send_completed:false,finished:false};
  dealQuoteSending.set(dealKey(g.player,g.entity),q);
  q.send_result=sendDealOriginal(g.operation,g.player,g.entity,p.action,ptr(0));
  q.after=dealBalances(g.player,g.entity);q.no_effect=q.before.a_gold===q.after.a_gold&&q.before.b_gold===q.after.b_gold&&q.execution_serial===dealExecutionSerial;
  q.send_completed=true;
  stats.deals.quote_sends.push({ticket:p.ticket,from:g.player,to:g.entity,operation:g.operation,responding_to_deal_action:p.action,turn:g.turn,before:q.before,after:q.after,result:q.send_result,no_effect:q.no_effect});
  if(stats.deals.quote_sends.length>32)stats.deals.quote_sends.shift();
  if(!q.no_effect){
    dealQuoteOffers.delete(reverse);dealQuoteSending.delete(dealKey(g.player,g.entity));
    dealFault('Quote send unexpectedly transferred gold');return;
  }
  if(q.send_result!==1){
    dealQuoteOffers.delete(reverse);dealQuoteSending.delete(dealKey(g.player,g.entity));
    clearStaleHumanDealState(reverse,p.ticket,'RACE_CANCELLED');
    dealRaceCancelled('Quote send was rejected by transport',{from:g.player,to:g.entity,ticket:p.ticket,send_result:q.send_result});
    return;
  }
  finishDealQuote(q);
  if(!q.finished){
    dealQuoteSending.delete(dealKey(g.player,g.entity));
    dealQuoteOffers.delete(reverse);
    clearStaleHumanDealState(reverse,p.ticket,'RACE_CANCELLED');
    dealRaceCancelled('Quote delivery raced with UI close or new proposal',{from:g.player,to:g.entity,ticket:p.ticket});
  }
};
const sendDealReplacement=new NativeCallback(function(action,from,to,responding,parameters){
  if(!controlled(from))return sendDealOriginal(action,from,to,responding,parameters);
  const proposal=dealWaits.get(dealKey(to,from));
  if(grant?.kind==='human_deal_draft'){
    const g=grant,draft=humanDraftSending.get(dealKey(from,to));
    if(g.player!==from||g.entity!==to||to!==human||action!==g.operation||
        !draft||responding!==draft.responding||draft.proposal.session_id!==g.session||g.turn!==dealTurn()){
      dealFault('Invalid human deal send grant');return 0;
    }
    grant=null;return sendDealOriginal(action,from,to,responding,parameters);
  }
  if(grant?.kind==='deal_draft'){
    const g=grant;
    const peerMatches=g.destination==='native'?(!controlled(to)&&to!==human):controlled(to);
    if(g.player!==from||g.entity!==to||g.operation!==action||!peerMatches||g.turn!==dealTurn()||
        (proposal?.ticket??null)!==g.ticket||dealWaits.has(dealKey(from,to))){
      dealFault('Invalid or stale external deal draft grant');return 0;
    }
    grant=null;
    if(g.destination==='native'){
      const key=dealKey(from,to);
      if(nativeDraftsInSend.has(key)){dealFault('Overlapping native draft for same pair');return 0;}
      const row={from,to,action,ticket:dealEpoch+':'+String(++dealSerial),parent_ticket:g.ticket,
                 turn:g.turn,received:false,executions:0};
      nativeDraftsInSend.set(key,row);
      try{
        row.send_result=sendDealOriginal(action,from,to,responding,parameters);
        if(row.send_result===1&&row.received&&row.reply){
          if(proposal&&dealWaits.get(dealKey(to,from))?.ticket===proposal.ticket){
            dealWaits.delete(dealKey(to,from));
            cancelDealTicket(proposal,'COUNTEROFFERED');
          }
        }
        stats.deals.native_drafts.push(row);if(stats.deals.native_drafts.length>32)stats.deals.native_drafts.shift();
        tradeEvent('external_deal_native_outcome',{draft:row});
        return row.send_result;
      }finally{nativeDraftsInSend.delete(key);}
    }
    const result=sendDealOriginal(action,from,to,responding,parameters);
    const delivered=dealWaits.get(dealKey(from,to));
    if(result===1&&delivered?.action===action&&delivered?.turn===g.turn){
      if(proposal&&dealWaits.get(dealKey(to,from))?.ticket===proposal.ticket){
        dealWaits.delete(dealKey(to,from));
        cancelDealTicket(proposal,'COUNTEROFFERED');
      }
      const row={from,to,action,ticket:delivered.ticket,parent_ticket:g.ticket,turn:g.turn,send_result:result};
      stats.deals.drafts.push(row);if(stats.deals.drafts.length>32)stats.deals.drafts.shift();
      tradeEvent('external_deal_draft_delivered',{draft:row});
    }
    return result;
  }
  if(grant?.kind==='deal_quote_response'){
    const q=dealQuoteSending.get(dealKey(from,to));
    if(grant.player!==from||grant.entity!==to||grant.operation!==action||!proposal||responding!==proposal.action||proposal.ticket!==grant.ticket||!q||q.proposal.ticket!==grant.ticket){dealFault('Invalid quote send grant');return 0;}
    grant=null;return sendDealOriginal(action,from,to,responding,parameters);
  }
  if(!grant||grant.kind!=='deal_response'||grant.player!==from||grant.entity!==to||grant.operation!==action||!proposal||grant.ticket!==proposal.ticket){
    dealFault('Controlled civilization attempted an ungranted deal send');return 0;
  }
  if(dealInflightResponses.has(dealKey(from,to))){dealFault('Unresolved deal reply already in flight');return 0;}
  dealInflightResponses.set(dealKey(from,to),{ticket:proposal.ticket,action});grant=null;
  tradeEvent('external_deal_send_authorized',{from,to,action,ticket:proposal.ticket});
  const sent=sendDealOriginal(action,from,to,responding,parameters);
  if(sent!==1){dealInflightResponses.delete(dealKey(from,to));}
  return sent;
},'int',['int','int','int','int','pointer']);
Interceptor.replace(base.add(0x58bfb0),sendDealReplacement);callbacks.push(sendDealReplacement);
Interceptor.attach(base.add(0x58a2e0),{
  onEnter(args){
    if(!armed)return;
    const from=args[0].toInt32(),to=args[1].toInt32();
    if(!controlled(from)&&!controlled(to))return;
    dealExecutionSerial++;
    const c=dealReceiveContexts.get(this.threadId);
    if(c?.human_quote_accept)c.executions++;
    if(c?.nativeDraftReply)c.nativeDraftReply.executions++;
    let source='normal_reply';
    if(c?.human_quote_accept)source=c.proposal.action!==7?'human_draft_accept':'human_quote_accept';
    else if(c?.nativeDraftReply)source='native_draft_reply';
    const row={from,to,ticket:c?.proposal?.ticket??c?.nativeDraftReply?.ticket??null,source};
    stats.deals.executions.push(row);if(stats.deals.executions.length>32)stats.deals.executions.shift();
    tradeEvent('normal_deal_execution',{execution:row});
  }
});
rpc.exports.configuredeals=(epoch,allowDrafts=false)=>{
  if(allowDrafts)check(0x57f115,'4c8b41184c2b4110488b4218482b421049c1f80348c1f803');
  dealEpoch=epoch;dealDraftEnabled=allowDrafts;humanDealDraftEnabled=allowDrafts;
};
rpc.exports.pendingdeals=()=>{
  if(!armed)return [];
  const now=Date.now();
  return Array.from(dealWaits.values()).map(req=>({...req,age_ms:Math.max(0,now-req.received_ms)}));
};
rpc.exports.offereddealquotes=()=>armed?Array.from(dealQuoteOffers.values()):[];
rpc.exports.authorizedealquote=(player,target,action,ticket,turn)=>{
  const p=dealWaits.get(dealKey(target,player));
  const allowedActions=p?.action===6?[1,2,10]:[1,2];
  if(!controlled(player)||grant||target!==human||!p||p.ticket!==ticket||![6,7].includes(p.action)||p.session_id===null||!allowedActions.includes(action)||turn!==dealTurn())throw new Error('Invalid/stale model quote authorization');
  grant={player,kind:'deal_quote_response',entity:target,operation:action,ticket,turn};
};
rpc.exports.authorizedealresponse=(player,target,action,ticket)=>{
  const proposal=dealWaits.get(dealKey(target,player));
  const closeEmptyCounter=action===8&&proposal?.action===3&&
    stats.deals.native_drafts.some(row=>row.from===player&&row.to===target&&row.reply?.counter_ticket===ticket&&
      row.reply.item_count===0&&row.reply.matches_incoming===true);
  if(!controlled(player)||grant||!proposal||proposal.ticket!==ticket||(![1,2].includes(action)&&!closeEmptyCounter)||![3,4,5].includes(proposal.action))throw new Error('Invalid/stale external deal response grant');
  grant={player,kind:'deal_response',entity:target,operation:action,ticket};
};
rpc.exports.authorizedealdraft=(player,target,action,ticket,turn,destination='bound')=>{
  const current=dealWaits.get(dealKey(target,player));
  const peerMatches=destination==='bound'?controlled(target):
    destination==='native'&&Number.isInteger(target)&&target>=0&&target<62&&!controlled(target)&&target!==human;
  if(!dealDraftEnabled||!controlled(player)||!peerMatches||player===target||grant||
      ![3,4,5].includes(action)||turn!==dealTurn()||dealWaits.has(dealKey(player,target))||
      ([4,5].includes(action) ? (ticket!==null||current) : (!current||current.ticket!==ticket||![3,4].includes(current.action))))
    throw new Error('Invalid/stale external deal draft authorization');
  grant={player,kind:'deal_draft',entity:target,operation:action,ticket,turn,destination};
};
rpc.exports.authorizehumandealdraft=(player,session,turn,operation,parent_ticket,item_count)=>{
  const parent=dealWaits.get(dealKey(human,player));
  if(!humanDealDraftEnabled||!controlled(player)||grant||!Number.isInteger(session)||turn!==dealTurn()||
      !Number.isInteger(item_count)||item_count<=0||(parent?(operation!==3||parent_ticket!==parent.ticket):
                                                            (![4,5].includes(operation)||parent_ticket!==null)))
    throw new Error('Invalid human deal draft authorization');
  grant={player,kind:'human_deal_draft',entity:human,session,turn,operation,parent_ticket,item_count};
};
const dealBaseStatus=rpc.exports.status;
rpc.exports.status=function(){const s=dealBaseStatus();s.coverage.deal_responses='full';s.coverage.deal_quotes='human_full';s.coverage.deal_equalize='human_full';if(dealDraftEnabled)s.coverage.deal_drafts='full_trade_peace_demand';return s;};
