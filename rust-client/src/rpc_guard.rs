//! Fail-closed local RPC firewall for the thin client.
//!
//! Guarantees the remote Cloud Brain server can NEVER:
//! - Execute arbitrary Lua/JS/shell code (`eval`, `exec`, `run_lua`, `shell`, file I/O)
//! - Attach to multiplayer games
//! - Control the local human player seat
//! - Write outside explicit `CIVAI_*` save properties or unmarked test saves
//! - Trigger test human auto-advance unless explicitly opted in locally

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
    "turn.finish",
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
    dyn Fn(u32, Vec<i32>, i32, bool, bool, bool, &str, &mut dyn TunerExec) -> Result<Box<dyn NativeHooksApi>, String>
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

fn snapshot_opts_from_args<'a>(
    args: &'a Value,
    default_mode: &'a str,
) -> local_queries::SnapshotOptions<'a> {
    let for_interrupt = args
        .get("for_interrupt")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let snap_mode = args
        .get("snap_mode")
        .and_then(|v| v.as_str())
        .unwrap_or(default_mode);
    let delta_map = args
        .get("delta_map")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let known_map_seq = args
        .get("known_map_seq")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    local_queries::SnapshotOptions {
        for_interrupt,
        snap_mode,
        delta_map,
        known_map_seq,
    }
}

fn collect_memory_bundle_multi(
    t: &mut dyn TunerExec,
    game_id: &str,
    human: i64,
    extra_player_key: Option<&str>,
) -> Option<Value> {
    if game_id.is_empty() {
        return None;
    }
    let mut keys = vec!["CIVAI_DEAL_JOURNAL_V1", "CIVAI_DIPLOMACY_V1"];
    if let Some(pk) = extra_player_key {
        keys.push(pk);
    }
    if let Ok(m) = local_queries::memory_get_multi(t, game_id, human, &keys) {
        if !m.is_empty() {
            return Some(Value::Object(m));
        }
    }
    let mut m = Map::new();
    for key in keys {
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
    enrich_spec: Option<&Value>,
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
    let human_opt = obj.get("human_player_id").and_then(|v| v.as_i64());
    let actor_opt = obj.get("player_id").and_then(|v| v.as_i64());
    if let Some(human) = human_opt {
        let pkey_owned = enrich_spec
            .and_then(|v| v.as_object())
            .filter(|spec| {
                spec.get("include_player_memory")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
            .and_then(|_| actor_opt)
            .filter(|&actor| !gid.is_empty() && actor != human)
            .map(|actor| format!("CIVAI_MEMORY_V1_PLAYER_{actor}"));
        if let Some(mb) =
            collect_memory_bundle_multi(t, &gid, human, pkey_owned.as_deref())
        {
            obj.insert("_memory_bundle".into(), mb);
        }
    }
    if let (Some(spec), Some(actor), Some(human)) = (
        enrich_spec.and_then(|v| v.as_object()),
        actor_opt,
        human_opt,
    ) {
        if !gid.is_empty() && actor != human {
            let known_players: Vec<(i64, bool, bool)> = obj
                .get("known_players")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|kp| {
                            let id = kp.get("id").and_then(|v| v.as_i64())?;
                            let at_war = kp.get("at_war").and_then(|v| v.as_bool()).unwrap_or(false);
                            let can_peace = kp
                                .get("can_make_peace")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            Some((id, at_war, can_peace))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !known_players.is_empty() {
                let mut ebundle = Map::new();
                let ctrl_set: HashSet<i64> = spec
                    .get("controlled_players")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_i64()).collect())
                    .unwrap_or_default();
                let native_peer_del = spec
                    .get("native_peer_delegations")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                // 1. trade_peers (GameCore_Tuner, needed to know turn_active + target list)
                let peer_ids: Vec<i64> = known_players
                    .iter()
                    .map(|(id, _, _)| *id)
                    .filter(|id| *id != actor && *id < 62)
                    .collect();
                let mut trade_peers_val: Option<Value> = None;
                if !peer_ids.is_empty() {
                    let tp_params = json!({
                        "game_id": gid,
                        "human": human,
                        "actor": actor,
                        "peers": peer_ids,
                    });
                    if let Ok(tp_res) =
                        local_queries::run_named_query(t, None, "trade_peers", &tp_params)
                    {
                        trade_peers_val = Some(tp_res.clone());
                        ebundle.insert(
                            "trade_peers".into(),
                            json!({"params": tp_params, "result": tp_res}),
                        );
                    }
                }

                // 2. Build params for all InGame enrichment queries and run them in ONE InGame call.
                let dparams_opt = spec
                    .get("request_types")
                    .filter(|v| v.is_object())
                    .and_then(|req_types| {
                        let rivals: Vec<i64> = known_players
                            .iter()
                            .map(|(id, _, _)| *id)
                            .filter(|id| ctrl_set.contains(id) || *id == human)
                            .collect();
                        let rival_set: HashSet<i64> = rivals.iter().copied().collect();
                        let native_rivals: Vec<i64> = if native_peer_del {
                            known_players
                                .iter()
                                .map(|(id, _, _)| *id)
                                .filter(|id| !rival_set.contains(id) && (0..62).contains(id))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        if !rivals.is_empty() || !native_rivals.is_empty() {
                            Some(json!({
                                "actor": actor,
                                "human": human,
                                "rivals": rivals,
                                "native_rivals": native_rivals,
                                "request_types": req_types,
                            }))
                        } else {
                            None
                        }
                    });
                let known_ids: Vec<i64> = known_players.iter().map(|(id, _, _)| *id).collect();
                let ec_params = json!({
                    "game_id": gid,
                    "human": human,
                    "actor": actor,
                    "known_ids": known_ids,
                });
                let include_human_session = known_players.iter().any(|(id, _, _)| *id == human);
                let hs_params = json!({"actor": actor, "human": human});
                let inc_terms = spec
                    .get("include_trade_terms")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let at_params_opt = if inc_terms {
                    trade_peers_val.as_ref().and_then(|tp| {
                        let turn_active = tp
                            .get("turn_active")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if !turn_active {
                            return None;
                        }
                        let war_map: std::collections::HashMap<i64, (bool, bool)> = known_players
                            .iter()
                            .map(|(id, w, cp)| (*id, (*w, *cp)))
                            .collect();
                        let targets: Vec<i64> = tp
                            .get("peers")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|p| p.get("player").and_then(|v| v.as_i64()))
                                    .filter(|pid| {
                                        war_map
                                            .get(pid)
                                            .map(|(w, cp)| !*w || *cp)
                                            .unwrap_or(false)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if targets.is_empty() {
                            None
                        } else {
                            Some(json!({
                                "game_id": gid,
                                "human": human,
                                "actor": actor,
                                "targets": targets,
                            }))
                        }
                    })
                } else {
                    None
                };

                if let Ok(ig_bundle) = local_queries::run_enrichment_ig_bundle(
                    t,
                    &gid,
                    human,
                    actor,
                    dparams_opt.as_ref(),
                    Some(&ec_params),
                    include_human_session,
                    at_params_opt.as_ref(),
                ) {
                    if let (Some(dp), Some(dres)) =
                        (dparams_opt.as_ref(), ig_bundle.get("diplomacy_details"))
                    {
                        ebundle.insert(
                            "diplomacy_details".into(),
                            json!({"params": dp, "result": dres}),
                        );
                    }
                    if let Some(ec_res) = ig_bundle.get("enacted_contracts") {
                        ebundle.insert(
                            "enacted_contracts".into(),
                            json!({"params": ec_params, "result": ec_res}),
                        );
                    }
                    if include_human_session {
                        if let Some(hs_res) = ig_bundle.get("human_deal_session") {
                            ebundle.insert(
                                "human_deal_session".into(),
                                json!({"params": hs_params, "result": hs_res}),
                            );
                        }
                    }
                    if let (Some(atp), Some(at_res)) = (
                        at_params_opt.as_ref(),
                        ig_bundle.get("available_trade_terms"),
                    ) {
                        ebundle.insert(
                            "available_trade_terms".into(),
                            json!({"params": atp, "result": at_res}),
                        );
                    }
                }

                if !ebundle.is_empty() {
                    obj.insert("_enrichment_bundle".into(), Value::Object(ebundle));
                }
            }
        }
    }
    Ok(())
}

fn translate_scoreboard_rows(spectator: Option<&SpectatorState>, rows: &mut Value) {
    if let (Some(spec), Some(arr)) = (spectator, rows.as_array_mut()) {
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
}

fn attach_turn_rollover_extras(
    ctx: &mut Value,
    args: &Value,
    t: &mut dyn TunerExec,
    spectator: Option<&SpectatorState>,
) {
    let cur_turn = ctx.get("turn").and_then(|v| v.as_i64()).unwrap_or(0);
    let human = match ctx.get("human").and_then(|v| v.as_i64()) {
        Some(h) => h as i32,
        None => return,
    };
    let ctrl: Vec<i32> = args
        .get("controlled_players")
        .or_else(|| args.get("wait_next_players"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_i64().map(|n| n as i32))
                .filter(|&p| p != human)
                .collect()
        })
        .unwrap_or_default();
    if let Some(sb_gt) = args
        .get("include_scoreboard_if_turn_gt")
        .and_then(|v| v.as_i64())
    {
        if cur_turn > sb_gt {
            if let Ok(mut rows) = local_queries::scoreboard_stats(t, &ctrl, human) {
                translate_scoreboard_rows(spectator, &mut rows);
                if let Some(obj) = ctx.as_object_mut() {
                    obj.insert("_scoreboard".into(), rows);
                }
            }
        }
    }
    if let Some(v_gt) = args
        .get("include_victory_if_turn_gt")
        .and_then(|v| v.as_i64())
    {
        if cur_turn > v_gt {
            if let Ok(v) = local_queries::detect_game_victory(t, &ctrl, human) {
                if let Some(obj) = ctx.as_object_mut() {
                    obj.insert("_victory_status".into(), v);
                }
            }
        }
    }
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

/// Every named read, including each part of a cross-context query, checks
/// the live game scope before its first instruction. No remote code input.
struct ScopedQuery<'a> {
    inner: &'a mut dyn TunerExec,
    human: i64,
}

impl TunerExec for ScopedQuery<'_> {
    fn states(&self) -> &std::collections::BTreeMap<i32, String> {
        self.inner.states()
    }

    fn execute_with_timeout(
        &mut self,
        code: &str,
        context: &str,
        timeout: Option<Duration>,
    ) -> Result<Vec<String>, String> {
        let guarded = format!(
            "assert(not GameConfiguration.IsAnyMultiplayer(), 'Single player only');\
             assert(Game.GetLocalPlayer()=={}, 'Human changed');\n{code}",
            self.human,
        );
        self.inner.execute_with_timeout(&guarded, context, timeout)
    }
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
            Box::new(|pid, players, human, dip, deals, wc, build, tuner| {
                let h = NativeHooks::arm(pid, players, human, dip, deals, wc, build, tuner)?;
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

    // Only for ScopedQuery and memory calls (including cache hits), which
    // assert live single-player and exact local seat in the same execution.
    // Memory calls also verify save identity. No write retry on I/O loss.
    fn inline_scope(&self, st: &mut RpcInner, actor: Option<i64>) -> Result<i64, (String, String)> {
        let human = match st.human_player {
            Some(id) if st.tuner.is_some() => {
                if let Some(ref h) = st.hooks {
                    h.check().map_err(rt_err)?;
                }
                i64::from(id)
            }
            _ => self.assert_single_player_and_nonhuman(st, None)?["human"]
                .as_i64()
                .ok_or_else(|| guard_err("Missing explicit local human player"))?,
        };
        if actor == Some(human) {
            return Err(guard_err(format!("Refusing RPC targeting human player {human}")));
        }
        Ok(human)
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
                if args.get("include_scoreboard_if_turn_gt").is_some()
                    || args.get("include_victory_if_turn_gt").is_some()
                {
                    let t = self.ensure_tuner(st)?;
                    attach_turn_rollover_extras(&mut ctx, args, t, self.spectator.as_ref());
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
                translate_scoreboard_rows(self.spectator.as_ref(), &mut rows);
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
                // Civ 6 accepts one FireTuner connection. Keep the verified socket
                // across precheck, binding and subsequent RPCs.
                let tuner = self.ensure_tuner(st)?;
                let h = (self.hooks_factory)(
                    pid,
                    players.clone(),
                    human,
                    dip,
                    deals,
                    wc,
                    &self.native_build,
                    tuner,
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
                let snap_opts = snapshot_opts_from_args(args, "full_w1");
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let enrich_spec = args.get("enrich_spec").filter(|v| v.is_object());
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
                    let res = local_queries::snapshot_observe_ex(t, h, player, snap_opts);
                    if let Some(b) = hooks.as_mut() {
                        let _ = b.set_readonly_guard(false);
                    }
                    res.map_err(classify_err)?
                };
                if let Some(b) = hooks.as_mut() {
                    let _ = b.set_readonly_guard(true);
                }
                let h2: Option<&mut dyn NativeHooksApi> = match hooks {
                    Some(b) => Some(&mut **b),
                    None => None,
                };
                let bundle_res = attach_snapshot_bundles(&mut snap, t, h2, enrich_spec);
                if let Some(b) = hooks.as_mut() {
                    let _ = b.set_readonly_guard(false);
                }
                bundle_res.map_err(rt_err)?;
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
                let human = self.inline_scope(st, pcheck.map(i64::from))?;
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                if let Some(b) = hooks.as_mut() {
                    let _ = b.set_readonly_guard(true);
                }
                let h = match hooks {
                    Some(b) => Some(&mut **b),
                    None => None,
                };
                let mut scoped = ScopedQuery { inner: t, human };
                let res = local_queries::run_named_query(&mut scoped, h, qname, &qparams);
                if let Some(b) = hooks.as_mut() {
                    let _ = b.set_readonly_guard(false);
                }
                res.map_err(classify_err)
            }

            "memory.get" => {
                let human = self.inline_scope(st, None)?;
                let gid = req_str(args.get("game_id"), "game_id").map_err(val_err)?;
                let key = req_str(args.get("key"), "key").map_err(val_err)?;
                let t = self.ensure_tuner(st)?;
                local_queries::memory_get(t, gid, human, key).map_err(classify_err)
            }

            "memory.cas_set" => {
                let nhp = args.get("nonhuman_player").and_then(|v| v.as_i64());
                let human = self.inline_scope(st, nhp)?;
                let gid = req_str(args.get("game_id"), "game_id").map_err(val_err)?;
                let key = req_str(args.get("key"), "key").map_err(val_err)?;
                if key.starts_with("CIVAI_MEMORY_V1_PLAYER_")
                    && !nhp.is_some_and(|actor| actor != human && actor >= 0 && key == format!("CIVAI_MEMORY_V1_PLAYER_{actor}"))
                {
                    return Err(guard_err("Memory key must match the nonhuman player"));
                }
                let prev = args.get("previous").and_then(|v| v.as_str());
                let val = args.get("value").ok_or_else(|| val_err("Missing value"))?;
                let t = self.ensure_tuner(st)?;
                local_queries::memory_cas_set(t, gid, human, key, prev, val, nhp)
                    .map_err(classify_err)
            }

            "turn.finish" => {
                if st.hooks.is_none() {
                    return Err(rt_err("Native hooks must be armed before turn.finish"));
                }
                let player = req_i32(args.get("player"), "player").map_err(val_err)?;
                let generation = req_i64(args.get("generation"), "generation").map_err(val_err)?;
                let pre_ctx = self.assert_single_player_and_nonhuman(st, Some(player))?;
                let human = pre_ctx["human"].as_i64().unwrap();
                let pre_turn = pre_ctx.get("turn").and_then(|v| v.as_i64()).unwrap_or(0);
                // Check ownership BEFORE writing the journal. Release alone is too late:
                // an old finish can otherwise overwrite a newer turn's memory.
                let status = st.hooks.as_mut().unwrap().status().map_err(rt_err)?;
                let lease = &status["players"][player.to_string()];
                if status["armed"] != true || !status["invalidated"].is_null()
                    || generation <= 0 || lease["generation"].as_i64() != Some(generation)
                    || lease["released"] != false || lease["native_pass"] == true
                {
                    return Err(guard_err("Stale or inactive turn.finish lease"));
                }
                let mut stored_val: Value = Value::Null;
                if let Some(mw) = args.get("memory_write").and_then(|v| v.as_object()) {
                    let gid = req_str(mw.get("game_id"), "memory_write.game_id").map_err(val_err)?;
                    let key = req_str(mw.get("key"), "memory_write.key").map_err(val_err)?;
                    if key != format!("CIVAI_MEMORY_V1_PLAYER_{player}") {
                        return Err(guard_err(format!("Forbidden save property in turn.finish: {key:?}")));
                    }
                    let nhp = mw
                        .get("nonhuman_player")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(player as i64);
                    if nhp != player as i64 || nhp == human {
                        return Err(guard_err("Invalid nonhuman_player in turn.finish memory_write"));
                    }
                    let prev = mw.get("previous").and_then(|v| v.as_str());
                    let val = mw
                        .get("value")
                        .ok_or_else(|| val_err("Missing memory_write.value"))?;
                    let t = self.ensure_tuner(st)?;
                    stored_val =
                        local_queries::memory_cas_set(t, gid, human, key, prev, val, Some(nhp))
                            .map_err(classify_err)?;
                }
                if let Some(ref mut h) = st.hooks {
                    h.release(player, generation).map_err(rt_err)?;
                }
                let wait_ms = args
                    .get("wait_next_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    .min(1500);
                let wait_players: HashSet<i64> = args
                    .get("wait_next_players")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_i64()).collect())
                    .unwrap_or_default();
                let mut next_ctx = Value::Null;
                if wait_ms > 0 {
                    let deadline = Instant::now() + Duration::from_millis(wait_ms);
                    loop {
                        std::thread::sleep(Duration::from_millis(25));
                        if let Some(ref h) = st.hooks {
                            h.check().map_err(rt_err)?;
                        }
                        if st.tuner.is_none() {
                            st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                        }
                        let RpcInner { tuner, hooks, .. } = st;
                        let t = tuner.as_mut().unwrap().as_mut();
                        let Ok(mut c) = local_queries::game_context(t) else {
                            break;
                        };
                        let nb_opt = match hooks.as_mut() {
                            Some(h) => collect_native_bundle(h.as_mut()).ok(),
                            None => None,
                        };
                        let c_turn = c.get("turn").and_then(|v| v.as_i64()).unwrap_or(pre_turn);
                        let human_act = c
                            .get("players")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter().any(|p| {
                                    p.get("human").and_then(|v| v.as_bool()) == Some(true)
                                        && p.get("active").and_then(|v| v.as_bool()) == Some(true)
                                })
                            })
                            .unwrap_or(false);
                        let next_ai_ready = c
                            .get("players")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter().any(|p| {
                                    let pid = p.get("id").and_then(|v| v.as_i64()).unwrap_or(-1);
                                    if pid == player as i64
                                        || p.get("active").and_then(|v| v.as_bool()) != Some(true)
                                        || (!wait_players.is_empty() && !wait_players.contains(&pid))
                                    {
                                        return false;
                                    }
                                    if let Some(ref nb) = nb_opt {
                                        let lease = nb
                                            .get("status")
                                            .and_then(|s| s.get("players"))
                                            .and_then(|pm| pm.get(&pid.to_string()));
                                        if let Some(l) = lease {
                                            let rel = l
                                                .get("released")
                                                .and_then(|v| v.as_bool())
                                                .unwrap_or(false);
                                            let lg = l
                                                .get("generation")
                                                .and_then(|v| v.as_i64())
                                                .unwrap_or(0);
                                            let ag = l
                                                .get("activated_generation")
                                                .and_then(|v| v.as_i64())
                                                .unwrap_or(0);
                                            return !rel && lg > 0 && ag == lg;
                                        }
                                    }
                                    true
                                })
                            })
                            .unwrap_or(false);
                        if let Some(nb) = nb_opt {
                            if let Some(obj) = c.as_object_mut() {
                                obj.insert("_native_bundle".into(), nb);
                            }
                        }
                        if next_ai_ready || human_act || c_turn > pre_turn || Instant::now() >= deadline {
                            attach_turn_rollover_extras(&mut c, args, t, self.spectator.as_ref());
                            next_ctx = c;
                            break;
                        }
                    }
                }
                Ok(json!({
                    "ok": true,
                    "stored": stored_val,
                    "released": true,
                    "next_context": next_ctx,
                }))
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
                let do_preflight = args
                    .get("preflight")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let enrich_spec = args.get("enrich_spec").filter(|v| v.is_object());
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                let h = hooks.as_mut().unwrap().as_mut();
                if do_preflight {
                    let pf = local_executors::inspect_request(t, action, meta)
                        .map_err(classify_err)?;
                    if pf.get("blocked").and_then(|v| v.as_bool()).unwrap_or(false) {
                        return Ok(json!({"blocked": true, "preflight": pf}));
                    }
                }
                let snap_opts = snapshot_opts_from_args(args, "fast_wave");
                let mut res = local_executors::dispatch_single_action_ex(
                    t, h, action, action_id, meta, watch_gp, settle_polls, want_full, snap_opts,
                )
                .map_err(classify_err)?;
                if want_full {
                    if let Some(last) = res
                        .get_mut("snapshots")
                        .and_then(|v| v.as_array_mut())
                        .and_then(|arr| arr.last_mut())
                    {
                        if enrich_spec.is_some() {
                            let _ = h.set_readonly_guard(true);
                        }
                        let bres = attach_snapshot_bundles(last, t, Some(h), enrich_spec);
                        if enrich_spec.is_some() {
                            let _ = h.set_readonly_guard(false);
                        }
                        bres.map_err(rt_err)?;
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
                let enrich_spec = args.get("enrich_spec").filter(|v| v.is_object());
                if st.tuner.is_none() {
                    st.tuner = Some((self.tuner_factory)().map_err(rt_err)?);
                }
                let RpcInner { tuner, hooks, .. } = st;
                let t = tuner.as_mut().unwrap().as_mut();
                let h = hooks.as_mut().unwrap().as_mut();
                let snap_opts = snapshot_opts_from_args(args, "fast_wave");
                let mut res = local_executors::dispatch_wave_batch_ex(
                    t, h, items, meta, snap_opts,
                )
                .map_err(classify_err)?;
                if let Some(final_snap) = res.get_mut("final_snapshot") {
                    if final_snap.is_object() {
                        if enrich_spec.is_some() {
                            let _ = h.set_readonly_guard(true);
                        }
                        let bres = attach_snapshot_bundles(final_snap, t, Some(h), enrich_spec);
                        if enrich_spec.is_some() {
                            let _ = h.set_readonly_guard(false);
                        }
                        bres.map_err(rt_err)?;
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
            Box::new(|_, _, _, _, _, _, _, _| Err("not expected".into())),
        );
        (g, spec)
    }

    #[test]
    fn named_queries_check_the_live_scope_in_every_context() {
        struct ReadProbe(BTreeMap<i32, String>, usize);
        impl TunerExec for ReadProbe {
            fn states(&self) -> &BTreeMap<i32, String> { &self.0 }
            fn execute_with_timeout(&mut self, code: &str, context: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                assert!(code.starts_with("assert(not GameConfiguration.IsAnyMultiplayer()"));
                assert!(code.contains("assert(Game.GetLocalPlayer()==3,"));
                assert!(code.ends_with("print(42)"));
                self.1 += 1;
                Ok(vec![context.into()])
            }
        }
        let mut probe = ReadProbe(BTreeMap::new(), 0);
        let mut scoped = ScopedQuery { inner: &mut probe, human: 3 };
        assert_eq!(scoped.execute_gc("print(42)").unwrap(), vec!["GameCore_Tuner"]);
        assert_eq!(scoped.execute("print(42)", "InGame").unwrap(), vec!["InGame"]);
        assert_eq!(probe.1, 2);
    }

    #[test]
    fn memory_scope_coalesces_context_but_checks_every_access_and_never_replays_writes() {
        struct MemoryTuner {
            states: BTreeMap<i32, String>,
            calls: Arc<AtomicUsize>,
        }
        impl TunerExec for MemoryTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.states }
            fn execute_with_timeout(&mut self, code: &str, _: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                let index = self.calls.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    assert!(code.contains("is_multiplayer"));
                    return Ok(vec![r#"CIVAI_JSON|{"human":0,"is_multiplayer":false}"#.into()]);
                }
                assert!(code.contains("Game.GetLocalPlayer()==0"));
                assert!(code.contains("assert(not GameConfiguration.IsAnyMultiplayer()"));
                assert!(code.contains("CIVAI_TEST_ID") && code.contains("CivAI_scope_test"));
                if index == 1 {
                    return Ok(vec![r#"CIVAI_JSON|{"value":"before"}"#.into()]);
                }
                if index == 2 {
                    assert!(code.contains("CIVAI_PROP_HIT"));
                    return Ok(vec!["CIVAI_PROP_HIT".into()]);
                }
                assert!(code.contains("not Players[1]:IsHuman()"));
                assert!(code.contains("Concurrent save-state update"));
                assert!(code.contains("Save-state readback mismatch"));
                Err("Connection reset by peer".into())
            }
        }
        let (guard, _) = make_guard(false, false);
        let calls = Arc::new(AtomicUsize::new(0));
        guard.inner.lock().unwrap().tuner = Some(Box::new(MemoryTuner {
            states: BTreeMap::new(), calls: calls.clone(),
        }));
        let mut args = json!({"game_id":"CivAI_scope_test","key":"CIVAI_MEMORY_V1_PLAYER_1",
            "value":"after","previous":"before","nonhuman_player":0});
        for _ in 0..2 {
            assert_eq!(guard.handle("memory.get", &args).unwrap(), json!("before"));
        }
        assert_eq!(guard.handle("memory.cas_set", &args).unwrap_err().0, "RPCGuardError");
        args["nonhuman_player"] = json!(1);
        assert!(guard.handle("memory.cas_set", &args).unwrap_err().1.contains("reset"));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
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
            Box::new(|_, _, _, _, _, _, _, _| Err("unused".into())),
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
            Box::new(|_, _, _, _, _, _, _, _| Err("unused".into())),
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
            Box::new(move |_pid, _players, human, _dip, _deals, _wc, _build, _tuner| {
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

    #[test]
    fn turn_finish_enforces_firewall_and_coalesces_release_and_next_context() {
        struct FinishHooks {
            releases: Arc<Mutex<Vec<(i32, i64)>>>,
            dip_hashes: HashMap<u32, String>,
        }
        impl NativeHooksApi for FinishHooks {
            fn world_congress(&self) -> bool { false }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.dip_hashes }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> {
                Ok(json!({
                    "armed": true,
                    "human": 0,
                    "local": 0,
                    "grant": null,
                    "players": {
                        "1": {"armed": true, "generation": 5, "activated_generation": 5, "released": !self.releases.lock().unwrap().is_empty()},
                        "2": {"armed": true, "generation": 6, "activated_generation": 6, "released": false},
                    }
                }))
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
            fn release(&mut self, player: i32, generation: i64) -> Result<(), String> {
                self.releases.lock().unwrap().push((player, generation));
                Ok(())
            }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({"armed": false})) }
            fn close(&mut self) {}
        }

        struct FinishTuner {
            states: BTreeMap<i32, String>,
            ctx_calls: Arc<AtomicUsize>,
        }
        impl TunerExec for FinishTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.states }
            fn execute_with_timeout(&mut self, code: &str, _: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                if code.contains("is_multiplayer") {
                    let n = self.ctx_calls.fetch_add(1, Ordering::SeqCst);
                    let active_p2 = n >= 1;
                    return Ok(vec![format!(
                        "CIVAI_JSON|{}",
                        json!({
                            "game_id": "CivAI_fin_test",
                            "turn": 12,
                            "human": 0,
                            "is_multiplayer": false,
                            "players": [
                                {"id": 0, "human": true, "active": false, "alive": true},
                                {"id": 1, "human": false, "active": !active_p2, "alive": true},
                                {"id": 2, "human": false, "active": active_p2, "alive": true},
                            ]
                        })
                    )]);
                }
                if code.contains("CIVAI_MEMORY_V1_PLAYER_1") && code.contains("SetProperty") {
                    return Ok(vec![r#"CIVAI_JSON|{"stored":"{\"ok\":1}"}"#.into()]);
                }
                if code.contains("victory_progress") {
                    return Ok(vec![r#"CIVAI_JSON|[{"id":1,"civ":"CIVILIZATION_AUSTRALIA","leader":"科廷","score":99}]"#.into()]);
                }
                Ok(vec![])
            }
        }

        let releases = Arc::new(Mutex::new(Vec::new()));
        let ctx_calls = Arc::new(AtomicUsize::new(0));
        let mut zm = HashMap::new();
        zm.insert("CIVILIZATION_AUSTRALIA".into(), "澳大利亚".into());
        let spec = SpectatorState::new(Some(zm), false);
        let c_clone = ctx_calls.clone();
        let guard = ClientRPCHandler::with_factories(
            Some(spec),
            current_steam_build(),
            false,
            Box::new(move || Ok(Box::new(FinishTuner { states: BTreeMap::new(), ctx_calls: c_clone.clone() }))),
            Box::new(|_, _, _, _, _, _, _, _| Err("not expected".into())),
        );
        guard.set_hooks_for_test(Box::new(FinishHooks {
            releases: releases.clone(),
            dip_hashes: HashMap::new(),
        }));

        // 1. Firewall rejects human player seat and forbidden property keys.
        let err_h = guard.handle("turn.finish", &json!({"player": 0, "generation": 1})).unwrap_err();
        assert_eq!(err_h.0, "RPCGuardError");
        let err_k = guard
            .handle(
                "turn.finish",
                &json!({
                    "player": 1,
                    "generation": 5,
                    "memory_write": {
                        "game_id": "CivAI_fin_test",
                        "key": "CIVAI_TEST_ID",
                        "previous": null,
                        "value": "evil",
                        "nonhuman_player": 1
                    }
                }),
            )
            .unwrap_err();
        assert_eq!(err_k.0, "RPCGuardError");
        assert!(releases.lock().unwrap().is_empty());

        for (generation, key) in [(4, "CIVAI_MEMORY_V1_PLAYER_1"), (5, "CIVAI_MEMORY_V1_PLAYER_2")] {
            let err = guard.handle("turn.finish", &json!({
                "player": 1, "generation": generation,
                "memory_write": {"game_id":"CivAI_fin_test","key":key,"value":"unexpected","nonhuman_player":1}
            })).unwrap_err();
            assert_eq!(err.0, "RPCGuardError");
        }
        assert!(releases.lock().unwrap().is_empty());

        // 2. Happy path: releases p1 and returns next_context with p2 active + _native_bundle.
        let res = guard
            .handle(
                "turn.finish",
                &json!({
                    "player": 1,
                    "generation": 5,
                    "wait_next_players": [1, 2],
                    "wait_next_ms": 200
                }),
            )
            .unwrap();
        assert_eq!(res["released"], json!(true));
        assert_eq!(*releases.lock().unwrap(), vec![(1, 5)]);
        assert!(res["next_context"]["_native_bundle"]["status"]["armed"].as_bool() == Some(true));

        let repeated = guard.handle("turn.finish", &json!({"player":1, "generation":5})).unwrap_err();
        assert_eq!(repeated.0, "RPCGuardError");
        assert_eq!(*releases.lock().unwrap(), vec![(1, 5)]);

        // 3. game.context rollover piggybacks _scoreboard ONLY when turn > threshold.
        let ctx_same = guard
            .handle(
                "game.context",
                &json!({"include_native": true, "controlled_players": [1, 2], "include_scoreboard_if_turn_gt": 12}),
            )
            .unwrap();
        assert!(ctx_same.get("_scoreboard").is_none());
        let ctx_adv = guard
            .handle(
                "game.context",
                &json!({"include_native": true, "controlled_players": [1, 2], "include_scoreboard_if_turn_gt": 11}),
            )
            .unwrap();
        assert_eq!(ctx_adv["_scoreboard"][0]["civ_zh"], json!("澳大利亚"));
    }
}
