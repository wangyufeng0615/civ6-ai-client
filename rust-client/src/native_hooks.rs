//! Fail-closed Frida native hook runner (`frida-core.lib` C FFI) for verified Civilization VI builds.
//!
//! 100% behavioral parity with `native_hooks.py`:
//! - Never touches the local human player or multiplayer games.
//! - Verifies `GameCore_XP2_FinalRelease.dll` + `CivilizationVI.exe` SHA-256, image size, and
//!   in-memory entry bytes before loading any interceptor script.
//! - New game patches ship as signed probe-pack profiles (`asset_pack`) without rebuilding the binary.
//! - Guarantees bounded disarm + script unload + session detach on exit or disconnect.

use regex::{Captures, Regex};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr, CString};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::asset_loader::read_asset_text;
use crate::civ6_locator::sha256_file;
use crate::tuner::{Tuner, TunerExec};

pub const CURRENT_STEAM_BUILD: &str = "steam-26595377";
pub const STEAM_BUILDS: &[&str] = &["steam-26407122", "steam-26595377"];

const FRIDA_DEVICE_TYPE_LOCAL: c_int = 0;
const FRIDA_SCRIPT_RUNTIME_QJS: c_int = 1;

/// A profile is spliced into Frida source by `remap_source`, so every address and pinned byte
/// string in it must be pure hex: anything else could break out of the JS literal and inject
/// code into the game. Checked even for signed probe-pack profiles.
pub(crate) fn is_safe_profile(v: &Value) -> bool {
    let is_addr = |s: &str| {
        s.len() > 2 && s.len() <= 18 && s.starts_with("0x") && s[2..].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let is_hex = |s: &str| s.len() <= 4096 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let Some(obj) = v.as_object() else { return false };
    let map_ok = |key: &str, val_ok: &dyn Fn(&str) -> bool| match obj.get(key) {
        None => true,
        Some(m) => m.as_object().is_some_and(|m| {
            m.iter().all(|(k, v)| is_addr(k) && v.as_str().is_some_and(val_ok))
        }),
    };
    let congress_wait_ok = match (
        obj.get("congress_segment_wait_rva"),
        obj.get("congress_segment_wait_bytes"),
    ) {
        (None, None) => true,
        (Some(rva), Some(hex)) => {
            rva.as_u64().is_some()
                && hex
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() % 2 == 0 && is_hex(s))
        }
        _ => false,
    };
    map_ok("address_map", &is_addr) && map_ok("check_bytes", &is_hex) && congress_wait_ok
}

/// The Civ 6 build the hooks target: the built-in default, unless a signed probe pack moved it
/// to a newer game patch.
pub fn current_steam_build() -> &'static str {
    crate::asset_pack::current_build_override().unwrap_or(CURRENT_STEAM_BUILD)
}

/// Builds with a verified profile: compiled in, or shipped in a signed probe pack.
pub fn is_verified_build(native_build: &str) -> bool {
    STEAM_BUILDS.contains(&native_build) || crate::asset_pack::has_profile(native_build)
}

pub fn resolve_build_profile(native_build: &str) -> Result<Value, String> {
    if is_verified_build(native_build) {
        let text = read_asset_text(&format!("hooks/profiles/{native_build}.json"))?;
        return serde_json::from_str(text)
            .map_err(|e| format!("Invalid profile {native_build}: {e}"));
    }
    Err(format!("Unsupported Steam Civ 6 build profile: {native_build:?}"))
}

/// Rewrite hook GameCore RVAs and pinned check bytes for the verified build profile.
pub fn remap_source(source: &str, profile: &Value) -> Result<String, String> {
    if profile.get("address_map").is_some() && !is_safe_profile(profile) {
        return Err("Native profile contains non-hex values".to_string());
    }
    let Some(moved_obj) = profile.get("address_map").and_then(|v| v.as_object()) else {
        return Ok(source.to_string());
    };
    let checks = profile.get("check_bytes").and_then(|v| v.as_object());
    let check_pair = Regex::new(r"(0x[0-9a-f]{5,})(\s*,\s*')([0-9a-f]*)(')").unwrap();

    let mut missing_bytes: Vec<String> = Vec::new();
    for cap in check_pair.captures_iter(source) {
        let addr = &cap[1];
        let existing_hex = &cap[3];
        if !existing_hex.is_empty() {
            let has = checks.and_then(|c| c.get(addr)).is_some();
            if !has && !missing_bytes.contains(&addr.to_string()) {
                missing_bytes.push(addr.to_string());
            }
        }
    }
    if !missing_bytes.is_empty() {
        missing_bytes.sort();
        return Err(format!(
            "Pinned bytes missing for this build: {}",
            missing_bytes.join(", ")
        ));
    }

    let step1 = check_pair.replace_all(source, |cap: &Captures| {
        let addr = &cap[1];
        let sep = &cap[2];
        let existing = &cap[3];
        let quote = &cap[4];
        let repl_hex = if existing.is_empty() {
            ""
        } else {
            checks
                .and_then(|c| c.get(addr))
                .and_then(|v| v.as_str())
                .unwrap_or("")
        };
        format!("{addr}{sep}{repl_hex}{quote}")
    });

    let image = profile
        .get("image_size")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "Profile missing image_size".to_string())?;
    let addr_re = Regex::new(r"0x[0-9a-f]{5,}").unwrap();
    let mut missing_addrs: HashSet<String> = HashSet::new();
    for m in addr_re.find_iter(&step1) {
        let lit = m.as_str();
        if let Ok(val) = u64::from_str_radix(&lit[2..], 16) {
            if val < image && !moved_obj.contains_key(lit) {
                missing_addrs.insert(lit.to_string());
            }
        }
    }
    if !missing_addrs.is_empty() {
        let mut sorted: Vec<String> = missing_addrs.into_iter().collect();
        sorted.sort();
        return Err(format!(
            "Hook addresses not ported to this build: {}",
            sorted.join(", ")
        ));
    }

    let remapped = addr_re.replace_all(&step1, |cap: &Captures| {
        let lit = &cap[0];
        if let Ok(val) = u64::from_str_radix(&lit[2..], 16) {
            if val < image {
                if let Some(mapped) = moved_obj.get(lit).and_then(|v| v.as_str()) {
                    return mapped.to_string();
                }
            }
        }
        lit.to_string()
    });
    Ok(remapped.into_owned())
}

// --- Frida-core C FFI ---

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *const c_char,
}

extern "C" {
    fn frida_init();
    fn frida_unref(obj: *mut c_void);
    fn frida_device_manager_new() -> *mut c_void;
    fn frida_device_manager_get_device_by_type_sync(
        mgr: *mut c_void,
        dtype: c_int,
        timeout: c_int,
        cancellable: *mut c_void,
        error: *mut *mut GError,
    ) -> *mut c_void;
    fn frida_device_attach_sync(
        dev: *mut c_void,
        pid: c_uint,
        options: *mut c_void,
        cancellable: *mut c_void,
        error: *mut *mut GError,
    ) -> *mut c_void;
    fn frida_session_is_detached(session: *mut c_void) -> c_int;
    fn frida_session_detach_sync(
        session: *mut c_void,
        cancellable: *mut c_void,
        error: *mut *mut GError,
    );
    fn frida_session_create_script_sync(
        session: *mut c_void,
        source: *const c_char,
        options: *mut c_void,
        cancellable: *mut c_void,
        error: *mut *mut GError,
    ) -> *mut c_void;
    fn frida_script_options_new() -> *mut c_void;
    fn frida_script_options_set_name(opts: *mut c_void, value: *const c_char);
    fn frida_script_options_set_runtime(opts: *mut c_void, runtime: c_int);
    fn frida_script_is_destroyed(script: *mut c_void) -> c_int;
    fn frida_script_load_sync(
        script: *mut c_void,
        cancellable: *mut c_void,
        error: *mut *mut GError,
    );
    fn frida_script_unload_sync(
        script: *mut c_void,
        cancellable: *mut c_void,
        error: *mut *mut GError,
    );
    fn frida_script_post(script: *mut c_void, json: *const c_char, data: *mut c_void);
    fn g_signal_connect_data(
        instance: *mut c_void,
        detailed_signal: *const c_char,
        c_handler: *const c_void,
        data: *mut c_void,
        destroy_data: *const c_void,
        connect_flags: c_int,
    ) -> c_ulong;
    fn g_signal_handler_disconnect(instance: *mut c_void, handler_id: c_ulong);
    fn g_error_free(err: *mut GError);
    fn g_cancellable_new() -> *mut c_void;
    fn g_cancellable_cancel(cancellable: *mut c_void);
}

unsafe fn take_gerror(err: *mut GError) -> String {
    if err.is_null() {
        return "Unknown Frida error".to_string();
    }
    let msg = if (*err).message.is_null() {
        format!("Frida error code {}", (*err).code)
    } else {
        CStr::from_ptr((*err).message).to_string_lossy().into_owned()
    };
    g_error_free(err);
    msg
}

struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

struct GlobalFridaDevice {
    _manager: SendPtr,
    local_device: SendPtr,
}

static GLOBAL_FRIDA: OnceLock<Result<GlobalFridaDevice, String>> = OnceLock::new();

fn local_frida_device() -> Result<*mut c_void, String> {
    let res = GLOBAL_FRIDA.get_or_init(|| unsafe {
        frida_init();
        let mgr = frida_device_manager_new();
        if mgr.is_null() {
            return Err("frida_device_manager_new returned null".to_string());
        }
        let mut err: *mut GError = ptr::null_mut();
        let dev = frida_device_manager_get_device_by_type_sync(
            mgr,
            FRIDA_DEVICE_TYPE_LOCAL,
            2000,
            ptr::null_mut(),
            &mut err,
        );
        if !err.is_null() || dev.is_null() {
            return Err(format!("Failed getting local Frida device: {}", take_gerror(err)));
        }
        Ok(GlobalFridaDevice {
            _manager: SendPtr(mgr),
            local_device: SendPtr(dev),
        })
    });
    match res {
        Ok(g) => Ok(g.local_device.0),
        Err(e) => Err(e.clone()),
    }
}

fn run_with_cancellable<F>(timeout: Duration, f: F)
where
    F: FnOnce(*mut c_void),
{
    unsafe {
        let cancel = g_cancellable_new();
        if cancel.is_null() {
            f(ptr::null_mut());
            return;
        }
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);
        let cancel_addr = cancel as usize;
        let handle = std::thread::spawn(move || {
            let (lock, cv) = &*done_bg;
            let guard = lock.lock().unwrap();
            let (guard, _) = cv.wait_timeout_while(guard, timeout, |d| !*d).unwrap();
            if !*guard {
                g_cancellable_cancel(cancel_addr as *mut c_void);
            }
        });
        f(cancel);
        {
            let (lock, cv) = &*done;
            let mut guard = lock.lock().unwrap();
            *guard = true;
            cv.notify_all();
        }
        let _ = handle.join();
        frida_unref(cancel);
    }
}

static HUMAN_TURN_END_CB: OnceLock<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = OnceLock::new();

pub fn set_human_turn_end_callback(cb: Option<Arc<dyn Fn() + Send + Sync>>) {
    let lock = HUMAN_TURN_END_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = cb;
    }
}

fn fire_human_turn_ended() {
    if let Some(lock) = HUMAN_TURN_END_CB.get() {
        let cb_opt = lock.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb_opt {
            cb();
        }
    }
}

struct ScriptEventState {
    rpc_results: Mutex<HashMap<String, Result<Value, String>>>,
    rpc_cv: Condvar,
    errors: Mutex<Vec<String>>,
    deal_race: Mutex<Option<String>>,
    invalidated: Mutex<Option<String>>,
    closing: AtomicBool,
}

impl ScriptEventState {
    fn new() -> Self {
        Self {
            rpc_results: Mutex::new(HashMap::new()),
            rpc_cv: Condvar::new(),
            errors: Mutex::new(Vec::new()),
            deal_race: Mutex::new(None),
            invalidated: Mutex::new(None),
            closing: AtomicBool::new(false),
        }
    }
}

fn handle_script_message_json(state: &ScriptEventState, raw: &str) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if msg_type == "error" {
        let desc = val
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or(raw)
            .to_string();
        if let Ok(mut errs) = state.errors.lock() {
            errs.push(desc);
        }
        state.rpc_cv.notify_all();
        return;
    }
    if msg_type == "send" {
        if let Some(payload) = val.get("payload") {
            // Check Frida RPC reply: ["frida:rpc", id, "ok"|"error", ...]
            if let Some(arr) = payload.as_array() {
                if arr.len() >= 3 && arr[0].as_str() == Some("frida:rpc") {
                    let req_id = match &arr[1] {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let status = arr[2].as_str().unwrap_or("");
                    let res = if status == "ok" {
                        Ok(arr.get(3).cloned().unwrap_or(Value::Null))
                    } else {
                        let emsg = arr
                            .get(3)
                            .and_then(|v| v.as_str())
                            .unwrap_or("Frida RPC error")
                            .to_string();
                        Err(emsg)
                    };
                    if let Ok(mut map) = state.rpc_results.lock() {
                        map.insert(req_id, res);
                        state.rpc_cv.notify_all();
                    }
                    return;
                }
            }
            // Non-RPC event from our hooks
            if let Some(ev) = payload.get("event").and_then(|v| v.as_str()) {
                if ev == "external_deal_fault" {
                    if let Ok(mut errs) = state.errors.lock() {
                        errs.push(raw.to_string());
                    }
                } else if ev == "external_deal_race_cancelled" {
                    let reason = payload
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("external_deal_race_cancelled")
                        .to_string();
                    if let Ok(mut dr) = state.deal_race.lock() {
                        *dr = Some(reason.clone());
                    }
                    crate::diag::append_log(&format!(
                        "[deal_race] non-fatal deal UI race cancelled: {reason}"
                    ));
                } else if ev == "readonly_av_caught" {
                    let rva = payload.get("rva").and_then(|v| v.as_str()).unwrap_or("?");
                    let op = payload.get("op").and_then(|v| v.as_str()).unwrap_or("?");
                    let addr = payload.get("addr").and_then(|v| v.as_str()).unwrap_or("?");
                    crate::diag::append_log(&format!(
                        "[airbag] caught GameCore read-only AV rva={rva} op={op} addr={addr} (recovered cleanly to Lua pcall)"
                    ));
                } else if ev == "human_turn_ended" {
                    fire_human_turn_ended();
                } else if ev == "context_invalidated" {
                    let reason = payload
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("context_invalidated")
                        .to_string();
                    if let Ok(mut inv) = state.invalidated.lock() {
                        *inv = Some(reason);
                    }
                    state.rpc_cv.notify_all();
                }
            }
        }
    }
}

unsafe extern "C" fn on_script_message(
    _script: *mut c_void,
    message: *const c_char,
    _data: *mut c_void,
    user_data: *mut c_void,
) {
    if message.is_null() || user_data.is_null() {
        return;
    }
    let state = &*(user_data as *const ScriptEventState);
    let raw = CStr::from_ptr(message).to_string_lossy();
    handle_script_message_json(state, &raw);
}

unsafe extern "C" fn on_session_detached(
    _session: *mut c_void,
    reason: c_int,
    _crash: *mut c_void,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let state = &*(user_data as *const ScriptEventState);
    if !state.closing.load(Ordering::SeqCst) {
        if let Ok(mut inv) = state.invalidated.lock() {
            *inv = Some(format!("Native session detached (reason={reason})"));
        }
        state.rpc_cv.notify_all();
    }
}

struct FridaScriptHandle {
    ptr: *mut c_void,
    msg_handler_id: c_ulong,
    state: Arc<ScriptEventState>,
    state_raw: *const ScriptEventState,
    next_id: AtomicU64,
}

unsafe impl Send for FridaScriptHandle {}

impl FridaScriptHandle {
    fn create_and_load(
        session: *mut c_void,
        name: &str,
        source: &str,
        state: Arc<ScriptEventState>,
    ) -> Result<Self, String> {
        let c_src = CString::new(source).map_err(|_| "Script source contains interior NUL")?;
        let c_name = CString::new(name).map_err(|_| "Script name contains interior NUL")?;
        unsafe {
            let opts = frida_script_options_new();
            frida_script_options_set_name(opts, c_name.as_ptr());
            frida_script_options_set_runtime(opts, FRIDA_SCRIPT_RUNTIME_QJS);
            let mut err: *mut GError = ptr::null_mut();
            let script = frida_session_create_script_sync(
                session,
                c_src.as_ptr(),
                opts,
                ptr::null_mut(),
                &mut err,
            );
            frida_unref(opts);
            if !err.is_null() || script.is_null() {
                return Err(format!("create_script failed: {}", take_gerror(err)));
            }

            let state_raw = Arc::into_raw(Arc::clone(&state));
            let sig_name = CString::new("message").unwrap();
            let msg_handler_id = g_signal_connect_data(
                script,
                sig_name.as_ptr(),
                on_script_message as *const c_void,
                state_raw as *mut c_void,
                ptr::null(),
                0,
            );

            let mut load_err: *mut GError = ptr::null_mut();
            frida_script_load_sync(script, ptr::null_mut(), &mut load_err);
            if !load_err.is_null() {
                let msg = take_gerror(load_err);
                g_signal_handler_disconnect(script, msg_handler_id);
                let _ = Arc::from_raw(state_raw);
                frida_unref(script);
                return Err(format!("script.load failed: {msg}"));
            }

            Ok(Self {
                ptr: script,
                msg_handler_id,
                state,
                state_raw,
                next_id: AtomicU64::new(1),
            })
        }
    }

    fn is_destroyed(&self) -> bool {
        if self.ptr.is_null() {
            return true;
        }
        unsafe { frida_script_is_destroyed(self.ptr) != 0 }
    }

    fn call_rpc(&self, method: &str, args: Vec<Value>, timeout: Duration) -> Result<Value, String> {
        if self.is_destroyed() {
            return Err("Frida script is destroyed".to_string());
        }
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let req_json = serde_json::to_string(&json!(["frida:rpc", req_id, "call", method, args]))
            .map_err(|e| format!("RPC encode failed: {e}"))?;
        let c_req = CString::new(req_json).map_err(|_| "RPC JSON contains NUL")?;
        unsafe {
            frida_script_post(self.ptr, c_req.as_ptr(), ptr::null_mut());
        }

        let deadline = Instant::now() + timeout;
        let mut guard = self.state.rpc_results.lock().unwrap();
        loop {
            if let Some(res) = guard.remove(&req_id) {
                return res;
            }
            if let Ok(inv) = self.state.invalidated.lock() {
                if let Some(ref reason) = *inv {
                    return Err(format!("NativeContextChanged: {reason}"));
                }
            }
            if self.is_destroyed() {
                return Err("Frida script destroyed while awaiting RPC reply".to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("Frida RPC `{method}` timed out after {:?}", timeout));
            }
            let (g, _) = self
                .state
                .rpc_cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = g;
        }
    }

    fn unload_and_drop(&mut self) {
        if self.ptr.is_null() {
            return;
        }
        let p = self.ptr;
        self.ptr = ptr::null_mut();
        unsafe {
            if frida_script_is_destroyed(p) == 0 {
                run_with_cancellable(Duration::from_secs(8), |cancel| {
                    let mut err: *mut GError = ptr::null_mut();
                    frida_script_unload_sync(p, cancel, &mut err);
                    if !err.is_null() {
                        g_error_free(err);
                    }
                });
            }
            if self.msg_handler_id != 0 {
                g_signal_handler_disconnect(p, self.msg_handler_id);
                self.msg_handler_id = 0;
            }
            if !self.state_raw.is_null() {
                let _ = Arc::from_raw(self.state_raw);
                self.state_raw = ptr::null();
            }
            frida_unref(p);
        }
    }
}

impl Drop for FridaScriptHandle {
    fn drop(&mut self) {
        self.unload_and_drop();
    }
}

/// Trait abstracting `NativeHooks` so `rpc_guard` and `local_executors` can be unit-tested cleanly.
pub trait NativeHooksApi: Send {
    fn world_congress(&self) -> bool;
    fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String>;
    fn check(&self) -> Result<(), String>;
    fn status(&mut self) -> Result<Value, String>;
    fn authorize(&mut self, t: &mut dyn TunerExec, player: i32, action: &Value) -> Result<u32, String>;
    /// One-shot grants for several independent single-entity requests dispatched in one Lua call.
    /// Each grant authorizes exactly one matching engine request; `clear_grant` drops any leftovers.
    fn authorize_batch(&mut self, t: &mut dyn TunerExec, player: i32, actions: &[Value]) -> Result<(), String>;
    fn clear_grant(&mut self) -> Result<(), String>;
    fn allow_great_person(&mut self, player: i32, person: i32) -> Result<(), String>;
    fn pending_congress(&mut self) -> Result<Value, String>;
    fn authorize_congress(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        turn: i32,
        action: &Value,
    ) -> Result<(), String>;
    fn congress_receipt(&mut self) -> Result<Value, String>;
    fn finish_congress_request(&mut self) -> Result<(), String>;
    fn pending_diplomacy(&mut self) -> Result<Value, String>;
    fn authorize_diplomacy(
        &mut self,
        player: i32,
        kind: &str,
        entity: i64,
        operation: u32,
        ticket: Option<&str>,
        native_peer: bool,
    ) -> Result<(), String>;
    fn pending_deals(&mut self) -> Result<Value, String>;
    fn offered_deal_quotes(&mut self) -> Result<Value, String>;
    fn authorize_deal_response(
        &mut self,
        player: i32,
        target: i32,
        operation: u32,
        ticket: &str,
    ) -> Result<(), String>;
    fn authorize_deal_draft(
        &mut self,
        player: i32,
        target: i32,
        operation: u32,
        ticket: Option<&str>,
        turn: i32,
        destination: &str,
    ) -> Result<(), String>;
    fn publish_deal_quote(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        target: i32,
        operation: u32,
        ticket: &str,
        turn: i32,
    ) -> Result<Vec<String>, String>;
    fn publish_human_deal_draft(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        session_id: i32,
        turn: i32,
        operation: u32,
        parent_ticket: Option<&str>,
        item_count: i32,
    ) -> Result<Vec<String>, String>;
    fn pump_diplomacy(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        session_id: i32,
    ) -> Result<Vec<String>, String>;
    fn release(&mut self, player: i32, generation: i64) -> Result<(), String>;
    fn fallback_next_turn(&mut self, player: i32, turns: i32) -> Result<Value, String> {
        let _ = (player, turns);
        Ok(json!({"player": player, "turns": turns}))
    }
    fn set_readonly_guard(&mut self, enabled: bool) -> Result<(), String> {
        let _ = enabled;
        Ok(())
    }
    fn disarm_only(&mut self) -> Result<Value, String>;
    fn close(&mut self);
}

pub struct NativeHooks {
    pub players: Vec<i32>,
    pub human: i32,
    pub diplomacy: bool,
    pub deals: bool,
    pub world_congress: bool,
    pub deal_negotiation: bool,
    pub native_peer_delegations: bool,
    pub profile_info: Value,
    pub diplomacy_types_by_hash: HashMap<u32, String>,
    op_hash_cache: HashMap<(String, String), u32>,
    session: *mut c_void,
    detach_handler_id: c_ulong,
    state: Arc<ScriptEventState>,
    detach_state_raw: *const ScriptEventState,
    script: Option<FridaScriptHandle>,
}

unsafe impl Send for NativeHooks {}

impl NativeHooks {
    pub fn arm(
        pid: u32,
        players: Vec<i32>,
        human: i32,
        diplomacy: bool,
        deals: bool,
        world_congress: bool,
        native_build: &str,
    ) -> Result<Self, String> {
        if deals && !diplomacy {
            return Err("External deal transport requires diplomacy mode".to_string());
        }
        let expected = resolve_build_profile(native_build)?;
        let dev = local_frida_device()?;
        let session = unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let s = frida_device_attach_sync(dev, pid, ptr::null_mut(), ptr::null_mut(), &mut err);
            if !err.is_null() || s.is_null() {
                return Err(format!("Frida attach PID {pid} failed: {}", take_gerror(err)));
            }
            s
        };

        let state = Arc::new(ScriptEventState::new());
        let detach_state_raw = Arc::into_raw(Arc::clone(&state));
        let detach_sig = CString::new("detached").unwrap();
        let detach_handler_id = unsafe {
            g_signal_connect_data(
                session,
                detach_sig.as_ptr(),
                on_session_detached as *const c_void,
                detach_state_raw as *mut c_void,
                ptr::null(),
                0,
            )
        };

        let is_known = is_verified_build(native_build);
        let mut hooks = Self {
            players: players.clone(),
            human,
            diplomacy,
            deals,
            world_congress,
            deal_negotiation: deals && is_verified_build(native_build),
            native_peer_delegations: diplomacy && is_verified_build(native_build),
            profile_info: Value::Null,
            diplomacy_types_by_hash: HashMap::new(),
            op_hash_cache: HashMap::new(),
            session,
            detach_handler_id,
            state,
            detach_state_raw,
            script: None,
        };

        let init_res = (|| -> Result<(), String> {
            let mut profile_info = hooks.verify_build(&expected)?;
            if let Some(obj) = profile_info.as_object_mut() {
                obj.insert("build_profile".into(), Value::String(native_build.to_string()));
            }
            hooks.profile_info = profile_info;

            {
                let mut t = Tuner::connect_default()?;
                t.execute_gc(&format!(
                    r#"assert(Game:GetProperty("CIVAI_TEST_ID"),"Marked session only");assert(Game.GetLocalPlayer()=={human},"Human changed");assert((AutoplayManager and AutoplayManager.IsActive()) or (Players[{human}] and Players[{human}]:IsHuman()),"Human or observer required");assert(not GameConfiguration.IsAnyMultiplayer(),"Single player only")"#
                ))?;
                for &p in &players {
                    if !(0..62).contains(&p) || p == human {
                        return Err(format!("Invalid non-human AI target: {p}"));
                    }
                    t.execute_gc(&format!(
                        r#"assert(Players[{p}] and not Players[{p}]:IsHuman(),"Refusing human/missing target")"#
                    ))?;
                }
                if world_congress {
                    t.execute(
                        r#"local wc=assert(Game.GetWorldCongress());assert(not wc:IsInSession(),"Bind before World Congress opens")"#,
                        "InGame",
                    )?;
                }
            }

            let ret_rva = expected
                .get("player_operation_return_rva")
                .and_then(|v| v.as_u64())
                .unwrap_or(0x1B8A4A);
            let congress_wait_rva_js = match expected.get("congress_segment_wait_rva").and_then(|v| v.as_u64()) {
                Some(v) => v.to_string(),
                None => "null".to_string(),
            };
            let congress_wait_bytes_js = expected
                .get("congress_segment_wait_bytes")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let trace_gp = std::env::var("CIVAI_TRACE_GP").map(|v| v == "1").unwrap_or(false);
            let mut source = format!(
                "'use strict';\nconst civaiPlayerOperationReturn={ret_rva};\nconst civaiCongressSegmentWaitRva={congress_wait_rva_js};\nconst civaiCongressSegmentWaitBytes={};\nconst civaiHoldGreatPersonAwards={is_known};\nconst civaiTraceGreatPersonAward={trace_gp};\nconst civaiHoldReligionChoices={is_known};\nconst civaiDiplomacyEnabled={diplomacy};\n",
                serde_json::to_string(congress_wait_bytes_js).unwrap()
            );
            source.push_str(read_asset_text("hooks/native_control.js")?);
            if diplomacy {
                source.push('\n');
                source.push_str(read_asset_text("hooks/native_diplomacy.js")?);
            }
            if deals {
                source.push('\n');
                source.push_str(read_asset_text("hooks/native_deals.js")?);
            }
            if world_congress {
                source.push('\n');
                source.push_str(read_asset_text("hooks/native_congress.js")?);
            }
            let remapped = remap_source(&source, &expected)?;
            let script_sha = hex::encode(Sha256::digest(remapped.as_bytes()));
            if let Some(obj) = hooks.profile_info.as_object_mut() {
                obj.insert("script_sha256".into(), Value::String(script_sha));
            }

            let script = FridaScriptHandle::create_and_load(
                hooks.session,
                "civ6_native_control",
                &remapped,
                Arc::clone(&hooks.state),
            )?;
            hooks.script = Some(script);
            hooks.check()?;

            if deals {
                let epoch = Uuid::new_v4().simple().to_string();
                hooks.rpc("configuredeals", vec![json!(epoch), json!(hooks.deal_negotiation)])?;
            }
            hooks.rpc("arm", vec![json!(hooks.players), json!(hooks.human)])?;
            hooks.check()?;

            if diplomacy {
                let stmt_names = [
                    "DIPLOMATIC_DELEGATION",
                    "RESIDENT_EMBASSY",
                    "DECLARE_FRIEND",
                    "RENEW_ALLIANCE",
                    "DENOUNCE",
                    "WARNING_STOP_SPYING_ON_ME",
                    "WARNING_DONT_SETTLE_NEAR_ME",
                    "WARNING_STOP_CONVERTING_MY_CITIES",
                    "WARNING_STOP_DIGGING_UP_ARTIFACTS",
                    "WARNING_TOO_MANY_TROOPS_NEAR_BORDER",
                ];
                let lua_list: Vec<String> = stmt_names
                    .iter()
                    .map(|s| serde_json::to_string(s).unwrap())
                    .collect();
                let mut t = Tuner::connect_default()?;
                let lines = t.execute(
                    &format!(
                        "for _,s in ipairs({{{}}}) do print(\"CIVAI_DIPLO_HASH|\"..s..\"|\"..DB.MakeHash(s)) end",
                        lua_list.join(",")
                    ),
                    "InGame",
                )?;
                let mut hashes = serde_json::Map::new();
                let mut by_hash = HashMap::new();
                for line in lines {
                    if let Some(rest) = line.strip_prefix("CIVAI_DIPLO_HASH|") {
                        if let Some((name, h_str)) = rest.split_once('|') {
                            if let Ok(h_i64) = h_str.trim().parse::<i64>() {
                                let h_u32 = (h_i64 as u64 & 0xFFFF_FFFF) as u32;
                                hashes.insert(name.to_string(), json!(h_u32));
                                by_hash.insert(h_u32, name.to_string());
                            }
                        }
                    }
                }
                if hashes.len() != stmt_names.len() {
                    return Err("Missing diplomacy statement hashes".to_string());
                }
                hooks.diplomacy_types_by_hash = by_hash;
                let epoch = Uuid::new_v4().simple().to_string();
                hooks.rpc("configurediplomacy", vec![Value::Object(hashes), json!(epoch)])?;
                hooks.check()?;

                let mut all_ids = hooks.players.clone();
                if (0..62).contains(&hooks.human) {
                    all_ids.push(hooks.human);
                }
                let ids_str: Vec<String> = all_ids.iter().map(|i| i.to_string()).collect();
                t.execute(
                    &format!(
                        "local ids={{{}}};for _,a in ipairs(ids) do for _,b in ipairs(ids) do if a<b and Players[a] and Players[b] and Players[a]:GetDiplomacy():HasMet(b) then local id=DiplomacyManager.FindOpenSessionID(a,b);if id then DiplomacyManager.GetSessionInfo(id) end end end end",
                        ids_str.join(",")
                    ),
                    "InGame",
                )?;
                hooks.check()?;
            }
            Ok(())
        })();

        if let Err(e) = init_res {
            hooks.close();
            return Err(e);
        }
        Ok(hooks)
    }

    fn verify_build(&self, expected: &Value) -> Result<Value, String> {
        let probe_src = r#"
const m=Process.getModuleByName("GameCore_XP2_FinalRelease.dll"),e=Process.getModuleByName("CivilizationVI.exe");
function entries(mod, rows) {
    return rows.map(({rva,hex})=>({rva, hex:Array.from(new Uint8Array(mod.base.add(rva).readByteArray(hex.length/2))).map(x=>x.toString(16).padStart(2,"0")).join("")}));
}
rpc.exports.profile=()=>({module:m.name,path:m.path,size:m.size,executable:e.name,executable_path:e.path,executable_image_size:e.size});
rpc.exports.entries=(moduleRows,executableRows)=>({module:entries(m,moduleRows),executable:entries(e,executableRows)});
"#;
        let probe_state = Arc::new(ScriptEventState::new());
        let mut probe =
            FridaScriptHandle::create_and_load(self.session, "civ6_verify_probe", probe_src, probe_state)?;
        let res = (|| -> Result<Value, String> {
            let mut actual = probe.call_rpc("profile", vec![], Duration::from_secs(15))?;
            let mod_path = actual
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Probe missing module path".to_string())?
                .to_string();
            let exe_path = actual
                .get("executable_path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Probe missing executable path".to_string())?
                .to_string();
            let (mod_sha, mod_file_size) = sha256_file(Path::new(&mod_path))?;
            let (exe_sha, _) = sha256_file(Path::new(&exe_path))?;
            if let Some(obj) = actual.as_object_mut() {
                obj.insert("sha256".into(), json!(mod_sha));
                obj.insert("file_size".into(), json!(mod_file_size));
                obj.insert("executable_sha256".into(), json!(exe_sha));
            }

            if actual.get("module") != expected.get("module")
                || actual.get("size") != expected.get("image_size")
                || actual.get("sha256") != expected.get("sha256")
                || actual.get("file_size") != expected.get("file_size")
            {
                return Err(
                    "Unsupported GameCore DLL for selected profile; hooks not loaded".to_string(),
                );
            }
            for k in ["executable", "executable_image_size", "executable_sha256"] {
                if actual.get(k) != expected.get(k) {
                    return Err(
                        "Unsupported CivilizationVI.exe for selected profile; hooks not loaded"
                            .to_string(),
                    );
                }
            }
            let mod_entries = expected
                .get("module_entries")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let exe_entries = expected
                .get("executable_entries")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let has_pinned = mod_entries.as_array().map(|a| !a.is_empty()).unwrap_or(false)
                || exe_entries.as_array().map(|a| !a.is_empty()).unwrap_or(false);
            if has_pinned {
                let expected_pinned = json!({
                    "module": mod_entries,
                    "executable": exe_entries,
                });
                let observed = probe.call_rpc(
                    "entries",
                    vec![
                        expected_pinned["module"].clone(),
                        expected_pinned["executable"].clone(),
                    ],
                    Duration::from_secs(15),
                )?;
                if observed != expected_pinned {
                    return Err(
                        "In-memory entry bytes differ from verified profile; hooks not loaded"
                            .to_string(),
                    );
                }
                if let Some(obj) = actual.as_object_mut() {
                    obj.insert("entry_readback".into(), observed);
                }
            }
            Ok(actual)
        })();
        probe.unload_and_drop();
        res
    }

    fn rpc(&self, method: &str, args: Vec<Value>) -> Result<Value, String> {
        let script = self
            .script
            .as_ref()
            .ok_or_else(|| "NativeHooks script is not loaded".to_string())?;
        script.call_rpc(method, args, Duration::from_secs(15))
    }
}

impl NativeHooksApi for NativeHooks {
    fn world_congress(&self) -> bool {
        self.world_congress
    }

    fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> {
        &self.diplomacy_types_by_hash
    }

    fn check(&self) -> Result<(), String> {
        if let Ok(inv) = self.state.invalidated.lock() {
            if let Some(ref reason) = *inv {
                return Err(format!("NativeContextChanged: {reason}"));
            }
        }
        if let Ok(errs) = self.state.errors.lock() {
            if let Some(last) = errs.last() {
                return Err(format!("Native hook error: {last}"));
            }
        }
        Ok(())
    }

    fn status(&mut self) -> Result<Value, String> {
        self.check()?;
        let st = self.rpc("status", vec![])?;
        self.check()?;
        let invalidated = st
            .get("invalidated")
            .and_then(|v| if v.is_null() { None } else { Some(v.to_string()) });
        let local = st.get("local").and_then(|v| v.as_i64());
        if invalidated.is_some() || local != Some(self.human as i64) {
            let _ = self.rpc("disarm", vec![]);
            return Err(format!(
                "NativeContextChanged: {}",
                invalidated.unwrap_or_else(|| "Local human player changed".to_string())
            ));
        }
        Ok(st)
    }

    fn authorize(&mut self, t: &mut dyn TunerExec, player: i32, action: &Value) -> Result<u32, String> {
        self.check()?;
        let (kind, entity, operation) = self.grant_tuple(t, player, action)?;
        self.rpc(
            "authorize",
            vec![json!(player), json!(kind), json!(entity), json!(operation)],
        )?;
        Ok(operation)
    }

    fn authorize_batch(&mut self, t: &mut dyn TunerExec, player: i32, actions: &[Value]) -> Result<(), String> {
        self.check()?;
        let mut list = Vec::with_capacity(actions.len());
        for action in actions {
            let (kind, entity, operation) = self.grant_tuple(t, player, action)?;
            if !matches!(kind.as_str(), "unit_operation" | "production" | "unit_command" | "city_command") {
                return Err(format!("Native batch grant does not support kind {kind:?}"));
            }
            list.push(json!([kind, entity, operation]));
        }
        let granted = self.rpc("authorizebatch", vec![json!(player), Value::Array(list)])?;
        if granted.as_u64() != Some(actions.len() as u64) {
            return Err(format!("Native batch grant count mismatch: {granted}"));
        }
        Ok(())
    }

    fn clear_grant(&mut self) -> Result<(), String> {
        if let Some(ref script) = self.script {
            if !script.is_destroyed() {
                let _ = script.call_rpc("cleargrant", vec![], Duration::from_secs(5));
            }
        }
        Ok(())
    }

    fn allow_great_person(&mut self, player: i32, person: i32) -> Result<(), String> {
        self.check()?;
        self.rpc("allowgreatperson", vec![json!(player), json!(person)])?;
        Ok(())
    }

    fn pending_congress(&mut self) -> Result<Value, String> {
        self.check()?;
        if !self.world_congress {
            return Ok(json!([]));
        }
        let res = self.rpc("pendingcongress", vec![])?;
        self.check()?;
        Ok(res)
    }

    fn authorize_congress(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        turn: i32,
        action: &Value,
    ) -> Result<(), String> {
        self.check()?;
        if !self.world_congress {
            return Err("World Congress mode is disabled".to_string());
        }
        let operation = self.authorize(t, player, action)?;
        let op_name = action.get("operation").and_then(|v| v.as_str()).unwrap_or("");
        let params = action
            .get("parameters")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "Missing congress parameters".to_string())?;
        let vals = extract_congress_param_values(op_name, params);
        let res = self
            .rpc(
                "authorizecongress",
                vec![
                    json!(player),
                    json!(turn),
                    json!(operation as i32),
                    Value::Array(vals),
                ],
            )
            .and_then(|_| self.check());
        if res.is_err() {
            let _ = self.clear_grant();
        }
        res
    }

    fn congress_receipt(&mut self) -> Result<Value, String> {
        self.check()?;
        let res = self.rpc("congressreceipt", vec![])?;
        self.check()?;
        Ok(res)
    }

    fn finish_congress_request(&mut self) -> Result<(), String> {
        self.check()?;
        self.rpc("finishcongressrequest", vec![])?;
        self.check()?;
        Ok(())
    }

    fn pending_diplomacy(&mut self) -> Result<Value, String> {
        self.check()?;
        if !self.diplomacy {
            return Ok(json!([]));
        }
        let res = self.rpc("pendingdiplomacy", vec![])?;
        self.check()?;
        Ok(res)
    }

    fn authorize_diplomacy(
        &mut self,
        player: i32,
        kind: &str,
        entity: i64,
        operation: u32,
        ticket: Option<&str>,
        native_peer: bool,
    ) -> Result<(), String> {
        self.check()?;
        if !self.diplomacy {
            return Err("Diplomacy mode disabled".to_string());
        }
        if native_peer && !self.native_peer_delegations {
            return Err("Native-peer delegations require verified Steam build".to_string());
        }
        self.rpc(
            "authorizediplomacy",
            vec![
                json!(player),
                json!(kind),
                json!(entity),
                json!(operation),
                json!(ticket),
                json!(native_peer),
            ],
        )?;
        self.check()?;
        Ok(())
    }

    fn pending_deals(&mut self) -> Result<Value, String> {
        self.check()?;
        if !self.deals {
            return Ok(json!([]));
        }
        let res = self.rpc("pendingdeals", vec![])?;
        self.check()?;
        Ok(res)
    }

    fn offered_deal_quotes(&mut self) -> Result<Value, String> {
        self.check()?;
        if !self.deals {
            return Ok(json!([]));
        }
        let res = self.rpc("offereddealquotes", vec![])?;
        self.check()?;
        Ok(res)
    }

    fn authorize_deal_response(
        &mut self,
        player: i32,
        target: i32,
        operation: u32,
        ticket: &str,
    ) -> Result<(), String> {
        self.check()?;
        if !self.deals {
            return Err("External deals disabled".to_string());
        }
        self.rpc(
            "authorizedealresponse",
            vec![json!(player), json!(target), json!(operation), json!(ticket)],
        )?;
        self.check()?;
        Ok(())
    }

    fn authorize_deal_draft(
        &mut self,
        player: i32,
        target: i32,
        operation: u32,
        ticket: Option<&str>,
        turn: i32,
        destination: &str,
    ) -> Result<(), String> {
        self.check()?;
        if !self.deal_negotiation {
            return Err("External deal negotiation unavailable".to_string());
        }
        self.rpc(
            "authorizedealdraft",
            vec![
                json!(player),
                json!(target),
                json!(operation),
                json!(ticket),
                json!(turn),
                json!(destination),
            ],
        )?;
        self.check()?;
        Ok(())
    }

    fn publish_deal_quote(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        target: i32,
        operation: u32,
        ticket: &str,
        turn: i32,
    ) -> Result<Vec<String>, String> {
        self.check()?;
        self.rpc(
            "authorizedealquote",
            vec![
                json!(player),
                json!(target),
                json!(operation),
                json!(ticket),
                json!(turn),
            ],
        )?;
        if let Ok(mut dr) = self.state.deal_race.lock() {
            *dr = None;
        }
        let res = (|| {
            let out = t.execute_gc(r#"print("EXTERNAL_QUOTE_PUMP_RETURNED|"..Game.GetCurrentGameTurn())"#)?;
            let st = self.status()?;
            if let Ok(mut dr) = self.state.deal_race.lock() {
                if let Some(reason) = dr.take() {
                    return Err(format!("DealRaceCancelled: {reason}"));
                }
            }
            if !st.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                return Err("Quote authorization was not consumed".to_string());
            }
            Ok(out)
        })();
        let _ = self.clear_grant();
        res
    }

    fn publish_human_deal_draft(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        session_id: i32,
        turn: i32,
        operation: u32,
        parent_ticket: Option<&str>,
        item_count: i32,
    ) -> Result<Vec<String>, String> {
        self.check()?;
        self.rpc(
            "authorizehumandealdraft",
            vec![
                json!(player),
                json!(session_id),
                json!(turn),
                json!(operation),
                json!(parent_ticket),
                json!(item_count),
            ],
        )?;
        if let Ok(mut dr) = self.state.deal_race.lock() {
            *dr = None;
        }
        let res = (|| {
            let out = t.execute_gc(
                r#"print("EXTERNAL_HUMAN_DRAFT_PUMP_RETURNED|"..Game.GetCurrentGameTurn())"#,
            )?;
            let st = self.status()?;
            if let Ok(mut dr) = self.state.deal_race.lock() {
                if let Some(reason) = dr.take() {
                    return Err(format!("DealRaceCancelled: {reason}"));
                }
            }
            if !st.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                return Err("Human draft authorization was not consumed".to_string());
            }
            Ok(out)
        })();
        let _ = self.clear_grant();
        res
    }

    fn pump_diplomacy(
        &mut self,
        t: &mut dyn TunerExec,
        player: i32,
        session_id: i32,
    ) -> Result<Vec<String>, String> {
        self.authorize_diplomacy(player, "diplomacy_pump", session_id as i64, 0, None, false)?;
        let res = (|| {
            let out = t.execute_gc(&format!(
                r#"print("DIPLOMACY_PUMP_RETURNED|{session_id}|"..Game.GetCurrentGameTurn())"#
            ))?;
            let st = self.status()?;
            if !st.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                return Err("Diplomacy pump grant not consumed".to_string());
            }
            Ok(out)
        })();
        let _ = self.clear_grant();
        res
    }

    fn release(&mut self, player: i32, generation: i64) -> Result<(), String> {
        self.check()?;
        self.rpc("release", vec![json!(player), json!(generation)])?;
        self.check()?;
        Ok(())
    }

    fn fallback_next_turn(&mut self, player: i32, turns: i32) -> Result<Value, String> {
        self.check()?;
        let res = self.rpc("fallbacknextturn", vec![json!(player), json!(turns)])?;
        self.check()?;
        Ok(res)
    }

    fn set_readonly_guard(&mut self, enabled: bool) -> Result<(), String> {
        if self.script.is_none() {
            return Ok(());
        }
        let _ = self.rpc("setreadonlyguard", vec![json!(enabled)]);
        Ok(())
    }

    fn disarm_only(&mut self) -> Result<Value, String> {
        if let Some(ref script) = self.script {
            if !script.is_destroyed() {
                return script.call_rpc("disarm", vec![], Duration::from_secs(5));
            }
        }
        Ok(json!({"armed": false, "grant": null}))
    }

    fn close(&mut self) {
        if self.session.is_null() {
            return;
        }
        self.state.closing.store(true, Ordering::SeqCst);
        if let Some(mut script) = self.script.take() {
            if !script.is_destroyed() {
                let _ = script.call_rpc("disarm", vec![], Duration::from_secs(4));
            }
            script.unload_and_drop();
        }
        let session = self.session;
        self.session = ptr::null_mut();
        unsafe {
            if frida_session_is_detached(session) == 0 {
                run_with_cancellable(Duration::from_secs(8), |cancel| {
                    let mut err: *mut GError = ptr::null_mut();
                    frida_session_detach_sync(session, cancel, &mut err);
                    if !err.is_null() {
                        g_error_free(err);
                    }
                });
            }
            if self.detach_handler_id != 0 {
                g_signal_handler_disconnect(session, self.detach_handler_id);
                self.detach_handler_id = 0;
            }
            if !self.detach_state_raw.is_null() {
                let _ = Arc::from_raw(self.detach_state_raw);
                self.detach_state_raw = ptr::null();
            }
            frida_unref(session);
        }
    }
}

impl NativeHooks {
    /// (kind, entity, engine operation hash) exactly as the native request hook sees it.
    fn grant_tuple(&mut self, t: &mut dyn TunerExec, player: i32, action: &Value) -> Result<(String, i64, u32), String> {
        let kind = action
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing action.kind".to_string())?;
        let (code, entity, ck): (Option<String>, i64, (String, String)) = match kind {
            "production" => (
                Some(r#"print("CIVAI_HASH|"..CityOperationTypes.BUILD)"#.to_string()),
                action
                    .get("city_id")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| "Missing city_id".to_string())?,
                (kind.to_string(), String::new()),
            ),
            "unit_operation" | "unit_command" => {
                let raw_op = action
                    .get("operation")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Missing operation".to_string())?;
                let (norm_kind, op) = crate::local_executors::normalize_unit_action(kind, raw_op);
                let table = if norm_kind == "unit_operation" {
                    "UnitOperations"
                } else {
                    "UnitCommands"
                };
                let uid = action
                    .get("unit_id")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| "Missing unit_id".to_string())?;
                (
                    Some(format!(
                        r#"print("CIVAI_HASH|"..assert(GameInfo.{table}[{}]).Hash)"#,
                        serde_json::to_string(op).unwrap()
                    )),
                    uid,
                    (norm_kind.to_string(), op.to_string()),
                )
            }
            "city_command" => {
                let op = action
                    .get("operation")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Missing operation".to_string())?;
                let cid = action
                    .get("city_id")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| "Missing city_id".to_string())?;
                (
                    Some(format!(
                        r#"print("CIVAI_HASH|"..assert(CityCommandTypes[{}]))"#,
                        serde_json::to_string(op).unwrap()
                    )),
                    cid,
                    (kind.to_string(), op.to_string()),
                )
            }
            "set_government" => {
                let item = action
                    .get("item")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Missing item".to_string())?;
                (
                    Some(format!(
                        r#"print("CIVAI_HASH|"..assert(GameInfo.Governments[{}]).Hash)"#,
                        serde_json::to_string(item).unwrap()
                    )),
                    player as i64,
                    (kind.to_string(), item.to_string()),
                )
            }
            "set_policies" => (None, player as i64, (kind.to_string(), String::new())),
            "player_operation" => {
                let op = action
                    .get("operation")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Missing operation".to_string())?;
                (
                    Some(format!(
                        r#"print("CIVAI_HASH|"..assert(PlayerOperations[{}]))"#,
                        serde_json::to_string(op).unwrap()
                    )),
                    player as i64,
                    (kind.to_string(), op.to_string()),
                )
            }
            other => return Err(format!("Unsupported native request kind: {other:?}")),
        };

        let grant_kind = ck.0.clone();
        let operation = if let Some(&cached) = self.op_hash_cache.get(&ck) {
            cached
        } else if let Some(lua) = code {
            let lines = t.execute(&lua, "InGame")?;
            let raw = lines
                .iter()
                .find_map(|l| l.strip_prefix("CIVAI_HASH|"))
                .ok_or_else(|| "Missing CIVAI_HASH output".to_string())?;
            let h = (raw
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("Invalid CIVAI_HASH {raw:?}: {e}"))?
                as u64
                & 0xFFFF_FFFF) as u32;
            self.op_hash_cache.insert(ck, h);
            h
        } else {
            self.op_hash_cache.insert(ck, 0);
            0
        };
        Ok((grant_kind, entity, operation))
    }
}

/// Extract Congress vote scalar parameter values in the exact key order expected by `native_congress.js`
/// (`resolutionKeys` / `discussionKeys`), regardless of how the caller ordered `parameters`.
pub(crate) fn extract_congress_param_values(op_name: &str, params: &[Value]) -> Vec<Value> {
    let expected_keys: Option<&[&str]> = match op_name {
        "WORLD_CONGRESS_RESOLUTION_VOTE" => Some(&[
            "PARAM_RESOLUTION_TYPE",
            "PARAM_RESOLUTION_OPTION",
            "PARAM_RESOLUTION_SELECTION",
            "PARAM_WORLD_CONGRESS_VOTES",
        ]),
        "WORLD_CONGRESS_DISCUSSION_VOTE" => Some(&[
            "PARAM_PLAYER_ONE",
            "PARAM_PLAYER_TWO",
            "PARAM_WORLD_CONGRESS_VOTES",
        ]),
        "WORLD_CONGRESS_SUBMIT_TURN" => Some(&[]),
        _ => None,
    };
    if let Some(keys) = expected_keys {
        if keys.is_empty() {
            return Vec::new();
        }
        let mut by_key: HashMap<&str, Value> = HashMap::new();
        for p in params {
            if let Some(k) = p.get("key").and_then(|v| v.as_str()) {
                by_key.insert(k, p.get("value").cloned().unwrap_or(Value::Null));
            }
        }
        if keys.iter().all(|k| by_key.contains_key(k)) {
            return keys.iter().map(|k| by_key[k].clone()).collect();
        }
    }
    params
        .iter()
        .map(|p| p.get("value").cloned().unwrap_or(Value::Null))
        .collect()
}

impl Drop for NativeHooks {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remap_source_and_profile_safety() {
        assert!(!is_verified_build("steam-hotfix-999"));
        assert!(resolve_build_profile("steam-hotfix-999").is_err());
        assert!(!is_safe_profile(&json!({"check_bytes": {"0x3c0e59": "00');globalThis.x=1;('"}})));
        assert!(!is_safe_profile(&json!({"address_map": {"0x3c0e59": "0x1;evil()"}})));
        assert!(is_safe_profile(&json!({"address_map": {"0x3c0e59": "0x3c0719"}, "check_bytes": {"0x3c0e59": "4889"}})));
        assert!(remap_source("x", &json!({"image_size": 1, "address_map": {"0x10000": "0x1)"}})).is_err());

        let p265 = resolve_build_profile("steam-26595377").unwrap();
        let mut combined = String::new();
        for name in [
            "hooks/native_control.js",
            "hooks/native_diplomacy.js",
            "hooks/native_deals.js",
            "hooks/native_congress.js",
        ] {
            combined.push_str(read_asset_text(name).unwrap());
            combined.push('\n');
        }
        let remapped = remap_source(&combined, &p265).unwrap();
        assert!(remapped.contains("rpc.exports"));
        // Verify remapped RVA matches steam-26595377 (0x3c0e59 -> 0x3c0719)
        assert!(remapped.contains("0x3c0719"));
        assert!(remapped.contains("holdCongressSegment"));
        assert!(remapped.contains("hasOpenCongressPending"));
        assert!(remapped.contains("resetCongressState"));
        assert!(remapped.contains("clearUnbuiltCongressTransfer"));
        assert!(remapped.contains("wake(1)"));
    }

    #[test]
    fn congress_segment_wait_profile_validation_and_steam_26595377_entry() {
        assert!(is_safe_profile(&json!({
            "congress_segment_wait_rva": 377216,
            "congress_segment_wait_bytes": "4883ec28"
        })));
        assert!(!is_safe_profile(&json!({
            "congress_segment_wait_rva": 377216,
            "congress_segment_wait_bytes": "not_hex"
        })));
        assert!(!is_safe_profile(&json!({
            "congress_segment_wait_rva": 377216,
            "congress_segment_wait_bytes": "488"
        })));
        assert!(!is_safe_profile(&json!({
            "congress_segment_wait_rva": 377216
        })));
        assert!(!is_safe_profile(&json!({
            "congress_segment_wait_bytes": "4883ec28"
        })));

        let p265 = resolve_build_profile("steam-26595377").unwrap();
        assert_eq!(
            p265.get("congress_segment_wait_rva").and_then(|v| v.as_u64()),
            Some(0x5c180)
        );
        let bytes = p265
            .get("congress_segment_wait_bytes")
            .and_then(|v| v.as_str())
            .unwrap();
        assert_eq!(bytes, "4883ec28e8379c2a00488b48504883c050488b5008483bca");
        assert!(is_safe_profile(&p265));
    }

    #[test]
    fn extract_congress_param_values_canonicalizes_key_order() {
        let res_params = vec![
            json!({"key": "PARAM_WORLD_CONGRESS_VOTES", "value": 3}),
            json!({"key": "PARAM_RESOLUTION_SELECTION", "value": 7}),
            json!({"key": "PARAM_RESOLUTION_TYPE", "value": -12345}),
            json!({"key": "PARAM_RESOLUTION_OPTION", "value": 2}),
        ];
        assert_eq!(
            extract_congress_param_values("WORLD_CONGRESS_RESOLUTION_VOTE", &res_params),
            vec![json!(-12345), json!(2), json!(7), json!(3)]
        );

        let disc_params = vec![
            json!({"key": "PARAM_WORLD_CONGRESS_VOTES", "value": -2}),
            json!({"key": "PARAM_PLAYER_TWO", "value": 4}),
            json!({"key": "PARAM_PLAYER_ONE", "value": 1}),
        ];
        assert_eq!(
            extract_congress_param_values("WORLD_CONGRESS_DISCUSSION_VOTE", &disc_params),
            vec![json!(1), json!(4), json!(-2)]
        );

        assert!(extract_congress_param_values("WORLD_CONGRESS_SUBMIT_TURN", &[]).is_empty());
    }

    #[test]
    fn frida_live_rpc_roundtrip_on_hidden_child_process() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 15"])
            .creation_flags(0x0800_0000)
            .spawn()
            .expect("spawn hidden child");
        std::thread::sleep(Duration::from_millis(250));
        let pid = child.id();

        let dev = local_frida_device().unwrap();
        let session = unsafe {
            let mut err: *mut GError = ptr::null_mut();
            let s = frida_device_attach_sync(dev, pid, ptr::null_mut(), ptr::null_mut(), &mut err);
            assert!(err.is_null(), "attach error: {}", take_gerror(err));
            s
        };
        let st = Arc::new(ScriptEventState::new());
        let mut script = FridaScriptHandle::create_and_load(
            session,
            "rpc_test",
            "rpc.exports = { add(a, b) { return a + b; }, noop() {} };",
            st,
        )
        .unwrap();
        let sum = script.call_rpc("add", vec![json!(19), json!(23)], Duration::from_secs(5)).unwrap();
        assert_eq!(sum, json!(42));
        let empty = script.call_rpc("noop", vec![], Duration::from_secs(5)).unwrap();
        assert_eq!(empty, Value::Null);
        script.unload_and_drop();
        unsafe {
            frida_session_detach_sync(session, ptr::null_mut(), ptr::null_mut());
            frida_unref(session);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn deal_race_cancelled_is_nonfatal_while_deal_fault_remains_fatal() {
        let st = ScriptEventState::new();
        let race_msg = json!({
            "type": "send",
            "payload": {
                "event": "external_deal_race_cancelled",
                "reason": "Stale human deal session or draft",
                "from": 1,
                "to": 0,
                "turn": 42
            }
        })
        .to_string();
        handle_script_message_json(&st, &race_msg);
        assert!(
            st.errors.lock().unwrap().is_empty(),
            "external_deal_race_cancelled must never poison fatal state.errors"
        );
        assert_eq!(
            st.deal_race.lock().unwrap().as_deref(),
            Some("Stale human deal session or draft")
        );

        let fault_msg = json!({
            "type": "send",
            "payload": {
                "event": "external_deal_fault",
                "reason": "Human acceptance terms differ from the model offer"
            }
        })
        .to_string();
        handle_script_message_json(&st, &fault_msg);
        let errs = st.errors.lock().unwrap();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("external_deal_fault"));
        assert!(errs[0].contains("Human acceptance terms differ from the model offer"));
    }

    #[test]
    fn native_deals_js_remaps_all_builds_and_enforces_human_deal_unfreeze_and_safety() {
        let deals_js = read_asset_text("hooks/native_deals.js").unwrap();
        // 1. Sessionless Quick Deals guard: never return PENDING(9), sync EQUALIZE_FAILED(10) / REJECTED(2)
        assert!(deals_js.contains("from===human&&[6,7].includes(action)&&session.isNull()"));
        assert!(deals_js.contains("const reply=action===6?10:2;"));
        assert!(deals_js.contains("reason:'SESSIONLESS_QUOTE'"));
        // 2. Single-sided bare INSPECT(7) <1ms sync REJECTED(2)
        assert!(deals_js.contains("function isOneSidedBareInspect(action,from,to,deal)"));
        assert!(deals_js.contains("fromItems===0||toItems===0"));
        assert!(deals_js.contains("reason:'ONE_SIDED_BARE_INSPECT'"));
        assert!(deals_js.contains("typeof c.sync_reject_result==='number'"));
        // 3. Relative age_ms reporting & INSPECT(7) counteroffer parent action
        assert!(deals_js.contains("age_ms:Math.max(0,now-req.received_ms)"));
        assert!(deals_js.contains("![3,4,6,7].includes(parent.action)"));
        // 4. Non-fatal UI race separation & strict fail-closed economic safety on action === 1
        assert!(deals_js.contains("external_deal_race_cancelled"));
        assert!(deals_js.contains("dealFault('Human acceptance terms differ from the model offer');return 9;"));
        assert!(deals_js.contains("!nativeDealsEqual(quoted,deal)"));
        assert!(!deals_js.contains("throw new Error('Stale human deal session or draft')"));
        assert!(!deals_js.contains("throw new Error('Stale or invalid external quote pump')"));
        assert!(!deals_js.contains("throw new Error('Quote session/working terms changed')"));

        // Verify remapping across all verified Steam builds (no unmapped RVAs introduced)
        for build in STEAM_BUILDS {
            let prof = resolve_build_profile(build).unwrap();
            let mut combined = String::new();
            for name in [
                "hooks/native_control.js",
                "hooks/native_diplomacy.js",
                "hooks/native_deals.js",
                "hooks/native_congress.js",
            ] {
                combined.push_str(read_asset_text(name).unwrap());
                combined.push('\n');
            }
            let remapped = remap_source(&combined, &prof).unwrap();
            assert!(remapped.contains("isOneSidedBareInspect"));
            assert!(remapped.contains("external_deal_race_cancelled"));
        }
    }
}
