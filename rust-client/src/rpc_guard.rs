//! Fail-closed local RPC firewall for the thin client.
//!
//! Guarantees the remote Cloud Brain server can NEVER:
//! - Execute arbitrary Lua/JS/shell code (`eval`, `exec`, `run_lua`, `shell`, file I/O)
//! - Attach to multiplayer games
//! - Control the local human player seat
//! - Write outside explicit `CIVAI_*` save properties or unmarked test saves
//! - Trigger test human auto-advance unless explicitly opted in locally

use serde_json::{json, Map, Value};
use std::sync::Mutex;

use crate::civ6_locator;
use crate::local_executors;
use crate::local_queries::{self, req_i32, req_i64, req_str};
use crate::local_spectator::SpectatorState;
use crate::native_hooks::{current_steam_build, NativeHooks, NativeHooksApi};
use crate::tuner::{Tuner, TunerExec};

pub const ALLOWED_RPC_METHODS: &[&str] = &[
    "game.context",
    "game.mark_session",
    "game.victory_status",
    "game.scoreboard",
    "game.human_session",
    "native.arm",
    "native.op",
    "snapshot.observe",
    "snapshot.query",
    "action.preflight",
    "action.execute",
    "action.execute_wave",
    "diplo.execute",
    "memory.get",
    "memory.cas_set",
    "spectator.push",
    "test.human_op",
];

pub const FORBIDDEN_RPC_METHODS: &[&str] = &[
    "eval",
    "exec",
    "run_lua",
    "execute_lua",
    "shell",
    "subprocess",
    "read_file",
    "write_file",
    "set_local_player",
    "switch_human",
];

pub const ALLOWED_NATIVE_OPS: &[&str] = &[
    "status",
    "pending_congress",
    "congress_receipt",
    "finish_congress_request",
    "pending_diplomacy",
    "pending_deals",
    "offered_deal_quotes",
    "release",
    "fallback_next_turn",
    "clear_grant",
    "disarm",
    "diplomacy_types_by_hash",
];

pub type RpcResult = Result<Value, (String, String)>;
pub type TunerFactory = Box<dyn Fn() -> Result<Box<dyn TunerExec>, String> + Send + Sync>;
pub type HooksFactory = Box<
    dyn Fn(u32, Vec<i32>, i32, bool, bool, bool, &str) -> Result<Box<dyn NativeHooksApi>, String>
        + Send
        + Sync,
>;
pub type PidFinder = Box<dyn Fn() -> Result<Vec<u32>, String> + Send + Sync>;

fn guard_err(msg: impl Into<String>) -> (String, String) {
    ("RPCGuardError".to_string(), msg.into())
}

fn val_err(msg: impl Into<String>) -> (String, String) {
    ("ValueError".to_string(), msg.into())
}

fn rt_err(msg: impl Into<String>) -> (String, String) {
    ("RuntimeError".to_string(), msg.into())
}

fn is_tuner_transport_err(m: &str) -> bool {
    m.contains("FireTuner socket")
        || m.contains("FireTuner timed out")
        || m.contains("FireTuner response timed out")
        || m.contains("FireTuner closed")
        || m.contains("Lua command completion unknown")
        || m.contains("FireTuner send")
        || m.contains("FireTuner connect")
        || m.contains("10054")
}

fn classify_err(msg: String) -> (String, String) {
    if msg.contains("Forbidden save property")
        || msg.contains("must be an integer")
        || msg.contains("must be a string")
        || msg.contains("Invalid ")
        || msg.contains("CivAI_")
        || msg.contains("Unknown ")
    {
        val_err(msg)
    } else {
        rt_err(msg)
    }
}

fn collect_native_bundle(hooks: &mut dyn NativeHooksApi) -> Result<Value, String> {
    let status = hooks.status()?;
    let pending_congress = hooks.pending_congress()?;
    let pending_diplomacy = hooks.pending_diplomacy()?;
    let pending_deals = hooks.pending_deals()?;
    let offered_deal_quotes = hooks.offered_deal_quotes()?;
    Ok(json!({
        "status": status,
        "pending_congress": pending_congress,
        "pending_diplomacy": pending_diplomacy,
        "pending_deals": pending_deals,
        "offered_deal_quotes": offered_deal_quotes,
    }))
}

fn collect_journal_memory_bundle(
    t: &mut dyn TunerExec,
    game_id: &str,
    human: i64,
) -> Option<Value> {
    if game_id.is_empty() {
        return None;
    }
    let mut m = Map::new();
    for key in ["CIVAI_DEAL_JOURNAL_V1", "CIVAI_DIPLOMACY_V1"] {
        if let Ok(v) = local_queries::memory_get(t, game_id, human, key) {
            m.insert(key.into(), v);
        }
    }
    if m.is_empty() {
        None
    } else {
        Some(Value::Object(m))
    }
}

fn attach_snapshot_bundles(
    snap: &mut Value,
    t: &mut dyn TunerExec,
    hooks: Option<&mut dyn NativeHooksApi>,
) -> Result<(), String> {
    let Some(obj) = snap.as_object_mut() else {
        return Ok(());
    };
    if let Some(h) = hooks {
        let nb = collect_native_bundle(h)?;
        obj.insert("_native_bundle".into(), nb);
    }
    let gid = obj
        .get("game_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if let Some(human) = obj.get("human_player_id").and_then(|v| v.as_i64()) {
        if let Some(mb) = collect_journal_memory_bundle(t, &gid, human) {
            obj.insert("_memory_bundle".into(), mb);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArmedHooksConfig {
    pid: u32,
    players: Vec<i32>,
    human: i32,
    diplomacy: bool,
    deals: bool,
    world_congress: bool,
}

struct RpcInner {
    hooks: Option<Box<dyn NativeHooksApi>>,
    hooks_cfg: Option<ArmedHooksConfig>,
    tuner: Option<Box<dyn TunerExec>>,
    human_player: Option<i32>,
}

pub struct ClientRPCHandler {
    pub spectator: Option<SpectatorState>,
    pub native_build: String,
    pub allow_test_human: bool,
    tuner_factory: TunerFactory,
    hooks_factory: HooksFactory,
    pid_finder: PidFinder,
    inner: Mutex<RpcInner>,
}

impl ClientRPCHandler {
    pub fn new(
        spectator: Option<SpectatorState>,
        native_build: Option<&str>,
        allow_test_human: bool,
    ) -> Self {
        Self::with_factories(
            spectator,
            native_build.unwrap_or(current_steam_build()),
            allow_test_human,
            Box::new(|| {
                let t = Tuner::connect_default()?;
                Ok(Box::new(t) as Box<dyn TunerExec>)
            }),
            Box::new(|pid, players, human, dip, deals, wc, build| {
                let h = NativeHooks::arm(pid, players, human, dip, deals, wc, build)?;
                Ok(Box::new(h) as Box<dyn NativeHooksApi>)
            }),
        )
    }

    pub fn with_factories(
        spectator: Option<SpectatorState>,
        native_build: &str,
        allow_test_human: bool,
        tuner_factory: TunerFactory,
        hooks_factory: HooksFactory,
    ) -> Self {
        Self {
            spectator,
            native_build: native_build.to_string(),
            allow_test_human,
            tuner_factory,
            hooks_factory,
            pid_finder: Box::new(civ6_locator::find_civ6_pids),
            inner: Mutex::new(RpcInner {
                hooks: None,
                hooks_cfg: None,
                tuner: None,
                human_player: None,
            }),
        }
    }

    #[cfg(test)]
    pub fn with_pid_finder_for_test(mut self, finder: PidFinder) -> Self {
        self.pid_finder = finder;
        self
    }

    pub fn set_hooks_for_test(&self, hooks: Box<dyn NativeHooksApi>) {
        let mut st = self.inner.lock().unwrap();
        st.hooks = Some(hooks);
        st.hooks_cfg = None;
    }

    fn ensure_tuner<'a>(&self, st: &'a mut RpcInner) -> Result<&'a mut dyn TunerExec, (String, String)> {
        if st.tuner.is_none() {
            let t = (self.tuner_factory)().map_err(rt_err)?;
            st.tuner = Some(t);
        }
        Ok(st.tuner.as_mut().unwrap().as_mut())
    }

    fn assert_single_player_and_nonhuman(
        &self,
        st: &mut RpcInner,
        player: Option<i32>,
    ) -> Result<Value, (String, String)> {
        if let Some(ref h) = st.hooks {
            h.check().map_err(rt_err)?;
        }
        let ctx = {
            let t = self.ensure_tuner(st)?;
            match local_queries::game_context(t) {
                Ok(v) => v,
                Err(e) => {
                    if let Some(ref h) = st.hooks {
                        h.check().map_err(rt_err)?;
                    }
                    if is_tuner_transport_err(&e) {
                        // Transparently heal a stale/idle FireTuner TCP socket before any read or
                        // write RPC runs (never replays any write; only re-reads game_context).
                        st.tuner = None;
                        std::thread::sleep(std::time::Duration::from_millis(150));
                        if let Some(ref h) = st.hooks {
                            h.check().map_err(rt_err)?;
                        }
                        let t2 = self.ensure_tuner(st)?;
                        match local_queries::game_context(t2) {
                            Ok(v2) => v2,
                            Err(e2) => {
                                st.tuner = None;
                                if let Some(ref h) = st.hooks {
                                    h.check().map_err(rt_err)?;
                                }
                                return Err(rt_err(e2));
                            }
                        }
                    } else {
                        return Err(rt_err(e));
                    }
                }
            }
        };
        if ctx.get("is_multiplayer").and_then(|v| v.as_bool()) == Some(true) {
            return Err(guard_err(
                "Multiplayer games are hard-blocked by thin-client policy",
            ));
        }
        let human = ctx
            .get("human")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| guard_err("Missing explicit local human player"))? as i32;
        st.human_player = Some(human);
        if let Some(p) = player {
            if p == human {
                return Err(guard_err(format!("Refusing RPC targeting human player {human}")));
            }
        }
        Ok(ctx)
    }

    pub fn handle(&self, method: &str, params: &Value) -> RpcResult {
        let name = method.trim();
        let empty = json!({});
        let args = if params.is_object() { params } else { &empty };

        if FORBIDDEN_RPC_METHODS.contains(&name) || !ALLOWED_RPC_METHODS.contains(&name) {
            return Err(guard_err(format!(
                "Blocked RPC method (not in allowlist): {name:?}"
            )));
        }

        if name == "spectator.push" {
            let Some(ref spec) = self.spectator else {
                return Ok(json!({"ok": false}));
            };
            let ev = args.get("event").cloned().unwrap_or_else(|| json!({}));
            return Ok(spec.push(&ev));
        }

        let mut st = self.inner.lock().unwrap();
        let mut res = self.dispatch(&mut st, name, args);
        let is_readonly_rpc = matches!(
            name,
            "snapshot.observe"
                | "snapshot.query"
                | "action.preflight"
                | "game.context"
                | "game.victory_status"
                | "game.scoreboard"
                | "game.human_session"
                | "memory.get"
        );
        if let Err((_, ref msg)) = res {
            if is_tuner_transport_err(msg) {
                st.tuner = None;
                if let Some(ref h) = st.hooks {
                    if let Err(ctx_err) = h.check() {
                        return Err(rt_err(ctx_err));
                    }
                }
                if is_readonly_rpc {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if let Some(ref h) = st.hooks {
                        if let Err(ctx_err) = h.check() {
                            return Err(rt_err(ctx_err));
                        }
                    }
                    res = self.dispatch(&mut st, name, args);
                    if let Err((_, ref msg2)) = res {
                        if is_tuner_transport_err(msg2) {
                            st.tuner = None;
                            if let Some(ref h) = st.hooks {
                                if let Err(ctx_err) = h.check() {
                                    return Err(rt_err(ctx_err));
                                }
                            }
                        }
                    }
                }
            }
        }
        res
    }

    fn dispatch(&self, st: &mut RpcInner, name: &str, args: &Value) -> RpcResult {
        // Pure in-memory Frida ops BEFORE touching FireTuner so disarm/status never fail if FireTuner dropped.
        if name == "native.op" {
            let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("");
            if !ALLOWED_NATIVE_OPS.contains(&op) {
                return Err(guard_err(format!("Blocked native sub-op: {op:?}")));
            }
            let human_cached = st.human_player;
            let Some(ref mut hooks) = st.hooks else {
                return Err(rt_err("Native hooks are not armed"));
            };
            return match op {
                "status" => hooks.status().map_err(rt_err),
                "pending_congress" => hooks.pending_congress().map_err(rt_err),
                "congress_receipt" => hooks.congress_receipt().map_err(rt_err),
                "finish_congress_request" => {
                    hooks.finish_congress_request().map_err(rt_err)?;
                    Ok(json!({"ok": true}))
                }
                "pending_diplomacy" => hooks.pending_diplomacy().map_err(rt_err),
                "pending_deals" => hooks.pending_deals().map_err(rt_err),
                "offered_deal_quotes" => hooks.offered_deal_quotes().map_err(rt_err),
                "release" => {
                    let player = req_i32(args.get("player"), "player").map_err(val_err)?;
                    if Some(player) == human_cached {
                        return Err(guard_err("Refusing to release human player"));
                    }
                    let generation = req_i64(args.get("generation"), "generation").map_err(val_err)?;
                    hooks.release(player, generation).map_err(rt_err)?;
                    Ok(json!({"ok": true}))
                }
                "fallback_next_turn" => {
                    let player = req_i32(args.get("player"), "player").map_err(val_err)?;
                    if Some(player) == human_cached {
                        return Err(guard_err("Refusing to fallback human player"));
                    }
                    let turns = args
                        .get("turns")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(1) as i32;
                    if !(1..=5).contains(&turns) {
                        return Err(val_err("turns must be between 1 and 5"));
                    }
                    hooks.fallback_next_turn(player, turns).map_err(rt_err)
                }
                "clear_grant" => {
                    hooks.clear_grant().map_err(rt_err)?;
                    Ok(json!({"ok": true}))
                }
                "disarm" => {
                    let res = hooks.disarm_only().map_err(rt_err);
                    st.hooks_cfg = None;
                    res
                }
                "diplomacy_types_by_hash" => {
                    let mut m = Map::new();
                    for (k, v) in hooks.diplomacy_types_by_hash() {
                        m.insert(k.to_string(), Value::String(v.clone()));
                    }
                    Ok(Value::Object(m))
                }
                _ => Err(guard_err(format!("Blocked native sub-op: {op:?}"))),
            };
        }

        match name {
            "game.context" => {
                let mut ctx = self.assert_single_player_and_nonhuman(st, None)?;
                if args.get("include_native").and_then(|v| v.as_bool()) == Some(true) {
                    if let Some(ref mut h) = st.hooks {
                        let nb = collect_native_bundle(h.as_mut()).map_err(rt_err)?;
                        if let Some(obj) = ctx.as_object_mut() {
                            obj.insert("_native_bundle".into(), nb);
                        }
                    }
                }
                Ok(ctx)
            }

            "game.mark_session" => {
                let ctx = self.assert_single_player_and_nonhuman(st, None)?;
                let gid = req_str(args.get("game_id"), "game_id").map_err(val_err)?;
                let map_mode = args
                    .get("map_mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("live");
                let quick_anim = args
                    .get("quick_anim")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let t = self.ensure_tuner(st)?;
                let mut res = local_queries::mark_session(t, gid, map_mode, quick_anim)
                    .map_err(classify_err)?;
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("turn".into(), ctx.get("turn").cloned().unwrap_or(Value::Null));
                    obj.insert("human".into(), ctx.get("human").cloned().unwrap_or(Value::Null));
                    obj.insert(
                        "players".into(),
                        ctx.get("players").cloned().unwrap_or_else(|| json!([])),
                    );
                }
                Ok(res)
            }

            "game.victory_status" => {
                let ctx = self.assert_single_player_and_nonhuman(st, None)?;
                let human = ctx["human"].as_i64().unwrap() as i32;
                let ctrl: Vec<i32> = args
                    .get("controlled_players")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_i64().map(|n| n as i32))
                            .filter(|&p| p != human)
                            .collect()
                    })
                    .unwrap_or_default();
                let t = self.ensure_tuner(st)?;
                local_queries::detect_game_victory(t, &ctrl, human).map_err(classify_err)
            }

            "game.scoreboard" => {
                let ctx = self.assert_single_player_and_nonhuman(st, None)?;
                let human = ctx["human"].as_i64().unwrap() as i32;
                let ctrl: Vec<i32> = args
                    .get("controlled_players")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_i64().map(|n| n as i32))
                            .filter(|&p| p != human)
                            .collect()
                    })
                    .unwrap_or_default();
                let t = self.ensure_tuner(st)?;
                let mut rows = local_queries::scoreboard_stats(t, &ctrl, human).map_err(classify_err)?;
                if let (Some(ref spec), Some(arr)) = (&self.spectator, rows.as_array_mut()) {
                    for row in arr {
                        if let Some(obj) = row.as_object_mut() {
                            if !obj.contains_key("civ_zh") {
                                let cz = spec.tr(obj.get("civ").and_then(|v| v.as_str()));
                                let id_s = obj.get("id").map(|v| v.to_string()).unwrap_or_default();
                                obj.insert(
                                    "civ_zh".into(),
                                    json!(if cz.is_empty() { format!("文明 {id_s}") } else { cz }),
                                );
                            }
                            if !obj.contains_key("leader_zh") {
                                let lz = spec.tr(obj.get("leader").and_then(|v| v.as_str()));
                                obj.insert("leader_zh".into(), json!(lz));
                            }
                        }
                    }
                }
                Ok(rows)
            }

            "game.human_session" => {
                self.assert_single_player_and_nonhuman(st, None)?;
                let t = self.ensure_tuner(st)?;
                local_queries::human_side_status(t).map_err(classify_err)
            }

            "native.arm" => {
                let ctx = self.assert_single_player_and_nonhuman(st, None)?;
                let human = ctx["human"].as_i64().unwrap() as i32;
                let players: Vec<i32> = args
                    .get("players")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_i64().map(|n| n as i32))
                            .collect()
                    })
                    .unwrap_or_default();
                if players.is_empty()
                    || players.iter().any(|&p| p == human || !(0..62).contains(&p))
                {
                    return Err(guard_err("Invalid AI target list for native.arm"));
                }
                let pids = (self.pid_finder)().map_err(rt_err)?;
                let pid = *pids
                    .first()
                    .ok_or_else(|| rt_err("CivilizationVI.exe process not found"))?;
                let dip = args.get("diplomacy").and_then(|v| v.as_bool()).unwrap_or(true);
                let deals = args.get("deals").and_then(|v| v.as_bool()).unwrap_or(true);
                let wc = args
                    .get("world_congress")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mut norm_players = players.clone();
                norm_players.sort_unstable();
                norm_players.dedup();
                let want_cfg = ArmedHooksConfig {
                    pid,
                    players: norm_players,
                    human,
                    diplomacy: dip,
                    deals,
                    world_congress: wc,
                };
                if st.hooks_cfg.as_ref() == Some(&want_cfg) {
                    if let Some(ref mut existing) = st.hooks {
                        let can_reuse = existing.check().is_ok()
                            && existing
                                .status()
                                .ok()
                                .map(|s| {
                                    s.get("armed").and_then(|v| v.as_bool()) == Some(true)
                                        && s.get("invalidated").map(|v| v.is_null()).unwrap_or(true)
                                        && s.get("human").and_then(|v| v.as_i64()) == Some(human as i64)
                                        && s.get("local").and_then(|v| v.as_i64()) == Some(human as i64)
                                })
                                .unwrap_or(false);
                        if can_reuse {
                            let _ = existing.clear_grant();
                            crate::diag::append_log(&format!(
                                "[native.arm] reusing live armed hooks (zero-gap reconnect, pid={pid}, players={players:?})"
                            ));
                            let mut dip_map = Map::new();
                            for (k, v) in existing.diplomacy_types_by_hash() {
                                dip_map.insert(k.to_string(), Value::String(v.clone()));
                            }
                            return Ok(json!({
                                "armed": true,
                                "reused": true,
                                "pid": pid,
                                "players": players,
                                "human": human,
                                "native_build": self.native_build,
                                "diplomacy_types_by_hash": Value::Object(dip_map),
                            }));
                        }
                    }
                }
                st.hooks_cfg = None;
                if let Some(mut old) = st.hooks.take() {
                    old.close();
                }
                // Release cached FireTuner socket so NativeHooks::arm can connect cleanly (Civ 6 single-client rule)
                st.tuner = None;
                let h = (self.hooks_factory)(
                    pid,
                    players.clone(),
                    human,
                    dip,
                    deals,
                    wc,
                    &self.native_build,
                )
                .map_err(rt_err)?;
                let mut dip_map = Map::new();
                for (k, v) in h.diplomacy_types_by_hash() {
                    dip_map.insert(k.to_string(), Value::String(v.clone()));
                }
                st.hooks = Some(h);
                st.hooks_cfg = Some(want_cfg);
                Ok(json!({
                    "armed": true,
                    "reused": false,
                    "pid": pid,
                    "players": players,
                    "human": human,
                    "native_build": self.native_build,
                    "diplomacy_types_by_hash": Value::Object(dip_map),
                }))
            }

            "snapshot.observe" => {
                let player = req_i32(args.get("player"), "player").map_err(val_err)?;
                self.assert_single_player_and_nonhuman(st, Some(player))?;
                let for_int = args
                    .get("for_interrupt")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                let mut snap = {
                    if let Some(b) = hooks.as_mut() {
                        let _ = b.set_readonly_guard(true);
                    }
                    let h = match hooks {
                        Some(b) => Some(&mut **b),
                        None => None,
                    };
                    let res = local_queries::snapshot_observe(t, h, player, for_int);
                    if let Some(b) = hooks.as_mut() {
                        let _ = b.set_readonly_guard(false);
                    }
                    res.map_err(classify_err)?
                };
                let h2: Option<&mut dyn NativeHooksApi> = match hooks {
                    Some(b) => Some(&mut **b),
                    None => None,
                };
                attach_snapshot_bundles(&mut snap, t, h2).map_err(rt_err)?;
                Ok(snap)
            }

            "snapshot.query" => {
                let qname = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let qparams = args.get("params").cloned().unwrap_or_else(|| json!({}));
                let pcheck = if qname == "deal_items" {
                    // Bilateral read-only working-deal readback (e.g. AI checking an outgoing deal offered
                    // to the human player via INCOMING on (human, ai)): require distinct parties and at
                    // least one nonhuman counterparty (so actor==human is only allowed when other!=human).
                    let a = qparams.get("actor").and_then(|v| v.as_i64()).map(|n| n as i32);
                    let o = qparams.get("other").and_then(|v| v.as_i64()).map(|n| n as i32);
                    match (a, o) {
                        (Some(av), Some(ov)) if av != ov => None,
                        _ => a,
                    }
                } else {
                    qparams
                        .get("actor")
                        .or_else(|| qparams.get("player"))
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32)
                };
                self.assert_single_player_and_nonhuman(st, pcheck)?;
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                if let Some(b) = hooks.as_mut() {
                    let _ = b.set_readonly_guard(true);
                }
                let h = match hooks {
                    Some(b) => Some(&mut **b),
                    None => None,
                };
                let res = local_queries::run_named_query(t, h, qname, &qparams);
                if let Some(b) = hooks.as_mut() {
                    let _ = b.set_readonly_guard(false);
                }
                res.map_err(classify_err)
            }

            "memory.get" => {
                let ctx = self.assert_single_player_and_nonhuman(st, None)?;
                let human = ctx["human"].as_i64().unwrap();
                let gid = req_str(args.get("game_id"), "game_id").map_err(val_err)?;
                let key = req_str(args.get("key"), "key").map_err(val_err)?;
                let t = self.ensure_tuner(st)?;
                local_queries::memory_get(t, gid, human, key).map_err(classify_err)
            }

            "memory.cas_set" => {
                let nhp = args.get("nonhuman_player").and_then(|v| v.as_i64());
                let ctx = self.assert_single_player_and_nonhuman(st, nhp.map(|n| n as i32))?;
                let human = ctx["human"].as_i64().unwrap();
                let gid = req_str(args.get("game_id"), "game_id").map_err(val_err)?;
                let key = req_str(args.get("key"), "key").map_err(val_err)?;
                let prev = args.get("previous").and_then(|v| v.as_str());
                let val = args.get("value").ok_or_else(|| val_err("Missing value"))?;
                let t = self.ensure_tuner(st)?;
                local_queries::memory_cas_set(t, gid, human, key, prev, val, nhp)
                    .map_err(classify_err)
            }

            "action.preflight" => {
                let meta = args
                    .get("state_meta")
                    .ok_or_else(|| val_err("Missing state_meta"))?;
                let pid = req_i32(meta.get("player_id"), "player_id").map_err(val_err)?;
                self.assert_single_player_and_nonhuman(st, Some(pid))?;
                let t = self.ensure_tuner(st)?;
                if let Some(actions) = args.get("actions").and_then(|v| v.as_array()) {
                    let map = local_executors::inspect_wave_actions(t, actions, meta)
                        .map_err(classify_err)?;
                    let mut out = Map::new();
                    for (k, v) in map {
                        out.insert(k.to_string(), v);
                    }
                    Ok(Value::Object(out))
                } else {
                    let action = args
                        .get("action")
                        .ok_or_else(|| val_err("Missing action"))?;
                    local_executors::inspect_request(t, action, meta).map_err(classify_err)
                }
            }

            "action.execute" => {
                if st.hooks.is_none() {
                    return Err(rt_err("Native hooks must be armed before executing actions"));
                }
                let meta = args
                    .get("state_meta")
                    .ok_or_else(|| val_err("Missing state_meta"))?;
                let pid = req_i32(meta.get("player_id"), "player_id").map_err(val_err)?;
                self.assert_single_player_and_nonhuman(st, Some(pid))?;
                let action = args
                    .get("action")
                    .ok_or_else(|| val_err("Missing action"))?;
                let action_id = req_str(args.get("action_id"), "action_id").map_err(val_err)?;
                let watch_gp = args
                    .get("watch_gp_works")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let settle_polls = args
                    .get("settle_polls")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let want_full = args
                    .get("want_full_snapshot")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                let h = hooks.as_mut().unwrap().as_mut();
                let mut res = local_executors::dispatch_single_action(
                    t, h, action, action_id, meta, watch_gp, settle_polls, want_full,
                )
                .map_err(classify_err)?;
                if want_full {
                    if let Some(last) = res
                        .get_mut("snapshots")
                        .and_then(|v| v.as_array_mut())
                        .and_then(|arr| arr.last_mut())
                    {
                        attach_snapshot_bundles(last, t, Some(h)).map_err(rt_err)?;
                    }
                }
                Ok(res)
            }

            "action.execute_wave" => {
                if st.hooks.is_none() {
                    return Err(rt_err("Native hooks must be armed before executing wave"));
                }
                let meta = args
                    .get("state_meta")
                    .ok_or_else(|| val_err("Missing state_meta"))?;
                let pid = req_i32(meta.get("player_id"), "player_id").map_err(val_err)?;
                self.assert_single_player_and_nonhuman(st, Some(pid))?;
                let items = args
                    .get("items")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| val_err("Missing items array"))?;
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                let h = hooks.as_mut().unwrap().as_mut();
                let mut res =
                    local_executors::dispatch_wave_batch(t, h, items, meta).map_err(classify_err)?;
                if let Some(final_snap) = res.get_mut("final_snapshot") {
                    if final_snap.is_object() {
                        attach_snapshot_bundles(final_snap, t, Some(h)).map_err(rt_err)?;
                    }
                }
                Ok(res)
            }

            "diplo.execute" => {
                if st.hooks.is_none() {
                    return Err(rt_err("Native hooks must be armed before diplo dispatch"));
                }
                let dparams = args.get("params").cloned().unwrap_or_else(|| json!({}));
                let p_id = dparams
                    .get("actor")
                    .or_else(|| dparams.get("player"))
                    .and_then(|v| v.as_i64())
                    .map(|n| n as i32);
                self.assert_single_player_and_nonhuman(st, p_id)?;
                let subop = req_str(args.get("subop"), "subop").map_err(val_err)?;
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                let h = hooks.as_mut().unwrap().as_mut();
                local_executors::execute_diplo_or_congress(t, h, subop, &dparams)
                    .map_err(classify_err)
            }

            "test.human_op" => {
                if !self.allow_test_human {
                    return Err(guard_err(
                        "test.human_op is disabled (launch client with --allow-test-human-advance for test worlds)",
                    ));
                }
                let ctx = self.assert_single_player_and_nonhuman(st, None)?;
                let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("");
                let mut hparams = args
                    .get("params")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                hparams.insert("human".into(), ctx["human"].clone());
                let t = self.ensure_tuner(st)?;
                local_executors::execute_test_human_op(t, op, &Value::Object(hparams))
                    .map_err(classify_err)
            }

            _ => Err(guard_err(format!("Unhandled RPC method: {name:?}"))),
        }
    }

    pub fn close(&self) {
        let mut st = self.inner.lock().unwrap();
        let hooks = st.hooks.take();
        st.hooks_cfg = None;
        st.tuner = None;
        st.human_player = None;
        if let Some(mut h) = hooks {
            h.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    struct MockTuner {
        ctx: Value,
        states: BTreeMap<i32, String>,
    }

    impl TunerExec for MockTuner {
        fn states(&self) -> &BTreeMap<i32, String> {
            &self.states
        }
        fn execute_with_timeout(
            &mut self,
            code: &str,
            _context: &str,
            _timeout: Option<Duration>,
        ) -> Result<Vec<String>, String> {
            if code.contains("is_multiplayer") {
                return Ok(vec![format!("CIVAI_JSON|{}", self.ctx)]);
            }
            if code.contains("victory_progress") {
                return Ok(vec![
                    r#"CIVAI_JSON|[{"id":1,"civ":"CIVILIZATION_AUSTRALIA","leader":"科廷","score":80}]"#.into(),
                ]);
            }
            Ok(vec![])
        }
    }

    struct MockHooks {
        disarmed: Arc<AtomicUsize>,
        closed: Arc<AtomicUsize>,
        dip_hashes: HashMap<u32, String>,
    }

    impl NativeHooksApi for MockHooks {
        fn world_congress(&self) -> bool { false }
        fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.dip_hashes }
        fn check(&self) -> Result<(), String> { Ok(()) }
        fn status(&mut self) -> Result<Value, String> {
            Ok(json!({"local": 0, "grant": null, "players": {"1": {"armed": true}}}))
        }
        fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(1) }
        fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
        fn clear_grant(&mut self) -> Result<(), String> { Ok(()) }
        fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
        fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
        fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
        fn congress_receipt(&mut self) -> Result<Value, String> { Ok(Value::Null) }
        fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
        fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
        fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
        fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
        fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
        fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
        fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
        fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
        fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
        fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
        fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
        fn disarm_only(&mut self) -> Result<Value, String> {
            self.disarmed.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"armed": false}))
        }
        fn close(&mut self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn make_guard(is_mp: bool, allow_test_human: bool) -> (ClientRPCHandler, SpectatorState) {
        let mut zm = HashMap::new();
        zm.insert("CIVILIZATION_AUSTRALIA".into(), "澳大利亚".into());
        zm.insert("VICTORY_TECHNOLOGY".into(), "科技胜利".into());
        let spec = SpectatorState::new(Some(zm), false);
        let ctx = json!({
            "game_id": "CivAI_test_world",
            "turn": 10,
            "human": 0,
            "is_multiplayer": is_mp,
            "players": [
                {"id": 0, "human": true, "active": false, "alive": true, "score": 50},
                {"id": 1, "human": false, "active": true, "alive": true, "score": 80},
            ],
        });
        let g = ClientRPCHandler::with_factories(
            Some(spec.clone()),
            current_steam_build(),
            allow_test_human,
            Box::new(move || {
                Ok(Box::new(MockTuner {
                    ctx: ctx.clone(),
                    states: BTreeMap::new(),
                }))
            }),
            Box::new(|_, _, _, _, _, _, _| Err("not expected".into())),
        );
        (g, spec)
    }

    #[test]
    fn firewall_blocks_forbidden_multiplayer_human_seat_and_arbitrary_keys() {
        let (guard, spec) = make_guard(false, false);
        for bad in FORBIDDEN_RPC_METHODS.iter().chain(&["arbitrary_op", ""]) {
            let err = guard.handle(bad, &json!({"code": "os.execute('calc')"})).unwrap_err();
            assert_eq!(err.0, "RPCGuardError");
        }

        // Multiplayer hard-blocked
        let (mp_guard, _) = make_guard(true, false);
        let err = mp_guard.handle("game.context", &json!({})).unwrap_err();
        assert_eq!(err.0, "RPCGuardError");
        assert!(err.1.contains("Multiplayer"));

        // Human seat hard-blocked
        let dis = Arc::new(AtomicUsize::new(0));
        let cls = Arc::new(AtomicUsize::new(0));
        guard.set_hooks_for_test(Box::new(MockHooks {
            disarmed: dis,
            closed: cls,
            dip_hashes: HashMap::new(),
        }));
        assert!(guard.handle("snapshot.observe", &json!({"player": 0})).unwrap_err().1.contains("human player 0"));
        assert!(guard.handle("native.arm", &json!({"players": [0, 1]})).unwrap_err().1.contains("Invalid AI target"));
        assert!(guard
            .handle("action.execute_wave", &json!({"items": [], "state_meta": {"player_id": 0, "human_player_id": 0, "turn": 10, "game_id": "CivAI_test_world"}}))
            .unwrap_err()
            .1
            .contains("human player 0"));
        // Populate cached human player via game.context then test native.op release targeting human
        let ctx_plain = guard.handle("game.context", &json!({})).unwrap();
        assert!(ctx_plain.get("_native_bundle").is_none());
        let ctx_bundled = guard
            .handle("game.context", &json!({"include_native": true}))
            .unwrap();
        let nb = ctx_bundled
            .get("_native_bundle")
            .and_then(|v| v.as_object())
            .expect("include_native=true must attach _native_bundle");
        assert!(nb.contains_key("status"));
        assert!(nb.contains_key("pending_congress"));
        assert!(nb.contains_key("pending_diplomacy"));
        assert!(nb.contains_key("pending_deals"));
        assert!(nb.contains_key("offered_deal_quotes"));
        assert!(guard.handle("native.op", &json!({"op": "release", "player": 0, "generation": 1})).unwrap_err().1.contains("human"));

        // test.human_op disabled by default, requires CivAI_ prefix when enabled
        assert!(guard
            .handle("test.human_op", &json!({"op": "advance_human_turn", "params": {"game_id": "CivAI_x", "turn": 10}}))
            .unwrap_err()
            .1
            .contains("disabled"));
        let (g2, _) = make_guard(false, true);
        let err2 = g2
            .handle("test.human_op", &json!({"op": "advance_human_turn", "params": {"game_id": "normal_save", "turn": 10}}))
            .unwrap_err();
        assert_eq!(err2.0, "ValueError");
        assert!(err2.1.contains("CivAI_"));

        // spectator.push + memory.get key allowlist + scoreboard zh translation
        let res = guard
            .handle("spectator.push", &json!({"event": {"kind": "victory", "victory": {"won": true, "turn": 159, "victory_type": "VICTORY_TECHNOLOGY", "winners": [{"civilization": "CIVILIZATION_AUSTRALIA", "leader": "科廷"}]}}}))
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        let snap = spec.snapshot();
        assert_eq!(snap["victory"]["victory_zh"], "科技胜利");
        assert_eq!(snap["victory"]["winners"][0]["civ_zh"], "澳大利亚");

        let merr = guard
            .handle("memory.get", &json!({"game_id": "CivAI_test_world", "key": "ARBITRARY_KEY"}))
            .unwrap_err();
        assert_eq!(merr.0, "ValueError");
        assert!(merr.1.contains("Forbidden save property"));

        let sb = guard.handle("game.scoreboard", &json!({"controlled_players": [1]})).unwrap();
        assert_eq!(sb[0]["civ_zh"], "澳大利亚");
        assert_eq!(sb[0]["leader_zh"], "科廷");

        // Bilateral read-only deal_items allows actor==human when other is a distinct nonhuman AI,
        // while still blocking actor==human on single-actor queries or self-targeting deal_items.
        assert!(guard
            .handle("snapshot.query", &json!({"query": "trade_peers", "params": {"actor": 0}}))
            .unwrap_err()
            .1
            .contains("human player 0"));
        assert!(guard
            .handle("snapshot.query", &json!({"query": "deal_items", "params": {"actor": 0, "other": 0}}))
            .unwrap_err()
            .1
            .contains("human player 0"));
        let deal_err = guard
            .handle("snapshot.query", &json!({"query": "deal_items", "params": {"direction": "INCOMING", "actor": 0, "other": 4}}))
            .unwrap_err();
        assert_ne!(deal_err.0, "RPCGuardError", "deal_items (human, ai) must pass RPCGuard");
    }

    #[test]
    fn native_op_disarm_skips_firetuner_and_close_is_idempotent() {
        let dis = Arc::new(AtomicUsize::new(0));
        let cls = Arc::new(AtomicUsize::new(0));
        let guard = ClientRPCHandler::with_factories(
            None,
            crate::native_hooks::CURRENT_STEAM_BUILD,
            false,
            Box::new(|| Err("tuner down".into())),
            Box::new(|_, _, _, _, _, _, _| Err("unused".into())),
        );
        guard.set_hooks_for_test(Box::new(MockHooks {
            disarmed: Arc::clone(&dis),
            closed: Arc::clone(&cls),
            dip_hashes: HashMap::new(),
        }));
        let res = guard.handle("native.op", &json!({"op": "disarm"})).unwrap();
        assert_eq!(res, json!({"armed": false}));
        assert_eq!(dis.load(Ordering::SeqCst), 1);

        guard.close();
        guard.close();
        assert_eq!(cls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stale_firetuner_socket_self_heals_on_precheck_and_readonly_timeout() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_c = Arc::clone(&connects);
        struct FlakyTuner {
            conn_id: usize,
            states: BTreeMap<i32, String>,
        }
        impl TunerExec for FlakyTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.states
            }
            fn execute_with_timeout(
                &mut self,
                code: &str,
                _ctx: &str,
                _timeout: Option<Duration>,
            ) -> Result<Vec<String>, String> {
                if self.conn_id == 1 {
                    return Err("FireTuner closed the socket".to_string());
                }
                if code.contains("is_multiplayer") {
                    return Ok(vec![
                        r#"CIVAI_JSON|{"game_id":"g1","turn":10,"human":0,"is_multiplayer":false,"players":[{"id":0,"human":true},{"id":1,"human":false}]}"#.into(),
                    ]);
                }
                if code.contains("victory_progress") {
                    if self.conn_id == 2 {
                        return Err("FireTuner response timed out".to_string());
                    }
                    return Ok(vec![
                        r#"CIVAI_JSON|[{"id":1,"civ":"CIVILIZATION_MAORI","leader":"库佩","score":50}]"#.into(),
                    ]);
                }
                Ok(vec![])
            }
        }

        let guard = ClientRPCHandler::with_factories(
            None,
            crate::native_hooks::CURRENT_STEAM_BUILD,
            false,
            Box::new(move || {
                let id = connects_c.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Box::new(FlakyTuner {
                    conn_id: id,
                    states: BTreeMap::new(),
                }))
            }),
            Box::new(|_, _, _, _, _, _, _| Err("unused".into())),
        );
        // Conn #1 fails game_context with "FireTuner closed" -> self-heals to Conn #2 ->
        // Conn #2 fails scoreboard with "FireTuner response timed out" -> self-heals to Conn #3 -> succeeds!
        let sb = guard.handle("game.scoreboard", &json!({"controlled_players": [1]})).unwrap();
        assert_eq!(sb[0]["id"], json!(1));
        assert_eq!(connects.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn native_arm_reuses_live_hooks_without_teardown_and_rearms_when_needed() {
        use std::sync::atomic::AtomicBool;

        struct ReusableHooks {
            human: i32,
            armed: Arc<AtomicBool>,
            invalidated: Arc<AtomicBool>,
            cleared_grants: Arc<AtomicUsize>,
            closed: Arc<AtomicUsize>,
            dip_hashes: HashMap<u32, String>,
        }
        impl NativeHooksApi for ReusableHooks {
            fn world_congress(&self) -> bool { true }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.dip_hashes }
            fn check(&self) -> Result<(), String> {
                if self.invalidated.load(Ordering::SeqCst) {
                    Err("NativeContextChanged: teardown".into())
                } else {
                    Ok(())
                }
            }
            fn status(&mut self) -> Result<Value, String> {
                Ok(json!({
                    "armed": self.armed.load(Ordering::SeqCst),
                    "human": self.human,
                    "local": self.human,
                    "invalidated": if self.invalidated.load(Ordering::SeqCst) { json!("teardown") } else { Value::Null },
                }))
            }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(1) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> {
                self.cleared_grants.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(Value::Null) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> {
                self.armed.store(false, Ordering::SeqCst);
                Ok(json!({"armed": false}))
            }
            fn close(&mut self) {
                self.closed.fetch_add(1, Ordering::SeqCst);
            }
        }

        let arm_calls = Arc::new(AtomicUsize::new(0));
        let closed_calls = Arc::new(AtomicUsize::new(0));
        let cleared_grants = Arc::new(AtomicUsize::new(0));
        let armed_flag = Arc::new(AtomicBool::new(true));
        let invalidated_flag = Arc::new(AtomicBool::new(false));

        let arm_calls_c = Arc::clone(&arm_calls);
        let closed_c = Arc::clone(&closed_calls);
        let cleared_c = Arc::clone(&cleared_grants);
        let armed_c = Arc::clone(&armed_flag);
        let inv_c = Arc::clone(&invalidated_flag);

        let ctx = json!({
            "game_id": "CivAI_obs_1",
            "turn": 143,
            "human": -1,
            "is_multiplayer": false,
            "players": [
                {"id": 0, "human": false, "active": false, "alive": true},
                {"id": 1, "human": false, "active": false, "alive": true},
                {"id": 2, "human": false, "active": true, "alive": true},
            ],
        });

        let guard = ClientRPCHandler::with_factories(
            None,
            current_steam_build(),
            false,
            Box::new(move || {
                Ok(Box::new(MockTuner {
                    ctx: ctx.clone(),
                    states: BTreeMap::new(),
                }))
            }),
            Box::new(move |_pid, _players, human, _dip, _deals, _wc, _build| {
                arm_calls_c.fetch_add(1, Ordering::SeqCst);
                armed_c.store(true, Ordering::SeqCst);
                inv_c.store(false, Ordering::SeqCst);
                let mut dh = HashMap::new();
                dh.insert(42, "DIPLOACTION_OPEN_BORDERS".to_string());
                Ok(Box::new(ReusableHooks {
                    human,
                    armed: Arc::clone(&armed_c),
                    invalidated: Arc::clone(&inv_c),
                    cleared_grants: Arc::clone(&cleared_c),
                    closed: Arc::clone(&closed_c),
                    dip_hashes: dh,
                }))
            }),
        )
        .with_pid_finder_for_test(Box::new(|| Ok(vec![49864])));

        // 1. First native.arm attaches fresh hooks.
        let r1 = guard
            .handle("native.arm", &json!({"players": [0, 1, 2], "diplomacy": true, "deals": true, "world_congress": true}))
            .unwrap();
        assert_eq!(r1["armed"], json!(true));
        assert_eq!(r1["reused"], json!(false));
        assert_eq!(arm_calls.load(Ordering::SeqCst), 1);
        assert_eq!(closed_calls.load(Ordering::SeqCst), 0);

        // 2. Reconnect native.arm with same config (even different player order) reuses in place:
        //    ZERO old.close(), ZERO re-arm gap, clears stale grants.
        let r2 = guard
            .handle("native.arm", &json!({"players": [2, 0, 1], "diplomacy": true, "deals": true, "world_congress": true}))
            .unwrap();
        assert_eq!(r2["armed"], json!(true));
        assert_eq!(r2["reused"], json!(true));
        assert_eq!(r2["diplomacy_types_by_hash"]["42"], json!("DIPLOACTION_OPEN_BORDERS"));
        assert_eq!(arm_calls.load(Ordering::SeqCst), 1);
        assert_eq!(closed_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cleared_grants.load(Ordering::SeqCst), 1);

        // 3. Changing controlled player set tears down and re-arms cleanly.
        let r3 = guard
            .handle("native.arm", &json!({"players": [0, 1], "diplomacy": true, "deals": true, "world_congress": true}))
            .unwrap();
        assert_eq!(r3["reused"], json!(false));
        assert_eq!(arm_calls.load(Ordering::SeqCst), 2);
        assert_eq!(closed_calls.load(Ordering::SeqCst), 1);

        // 4. After explicit disarm, next native.arm does NOT reuse; it re-arms cleanly.
        guard.handle("native.op", &json!({"op": "disarm"})).unwrap();
        let r4 = guard
            .handle("native.arm", &json!({"players": [0, 1], "diplomacy": true, "deals": true, "world_congress": true}))
            .unwrap();
        assert_eq!(r4["reused"], json!(false));
        assert_eq!(arm_calls.load(Ordering::SeqCst), 3);
        assert_eq!(closed_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn native_control_script_passes_pre_active_ai_turns_to_prevent_counter_leak() {
        let js = include_str!("../../assets/hooks/native_control.js");
        assert!(
            js.contains("native_pass:active") && js.contains("arm_pre_active_native_pass"),
            "native_control.js must let already-active AI turns finish natively to avoid leaking turn_mgr+0x108"
        );
        assert!(
            js.contains("if(s&&controlled(id)&&s.suppressed_activate)")
                && js.contains("deactivateOrig(manager,arg1)"),
            "deactivate() must ONLY be suppressed 1:1 when activate() was suppressed"
        );
        assert!(
            js.contains("late_barrier:true") && js.contains("late_pre_active_native_pass"),
            "arm() and turn hooks must close cross-thread pre-arm race windows"
        );
        assert!(
            js.contains("ai_processing_count:readAiProcessingCount()"),
            "native_control.js status() should expose read-only ai_processing_count telemetry"
        );
        // Verify behavioral simulator passes all 10 adversarial race scenarios when node is available
        let sim_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("test_native_control_lifecycle.mjs");
        assert!(sim_path.exists(), "behavioral lifecycle simulator missing");
        if let Ok(out) = std::process::Command::new("node").arg(&sim_path).output() {
            assert!(
                out.status.success(),
                "native_control.js lifecycle simulator failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
