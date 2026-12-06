// Executable behavioral simulation test for assets/hooks/native_control.js.
// Loads the real Frida hook script against a faithful mock of GameCore_XP2_FinalRelease.dll's
// turn lifecycle (SetTurnActive 0x5de40, begin_turn 0x4005b0, activate 0x4012f0, do_turn 0x401050,
// done 0x402c50, automation 0x5c4a0, deactivate 0x4015d0) and verifies the exact
// world->turn_mgr+0x108 (m_iActiveAIProcessingCount) balance invariant across every race condition.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');
const scriptSrc = fs.readFileSync(path.join(repoRoot, 'assets', 'hooks', 'native_control.js'), 'utf8');

class MockPtr {
  constructor(val, mem) {
    this._val = BigInt(val);
    this._mem = mem;
  }
  add(off) { return new MockPtr(this._val + BigInt(off), this._mem); }
  sub(other) {
    const o = other instanceof MockPtr ? other._val : BigInt(other);
    return new MockPtr(this._val - o, this._mem);
  }
  equals(other) { return other instanceof MockPtr && this._val === other._val; }
  compare(other) {
    const o = other instanceof MockPtr ? other._val : BigInt(other);
    return this._val < o ? -1 : (this._val > o ? 1 : 0);
  }
  isNull() { return this._val === 0n; }
  toInt32() { return Number(BigInt.asIntN(32, this._val)); }
  toUInt32() { return Number(BigInt.asUintN(32, this._val)); }
  toString(radix = 16) { return radix === 16 ? '0x' + this._val.toString(16) : this._val.toString(radix); }
  readU8() { return this._mem.readU8(this._val); }
  writeU8(v) { this._mem.writeU8(this._val, v); }
  readU16() { return this._mem.readU16(this._val); }
  readS32() { return this._mem.readS32(this._val); }
  writeS32(v) { this._mem.writeS32(this._val, v); }
  readU32() { return this._mem.readU32(this._val); }
  readPointer() { return new MockPtr(this._mem.readU64(this._val), this._mem); }
  readByteArray(len) { return this._mem.readBytes(this._val, len); }
}

class MockMemory {
  constructor() {
    this.u8 = new Map();
    this.s32 = new Map();
    this.u64 = new Map();
    this.bytes = new Map();
  }
  key(a) { return a.toString(); }
  writeBytes(addr, hex) {
    const buf = Buffer.from(hex, 'hex');
    for (let i = 0; i < buf.length; i++) this.bytes.set((addr + BigInt(i)).toString(), buf[i]);
  }
  readBytes(addr, len) {
    const arr = new Uint8Array(len);
    for (let i = 0; i < len; i++) arr[i] = this.bytes.get((addr + BigInt(i)).toString()) ?? 0;
    return arr.buffer;
  }
  readU8(addr) { return this.u8.get(this.key(addr)) ?? 0; }
  writeU8(addr, v) { this.u8.set(this.key(addr), v & 0xff); }
  readU16(addr) { return this.readS32(addr) & 0xffff; }
  readS32(addr) { return this.s32.get(this.key(addr)) ?? 0; }
  writeS32(addr, v) { this.s32.set(this.key(addr), v | 0); }
  readU32(addr) { return this.readS32(addr) >>> 0; }
  readU64(addr) { return this.u64.get(this.key(addr)) ?? 0n; }
  writeU64(addr, v) { this.u64.set(this.key(addr), BigInt(v)); }
}

function createHarness() {
  const mem = new MockMemory();
  const BASE = 0x10000000n;
  const EXE_BASE = 0x20000000n;
  const WORLD = 0x30000000n;
  const TURN_MGR = 0x31000000n;
  const CACHE = 0x32000000n;

  // Seed all byte-signature checks in native_control.js
  const sigs = [
    [0x4005b0, '40535741554883ec30'], [0x401050, '40574883ec70488bf9'],
    [0x4012f0, '48895c2420555657'], [0x4015d0, '48895c2420555657'],
    [0x5c4a0, '405541574881ecb8020000'], [0x5de40, '488bc4885010'],
    [0x77720, '48895c2410'], [0xd1e90, '48895c2410'],
    [0xd1a30, '48895c2410'], [0x77600, '48895c2410'],
    [0xb3840, '48895c2408574881ec90'], [0xb39f0, '4881ec98000000488b01'],
    [0x696cc0, '8b81f8160000c3'], [0x63d180, '488b8140020000'],
    [0x2f9820, '4883ec28'], [0x402c50, '83b908010000ff0f94c0c3'],
    [0x63e160, '40534883ec2080b9a402000000'], [0x63dea0, '40534883ec2080b9a402000000'],
    [0x99160, '48895c24084889742410'], [0x591510, '48895c24084889742410'],
    [0x4fa9a0, '40555357488d6c24b94881ec'], [0x418860, '405541544157488d6c24b948'],
    [0x4182b0, '4053574881ecd8000000488b'],
  ];
  for (const [rva, hex] of sigs) mem.writeBytes(BASE + BigInt(rva), hex);

  mem.writeU64(BASE + 0xb8aa68n, WORLD);
  mem.writeU64(WORLD + 0x250n, TURN_MGR);
  mem.writeS32(TURN_MGR + 0x108n, 0);

  // Per-player structs (0..7): player struct at 0x40000000 + id*0x1000, AI manager at 0x50000000 + id*0x1000
  const playerPtrs = new Map();
  const mgrPtrs = new Map();
  const isHumanMap = new Map();
  const aiBusySubtask = new Map(); // simulates ai_mgr+0x108 (-1 = done, >=0 = busy)
  let localPlayerId = 1000; // Observer Mode by default
  const vanillaCalls = { begin_turn: [], activate: [], do_turn: [], done: [], automation: [], deactivate: [], wake: 0 };
  const events = [];

  for (let id = 0; id < 8; id++) {
    const pp = 0x40000000n + BigInt(id) * 0x1000n;
    const mp = 0x50000000n + BigInt(id) * 0x1000n;
    playerPtrs.set(id, new MockPtr(pp, mem));
    mgrPtrs.set(id, new MockPtr(mp, mem));
    mem.writeS32(pp + 0xd8n, id);
    mem.writeU8(pp + 0x288n, 0); // TurnActive = 0
    mem.writeU64(mp + 0x90n, pp); // manager->player
    isHumanMap.set(id, false);
    aiBusySubtask.set(id, -1);
  }

  function incAiProcessing() {
    mem.writeS32(TURN_MGR + 0x108n, mem.readS32(TURN_MGR + 0x108n) + 1);
  }
  function decAiProcessing() {
    // Exact 0x401890 behavior: decrement, and clamp to 0 if < 0
    let v = mem.readS32(TURN_MGR + 0x108n) - 1;
    if (v < 0) v = 0;
    mem.writeS32(TURN_MGR + 0x108n, v);
  }

  // Original GameCore implementations
  const originals = new Map([
    [(BASE + 0x44f00n).toString(), (id) => playerPtrs.get(id)],
    [(BASE + 0x2f9820n).toString(), (p) => isHumanMap.get(p.add(0xd8).readS32()) ? 1 : 0],
    [(BASE + 0xbf4d0n).toString(), () => new MockPtr(CACHE, mem)],
    [(BASE + 0x63d180n).toString(), () => localPlayerId],
    [(BASE + 0x4afb0n).toString(), () => { vanillaCalls.wake++; }],
    [(BASE + 0x4005b0n).toString(), (mgr) => {
      const id = mgr.add(0x90).readPointer().add(0xd8).readS32();
      vanillaCalls.begin_turn.push(id);
      incAiProcessing();
      decAiProcessing();
    }],
    [(BASE + 0x401050n).toString(), (mgr) => {
      const id = mgr.add(0x90).readPointer().add(0xd8).readS32();
      vanillaCalls.do_turn.push(id);
      // Simulate vanilla finishing subtasks
      aiBusySubtask.set(id, -1);
    }],
    [(BASE + 0x4012f0n).toString(), (mgr, _b) => {
      const id = mgr.add(0x90).readPointer().add(0xd8).readS32();
      vanillaCalls.activate.push(id);
      if (!isHumanMap.get(id)) {
        incAiProcessing();
        aiBusySubtask.set(id, 0);
      }
    }],
    [(BASE + 0x4015d0n).toString(), (mgr, _b) => {
      const id = mgr.add(0x90).readPointer().add(0xd8).readS32();
      vanillaCalls.deactivate.push(id);
      if (!isHumanMap.get(id)) {
        decAiProcessing();
        aiBusySubtask.set(id, -1);
      }
    }],
    [(BASE + 0x402c50n).toString(), (mgr) => {
      const id = mgr.add(0x90).readPointer().add(0xd8).readS32();
      vanillaCalls.done.push(id);
      return aiBusySubtask.get(id) === -1 ? 1 : 0;
    }],
    [(BASE + 0x5c4a0n).toString(), (p) => {
      vanillaCalls.automation.push(p.add(0xd8).readS32());
    }],
  ]);

  const replacements = new Map();
  const attachments = new Map();

  const ctx = {
    rpc: { exports: {} },
    send(ev) { events.push(ev); },
    ptr(v) { return new MockPtr(v, mem); },
    NULL: new MockPtr(0n, mem),
    Process: {
      getModuleByName(name) {
        if (name === 'GameCore_XP2_FinalRelease.dll') return { name, base: new MockPtr(BASE, mem), size: 0x1000000 };
        if (name === 'CivilizationVI.exe') return { name, base: new MockPtr(EXE_BASE, mem), size: 0x1000000 };
        throw new Error('Unknown module ' + name);
      },
      findModuleByName() { return null; },
      setExceptionHandler() {},
    },
    NativeFunction: function (addr) {
      const fn = originals.get(addr._val.toString()) || (() => 0);
      return (...args) => fn(...args);
    },
    NativeCallback: function (fn) { return fn; },
    Interceptor: {
      replace(addr, cb) { replacements.set(addr._val.toString(), cb); },
      attach(addr, cbs) {
        const k = addr._val.toString();
        if (!attachments.has(k)) attachments.set(k, []);
        attachments.get(k).push(cbs);
      },
    },
    Memory: { allocUtf8String: () => new MockPtr(0x60000000n, mem) },
    Date, Math, Map, Set, Array, Object, Number, String, Error, Uint8Array, BigInt, JSON,
  };

  vm.createContext(ctx);
  vm.runInContext(scriptSrc, ctx);

  function callHooked(rva, ...args) {
    const key = (BASE + BigInt(rva)).toString();
    const rep = replacements.get(key);
    if (rep) return rep(...args);
    const orig = originals.get(key);
    return orig ? orig(...args) : undefined;
  }

  function callSetTurnActive(id, activeBool, { autoDispatchLifecycle = false } = {}) {
    const pp = playerPtrs.get(id);
    const key = (BASE + 0x5de40n).toString();
    const valArg = new MockPtr(activeBool ? 1n : 0n, mem);
    // Exact GameCore order: onEnter sees OLD TurnActive (+0x288), then SetTurnActive writes NEW value,
    // then PlayerTurnActivated / PlayerTurnDeactivated runs activate() / deactivate().
    for (const cb of (attachments.get(key) || [])) {
      if (cb.onEnter) cb.onEnter([pp, valArg]);
    }
    mem.writeU8(pp._val + 0x288n, activeBool ? 1 : 0);
    if (autoDispatchLifecycle) {
      if (activeBool) callHooked(0x4012f0, mgrPtrs.get(id), 1);
      else callHooked(0x4015d0, mgrPtrs.get(id), 1);
    }
  }

  function triggerWorldTeardown() {
    const key = (BASE + 0x63e160n).toString();
    for (const cb of (attachments.get(key) || [])) {
      if (cb.onEnter) cb.onEnter([]);
    }
  }

  function aiProcessingCount() { return mem.readS32(TURN_MGR + 0x108n); }

  return {
    rpc: ctx.rpc.exports,
    mem,
    playerPtrs,
    mgrPtrs,
    vanillaCalls,
    events,
    callHooked,
    callSetTurnActive,
    triggerWorldTeardown,
    aiProcessingCount,
    incAiProcessing,
    setTurnActiveRaw(id, v) { mem.writeU8(playerPtrs.get(id)._val + 0x288n, v ? 1 : 0); },
    setLocalPlayer(lp) { localPlayerId = lp; },
  };
}

// =========================================================================
// Scenario 1: Normal post-arm external AI turn lifecycle (1:1 suppression)
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  assert.equal(h.aiProcessingCount(), 0);

  // Turn starts for Player 2 (Persia)
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0, 'activate() must be suppressed on post-arm turn');
  assert.equal(h.vanillaCalls.activate.length, 0);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, true);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 0, 'done() must hold turn until release()');

  h.callHooked(0x401050, h.mgrPtrs.get(2));
  assert.equal(h.vanillaCalls.do_turn.length, 0, 'do_turn() must be suppressed');

  h.rpc.release(2, 1);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 1, 'done() must return 1 after release()');

  h.callSetTurnActive(2, false, { autoDispatchLifecycle: true });
  assert.equal(h.vanillaCalls.deactivate.length, 0, 'deactivate() suppressed 1:1 with suppressed activate()');
  assert.equal(h.aiProcessingCount(), 0);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, false);
}

// =========================================================================
// Scenario 2: EXACT T143 23:57:40 Observer Mode mid-turn arm() race!
// Player 1 already ran vanilla activate() (+1) BEFORE arm(); then Player 1 ends turn.
// In v0.0.33, SetTurnActive(false) cleared native_pass BEFORE deactivate(), suppressing
// deactivate() and leaking turn_mgr+0x108 = 1 forever!
// =========================================================================
{
  const h = createHarness();
  // Before arm(): Player 1 is mid-turn (TurnActive=1, vanilla activate() already incremented +0x108 to 1)
  h.setTurnActiveRaw(1, true);
  h.incAiProcessing();
  assert.equal(h.aiProcessingCount(), 1);

  h.rpc.arm([0, 1, 2, 3], 1000);
  assert.equal(h.rpc.status().players['1'].native_pass, true);
  assert.equal(h.rpc.status().players['1'].suppressed_activate, false);

  // Player 1 runs vanilla do_turn & done, then SetTurnActive(1, false) followed by deactivate(1)
  h.callHooked(0x401050, h.mgrPtrs.get(1));
  assert.deepEqual(h.vanillaCalls.do_turn, [1], 'pre-arm P1 do_turn must run vanilla');
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(1)), 1);

  h.callSetTurnActive(1, false, { autoDispatchLifecycle: false });
  // CRITICAL: native_pass MUST still be true until deactivate() executes!
  assert.equal(h.rpc.status().players['1'].native_pass, true, 'SetTurnActive(false) must NOT clear native_pass before deactivate()');
  h.callHooked(0x4015d0, h.mgrPtrs.get(1), 1);

  assert.deepEqual(h.vanillaCalls.deactivate, [1], 'pre-arm P1 MUST execute vanilla deactivate()');
  assert.equal(h.aiProcessingCount(), 0, 'world->turn_mgr+0x108 MUST return to 0 (ZERO LEAK!)');
  assert.equal(h.rpc.status().players['1'].native_pass, false, 'native_pass cleared cleanly after deactivate()');

  // Immediately after, Player 2 starts and is cleanly taken over by external AI!
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, true);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 0);

  // Next turn, Player 1 starts and is NOW cleanly taken over by external AI!
  h.rpc.release(2, 1);
  h.callSetTurnActive(2, false, { autoDispatchLifecycle: true });
  h.callSetTurnActive(1, true, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0);
  assert.equal(h.rpc.status().players['1'].suppressed_activate, true);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(1)), 0);
}

// =========================================================================
// Scenario 3: Cross-thread 1-microsecond race where TurnActive flipped 0->1
// AFTER arm() read +0x288==0 and BEFORE armed=true (generation===0, native_pass===false)
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  // Simulate Player 1 having started before armed=true (generation stays 0, TurnActive=1, +0x108=1)
  h.setTurnActiveRaw(1, true);
  h.incAiProcessing();

  h.callHooked(0x401050, h.mgrPtrs.get(1)); // do_turn sees generation===0 -> late_pre_active_native_pass
  assert.deepEqual(h.vanillaCalls.do_turn, [1]);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(1)), 1);
  h.callSetTurnActive(1, false, { autoDispatchLifecycle: true });
  assert.deepEqual(h.vanillaCalls.deactivate, [1]);
  assert.equal(h.aiProcessingCount(), 0, 'cross-thread arm race must still balance +0x108 to 0');
}

// =========================================================================
// Scenario 4: Mid-SetTurnActive(false) race: arm() attaches AFTER TurnActive
// flipped 1->0 and 5 microseconds BEFORE deactivate(1) runs (+0x108 is still 1!)
// =========================================================================
{
  const h = createHarness();
  // P1 just set TurnActive=0, but deactivate(1) hasn't run yet so +0x108 == 1
  h.setTurnActiveRaw(1, false);
  h.incAiProcessing();
  h.rpc.arm([0, 1, 2, 3], 1000);
  assert.equal(h.rpc.status().players['1'].native_pass, false);
  assert.equal(h.rpc.status().players['1'].suppressed_activate, false);

  // 5 microseconds later, P1's deactivate(1) fires!
  h.callHooked(0x4015d0, h.mgrPtrs.get(1), 1);
  assert.deepEqual(h.vanillaCalls.deactivate, [1], 'unpaired deactivate() MUST pass through to vanilla');
  assert.equal(h.aiProcessingCount(), 0, 'mid-SetTurnActive(false) arm race MUST still decrement +0x108 to 0!');
}

// =========================================================================
// Scenario 5: fallbacknextturn(2, 1) -> full vanilla turn -> seamless return to external AI
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  h.rpc.fallbacknextturn(2, 1);

  // Turn N: P2 runs vanilla fallback turn
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 1, 'fallback turn runs vanilla activate (+1)');
  assert.equal(h.rpc.status().players['2'].native_pass, true);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, false);
  h.callHooked(0x401050, h.mgrPtrs.get(2));
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 1);
  h.callSetTurnActive(2, false, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0, 'fallback turn MUST run vanilla deactivate (-1) to return +0x108 to 0!');
  assert.equal(h.rpc.status().players['2'].native_pass, false);

  // Turn N+1: P2 seamlessly returns to external AI takeover!
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, true);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 0);
}

// =========================================================================
// Scenario 6: Mid-turn disarm() after suppressed_activate -> safe clamp at 0
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, true);

  h.rpc.disarm();
  assert.equal(h.rpc.status().armed, false);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 1, 'after disarm, vanilla done() finishes turn');
  h.callSetTurnActive(2, false, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0, '0x401890 safely clamps at 0 after mid-turn disarm');
}

// =========================================================================
// Scenario 7: begin_turn self-balance (suppressed vs vanilla)
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  h.callHooked(0x4005b0, h.mgrPtrs.get(2)); // suppressed
  assert.equal(h.aiProcessingCount(), 0);
  h.callHooked(0x4005b0, h.mgrPtrs.get(5)); // uncontrolled vanilla
  assert.equal(h.aiProcessingCount(), 0);
}

// =========================================================================
// Scenario 8: invalidate() cleans up armed, roGuardActive, native_pass, suppressed_activate
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  h.rpc.setreadonlyguard(true);
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: true });
  assert.equal(h.rpc.status().players['2'].suppressed_activate, true);

  h.triggerWorldTeardown();
  const st = h.rpc.status();
  assert.equal(st.armed, false);
  assert.ok(st.invalidated && st.invalidated.includes('World/cache teardown'));
  assert.equal(st.players['2'].suppressed_activate, false);
  assert.equal(st.players['2'].native_pass, false);
}

// =========================================================================
// Scenario 9: Post-arm done() polled BETWEEN SetTurnActive(true) and activate()
// Must still hold the turn (return 0) so Civ 6 does not end it before activate()!
// =========================================================================
{
  const h = createHarness();
  h.rpc.arm([0, 1, 2, 3], 1000);
  h.callSetTurnActive(2, true, { autoDispatchLifecycle: false });
  assert.equal(h.rpc.status().players['2'].suppressed_activate, false);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 0, 'done() must hold turn even before activate() runs');
  h.callHooked(0x4012f0, h.mgrPtrs.get(2), 1);
  assert.equal(h.rpc.status().players['2'].suppressed_activate, true);
  assert.equal(h.aiProcessingCount(), 0);
  h.rpc.release(2, 1);
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(2)), 1);
  h.callSetTurnActive(2, false, { autoDispatchLifecycle: true });
  assert.equal(h.aiProcessingCount(), 0);
}

// =========================================================================
// Scenario 10: arm() attaches right AFTER SetTurnActive(1, true) flipped +0x288=1,
// BEFORE activate(1) ran -> vanilla activate(+1), do_turn, done, deactivate(-1) all run!
// =========================================================================
{
  const h = createHarness();
  h.setTurnActiveRaw(1, true); // SetTurnActive(1, true) ran before arm(), activate(1) hasn't run yet
  assert.equal(h.aiProcessingCount(), 0);
  h.rpc.arm([0, 1, 2, 3], 1000);
  assert.equal(h.rpc.status().players['1'].native_pass, true);
  h.callHooked(0x4012f0, h.mgrPtrs.get(1), 1); // vanilla activate (+1)
  assert.equal(h.aiProcessingCount(), 1);
  h.callHooked(0x401050, h.mgrPtrs.get(1));
  assert.equal(h.callHooked(0x402c50, h.mgrPtrs.get(1)), 1);
  h.callSetTurnActive(1, false, { autoDispatchLifecycle: true }); // vanilla deactivate (-1)
  assert.equal(h.aiProcessingCount(), 0, 'pre-arm activate+deactivate pair must balance to 0');
  assert.equal(h.rpc.status().players['1'].native_pass, false);
}

console.log('ALL 10 NATIVE_CONTROL LIFECYCLE & COUNTER-BALANCE SCENARIOS PASSED!');
