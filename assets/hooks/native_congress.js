// World Congress votes use a phase shared by all civilizations.
// The stock receiver rejects their player operations while the AI actor is inactive.
const regularCongress = -1255512453;
const specialCongress = 740505537;
const resolutionVote = -1328555624;
const discussionVote = 1164749129;
const submitCongress = 891526035;
const resolutionKeys = [250045277, -548217765, -154717099, 1255862968];
const discussionKeys = [75700508, 1864701323, 1255862968];
const submitKeys = [...new Set([...resolutionKeys,...discussionKeys])];
for (const [rva, bytes] of [
  [0x419a10, '488954241055574157488d6c24804881ec80'],
  [0x94d0fa, 'ff5010488bfb488b1b'],
  [0x412840, '4889542410555357488d6c24b94881ecd000'],
  [0x3c0d40, '40555641574883ec304863ea458bf9498bd0e869'],
  [0x3c0e59, '488b06448bcb448bc5498bd4488bceff5010'],
  [0x2f9860, '4883ec288b91d8000000488b0d07128900'],
  [0x5b680, '8b053a61b00083f8ff74248bd0488b05ecf6b200'],
  [0x44d90, '488b05d15cb4004885c074274c8b8040020000'],
  [0x26c770, '40534883ec204863d9e802a409008b154c7a8f00'],
  [0x30cbe0, '48895c240848896c2410488974241848897c2420'],
  [0x30d330, '83f9400f83b01a0000488bc4488950105557'],
  [0x30d3dd, 'e81eedffff84c00f84dc190000'],
  [0x30c100, '48895c24084889742410574883ec20488bf28bf9'],
  [0x591575, 'e866b6d7ff4c8d442420']
]) check(rva, bytes);

const isCongressSegment = new NativeFunction(base.add(0x5b680), 'bool', ['int']);
const congressMajor = new NativeFunction(base.add(0x2f9860), 'bool', ['pointer']);
const congressPlayer = new NativeFunction(base.add(0x44d90), 'pointer', ['int']);
const congressComponent = new NativeFunction(base.add(0x26c770), 'pointer', ['int']);
const congressPending = new Map();
const castingDiscussion = new Map();
let congressTransfer = null;
let congressSegmentWaitHooked = false;

function congressTurn() { return world.add(0xc0).readS32(); }
function congressSegment() {
  if (isCongressSegment(regularCongress)) return regularCongress;
  if (isCongressSegment(specialCongress)) return specialCongress;
  return null;
}

function hasOpenCongressPending() {
  if (!armed) return false;
  const seg = congressSegment();
  if (seg === null) return false;
  const turn = congressTurn();
  for (const [id, ticket] of congressPending.entries()) {
    if (controlled(id) && ticket.turn === turn && ticket.segment === seg) {
      const player = congressPlayer(id);
      if (!player.isNull() && player.add(0x258).readU8()) return true;
    }
  }
  return false;
}

function resetCongressState() {
  congressPending.clear();
  castingDiscussion.clear();
  congressTransfer = null;
}

function clearUnbuiltCongressTransfer() {
  if (congressTransfer && !congressTransfer.built && !congressTransfer.received) {
    congressTransfer = null;
  }
}

// Keep TURNSEG_WORLDCONGRESS_1 / TURNSEG_WORLDCONGRESS_2 open while controlled AIs
// have held ballots awaiting submission. Essential in Observer Mode (zero human players,
// where stock HasPlayersPendingInCurrentSegment immediately returns false and resolves
// Congress in <1ms with 0 votes for controlled AIs) and also prevents premature resolution
// if a human clicks Submit before controlled AIs finish casting ballots.
if (typeof civaiCongressSegmentWaitRva === 'number' && civaiCongressSegmentWaitRva > 0 &&
    typeof civaiCongressSegmentWaitBytes === 'string' && civaiCongressSegmentWaitBytes.length > 0) {
  check(civaiCongressSegmentWaitRva, civaiCongressSegmentWaitBytes);
  const waitAddr = base.add(civaiCongressSegmentWaitRva);
  const origHasWaiting = new NativeFunction(waitAddr, 'bool', []);
  const holdCongressSegment = new NativeCallback(function () {
    if (hasOpenCongressPending()) return 1;
    return origHasWaiting();
  }, 'bool', []);
  callbacks.push(holdCongressSegment);
  Interceptor.replace(waitAddr, holdCongressSegment);
  congressSegmentWaitHooked = true;
}

for (const [entry,segment] of [[0x419a10,regularCongress],[0x412840,specialCongress]]) {
  const address = base.add(entry);
  const stock = new NativeFunction(address, 'void', ['pointer', 'pointer']);
  const hold = new NativeCallback(function (ai, congress) {
    const player = ai.add(0x90).readPointer();
    const id = player.add(0xd8).readS32();
    const isObserverNoHold = !congressSegmentWaitHooked && (human === 1000 || human === -1);
    if (!isObserverNoHold && controlled(id) && this.returnAddress.equals(base.add(0x94d0fd)) &&
        congressSegment() === segment && congressMajor(player) && player.add(0x258).readU8()) {
      const turn = congressTurn();
      const prev = congressPending.get(id);
      if (!prev || prev.turn !== turn || prev.segment !== segment) {
        congressPending.set(id, {player:id, turn, segment});
        send({event:'congress_votes_held', player:id, turn, segment, caller:this.returnAddress.sub(base).toString()});
      }
      return;
    }
    stock(ai, congress);
  }, 'void', ['pointer', 'pointer']);
  callbacks.push(hold);
  Interceptor.replace(address, hold);
}

function congressActionParam(action, key) {
  // Use the same archive lookup and scalar representation as the stock receiver.
  const archive = action.add(8);
  const find = new NativeFunction(archive.readPointer().add(0x68).readPointer(),
                                  'pointer', ['pointer', 'int']);
  const value = find(archive, key);
  if (value.isNull() || ((value.add(0x14).readU32() >>> 29) & 1)) return null;
  const type = value.readU16();
  return type <= 0x15 && ((0x30002e >>> type) & 1) ? value.add(8).readS32() : null;
}

function openCongressTransfer() {
  const ticket = congressTransfer;
  return ticket && !ticket.received && controlled(ticket.player) &&
    congressTurn() === ticket.turn && congressSegment() === ticket.segment ? ticket : null;
}

Interceptor.attach(base.add(0x30cbe0), {
  onEnter(args) {
    const ticket = openCongressTransfer();
    if (!ticket || ticket.built || !this.returnAddress.equals(base.add(0x59157a))) return;
    if (requests.get(this.threadId) !== ticket.player || args[0].toInt32() !== ticket.player ||
        args[1].toInt32() !== ticket.operation) return;
    this.ticket = ticket;
    this.action = args[3];
  },
  onLeave(result) {
    const ticket = this.ticket;
    if (!ticket || (result.toInt32() & 255) === 0 || this.action.readS32() !== ticket.operation) return;
    ticket.built = ticket.keys.every((key, i) => congressActionParam(this.action, key) === ticket.values[i]);
  }
});

Interceptor.attach(base.add(0x30c100), {
  onEnter(args) {
    const ticket = openCongressTransfer();
    if (!ticket || !ticket.built || !this.returnAddress.equals(base.add(0x30d3e2)) ||
        args[0].toInt32() !== ticket.player || args[1].readS32() !== ticket.operation) return;
    if (!ticket.keys.every((key, i) => congressActionParam(args[1], key) === ticket.values[i])) return;
    const player = congressPlayer(ticket.player);
    if (!player.isNull() && !isHuman(player) && player.add(0x288).readU8() === 0) this.ticket = ticket;
  },
  onLeave(result) {
    const ticket = this.ticket;
    if (!ticket || openCongressTransfer() !== ticket) return;
    ticket.stockAccepted = (result.toInt32() & 255) !== 0;
    ticket.received = true;
    if (!ticket.stockAccepted) result.replace(1);
    send({event:'congress_operation_admitted', player:ticket.player, turn:ticket.turn,
          operation:ticket.operation, stockAccepted:ticket.stockAccepted});
  }
});

// The public review lists settled discussions. Read the actual signed count passed
// to the game's ballot writer, after the engine checks eligibility and caps it.
Interceptor.attach(base.add(0x3c0d40), {
  onEnter(args) {
    const ticket = congressTransfer;
    if (!ticket || !ticket.received || ticket.operation !== discussionVote || !controlled(ticket.player) ||
        !this.returnAddress.equals(base.add(0x30e6c4)) || args[1].toInt32() !== ticket.player ||
        args[3].toInt32() !== ticket.values[2]) return;
    this.ticket = ticket;
    castingDiscussion.set(this.threadId,ticket);
  },
  onLeave(result) {
    const ticket = this.ticket;
    if (!ticket) return;
    castingDiscussion.delete(this.threadId);
    ticket.discussionAccepted = (result.toInt32() & 255) !== 0;
  }
});
Interceptor.attach(base.add(0x3c0e59), function () {
  const ticket = castingDiscussion.get(this.threadId);
  if (ticket && this.context.rbp.toInt32() === ticket.player) ticket.forwardedVotes = this.context.rbx.toInt32();
});

rpc.exports.pendingcongress = function () {
  if (!armed || !world || world.isNull()) return [];
  const seg = congressSegment();
  const turn = congressTurn();
  return Array.from(congressPending.values()).map(ticket =>
    ({...ticket, open: seg === ticket.segment && turn === ticket.turn, currentTurn: turn}));
};

rpc.exports.authorizecongress = function (id, turn, operation, values) {
  const curTurn = congressTurn();
  const curSeg = congressSegment();
  if (congressTransfer && (congressTransfer.turn !== curTurn || congressTransfer.segment !== curSeg)) {
    congressTransfer = null;
  }
  const pending = congressPending.get(id);
  if (!controlled(id) || !pending || pending.turn !== turn || curTurn !== turn ||
      curSeg !== pending.segment || congressTransfer || !Array.isArray(values)) throw new Error('No matching Congress operation');
  const isInt = value => Number.isInteger(value) && (value | 0) === value;
  let keys;
  if (operation === resolutionVote && pending.segment === regularCongress && values.length === resolutionKeys.length &&
      values.every(isInt) && [1,2].includes(values[1]) && values[2] >= 0 && values[3] > 0) {
    keys=resolutionKeys;
  } else if (operation === discussionVote && values.length === discussionKeys.length && values.every(isInt) && values[2] !== 0) {
    keys=discussionKeys;
  } else if (operation === submitCongress && values.length === 0) {
    keys=submitKeys;
    values=keys.map(()=>null);
  } else throw new Error('Unsupported Congress vote or parameters');
  congressTransfer = {player:id, turn, segment:pending.segment, operation, keys, values, built:false, received:false};
};

rpc.exports.congressreceipt = function () {
  const ticket = congressTransfer;
  if (!ticket || !controlled(ticket.player)) return null;
  const stamp = ticket.received && ticket.operation === submitCongress ?
    congressComponent(ticket.player).add(0x2cc).readS32() : null;
  return {...ticket, stamp};
};

rpc.exports.finishcongressrequest = function () {
  const ticket = congressTransfer;
  if (!ticket || !controlled(ticket.player) || !ticket.received) throw new Error('Unconfirmed Congress operation');
  if (ticket.operation === discussionVote && (!ticket.discussionAccepted || ticket.forwardedVotes !== ticket.values[2])) {
    throw new Error('Unconfirmed Congress discussion vote');
  }
  if (ticket.operation === submitCongress) {
    if (congressComponent(ticket.player).add(0x2cc).readS32() !== ticket.turn) throw new Error('Unconfirmed Congress submission');
    congressPending.delete(ticket.player);
    if (!hasOpenCongressPending()) {
      wake(1);
    }
  }
  congressTransfer = null;
};

const congressBaseStatus = rpc.exports.status;
if (typeof congressBaseStatus === 'function') {
  rpc.exports.status = function () {
    const s = congressBaseStatus();
    if (s && s.coverage) s.coverage.world_congress = true;
    return s;
  };
}
