//! Pure-Rust C-ABI Inference + 1-Ply FairIntel Lookahead DLL for EnemiesMind v0.2.0.
//!
//! Exports panic-safe C-ABI symbols:
//!   - `em_init(emw_path_utf8, allchar_e2ew_path_utf8) -> i32`
//!   - `em_decide(json_payload_utf8, out_buf, out_cap) -> i32`
//!   - `em_ambush_init(ambush_emw_path_utf8) -> i32`
//!   - `em_ambush_supports_elite() -> i32`
//!   - `em_ambush_decide(json_payload_utf8, out_buf, out_cap) -> i32`
//!   - `em_shutdown()`
//!   - `em_last_error(out_buf, out_cap) -> i32`

pub mod ambush_model;
pub mod id_normalizer;
pub mod lookahead;
pub mod model;
pub mod obs_encoder;

use std::ffi::{c_char, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use serde_json::{json, Value};
use sts2_e2e::net::E2eNet;

use crate::ambush_model::AmbushNet;
use crate::id_normalizer::IdNormalizer;
use crate::lookahead::decide_with_engine;
use crate::model::EnemiesMindNet;

pub const VERSION: &str = "v0.2.0";
pub const BACKEND_NAME: &str = "CPU Native";

pub struct NativeEngine {
    pub normalizer: IdNormalizer,
    pub em_net: EnemiesMindNet,
    pub allchar_net: Option<E2eNet>,
}

static ENGINE: OnceLock<RwLock<Option<Arc<NativeEngine>>>> = OnceLock::new();
static AMBUSH_NET: OnceLock<RwLock<Option<Arc<AmbushNet>>>> = OnceLock::new();
static SHARED_NORMALIZER: OnceLock<IdNormalizer> = OnceLock::new();
static LAST_ERROR: OnceLock<Mutex<String>> = OnceLock::new();

fn engine_lock() -> &'static RwLock<Option<Arc<NativeEngine>>> {
    ENGINE.get_or_init(|| RwLock::new(None))
}

fn ambush_lock() -> &'static RwLock<Option<Arc<AmbushNet>>> {
    AMBUSH_NET.get_or_init(|| RwLock::new(None))
}

fn shared_normalizer() -> &'static IdNormalizer {
    SHARED_NORMALIZER.get_or_init(IdNormalizer::new)
}

fn set_last_error(msg: impl Into<String>) {
    let m = LAST_ERROR.get_or_init(|| Mutex::new(String::new()));
    if let Ok(mut guard) = m.lock() {
        *guard = msg.into();
    }
}

fn clear_last_error() {
    set_last_error(String::new());
}

fn panic_to_string(p: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "Rust panic".to_owned()
    }
}

unsafe fn read_c_str_opt(ptr: *const c_char) -> Result<Option<String>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    let s = CStr::from_ptr(ptr)
        .to_str()
        .map_err(|e| format!("invalid UTF-8 string: {e}"))?;
    Ok(Some(s.to_owned()))
}

unsafe fn write_out_buf(bytes: &[u8], out_buf: *mut c_char, out_cap: usize) -> i32 {
    if out_buf.is_null() || out_cap == 0 {
        return -4;
    }
    if bytes.len() + 1 > out_cap {
        return -4;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf.cast::<u8>(), bytes.len());
    *out_buf.add(bytes.len()) = 0;
    bytes.len() as i32
}

/// Initialize the native EnemiesMind engine from `.emw` and `.e2ew` weight files.
///
/// - `emw_path_utf8`: required UTF-8 path to `enemiesmind_v0_1_0.emw`.
/// - `allchar_e2ew_path_utf8`: optional UTF-8 path to `allchar.e2ew` (if null or empty,
///   Raw Neural still initializes and Lookahead cleanly falls back to Raw).
///
/// Returns `0` on success, negative error code on failure.
#[no_mangle]
pub extern "C" fn em_init(
    emw_path_utf8: *const c_char,
    allchar_e2ew_path_utf8: *const c_char,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();

        let emw_path = match unsafe { read_c_str_opt(emw_path_utf8) } {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            Ok(_) => {
                set_last_error("em_init: emw_path_utf8 is null or empty");
                return -1;
            }
            Err(e) => {
                set_last_error(format!("em_init: emw_path_utf8 {e}"));
                return -1;
            }
        };

        let e2ew_path = match unsafe { read_c_str_opt(allchar_e2ew_path_utf8) } {
            Ok(opt) => opt.filter(|s| !s.trim().is_empty()),
            Err(e) => {
                set_last_error(format!("em_init: allchar_e2ew_path_utf8 {e}"));
                return -1;
            }
        };

        let emw_bytes = match std::fs::read(Path::new(&emw_path)) {
            Ok(b) => b,
            Err(e) => {
                set_last_error(format!("em_init: failed reading {emw_path:?}: {e}"));
                return -2;
            }
        };
        let em_net = match EnemiesMindNet::from_bytes(&emw_bytes) {
            Ok(net) => net,
            Err(e) => {
                set_last_error(format!("em_init: failed loading EMW {emw_path:?}: {e}"));
                return -2;
            }
        };

        let allchar_net = if let Some(path) = e2ew_path {
            let e2ew_bytes = match std::fs::read(Path::new(&path)) {
                Ok(b) => b,
                Err(e) => {
                    set_last_error(format!("em_init: failed reading {path:?}: {e}"));
                    return -3;
                }
            };
            match E2eNet::from_bytes(&e2ew_bytes) {
                Ok(net) => Some(net),
                Err(e) => {
                    set_last_error(format!("em_init: failed loading E2EW {path:?}: {e}"));
                    return -3;
                }
            }
        } else {
            None
        };

        // Pre-warm engine registries and ID normalizer once during async startup.
        sts2_content::cards::dispatch::install_default_registry();
        sts2_content::relics::dispatch::ensure_installed();
        sts2_content::potions::dispatch::ensure_installed();
        let normalizer = IdNormalizer::new();

        let engine = Arc::new(NativeEngine {
            normalizer,
            em_net,
            allchar_net,
        });

        match engine_lock().write() {
            Ok(mut guard) => {
                *guard = Some(engine);
                0
            }
            Err(_) => {
                set_last_error("em_init: engine RwLock poisoned");
                -99
            }
        }
    }));

    match res {
        Ok(code) => code,
        Err(p) => {
            set_last_error(format!("em_init panic: {}", panic_to_string(p)));
            -99
        }
    }
}

/// Evaluate a combat decision request (`json_payload_utf8`) and write UTF-8 JSON into `out_buf`.
///
/// Returns positive byte length written (excluding NUL) on success, negative error code on failure.
#[no_mangle]
pub extern "C" fn em_decide(
    json_payload_utf8: *const c_char,
    out_buf: *mut c_char,
    out_cap: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let t0 = Instant::now();

        let json_str = match unsafe { read_c_str_opt(json_payload_utf8) } {
            Ok(Some(s)) => s,
            Ok(None) => {
                set_last_error("em_decide: json_payload_utf8 is null");
                return -1;
            }
            Err(e) => {
                set_last_error(format!("em_decide: {e}"));
                return -1;
            }
        };

        let engine = match engine_lock().read() {
            Ok(guard) => match guard.as_ref() {
                Some(eng) => Arc::clone(eng),
                None => {
                    set_last_error("em_decide: engine not initialized");
                    return -2;
                }
            },
            Err(_) => {
                set_last_error("em_decide: engine RwLock poisoned");
                return -99;
            }
        };

        let payload: Value = match serde_json::from_str::<Value>(&json_str) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                set_last_error("em_decide: JSON payload must be an object");
                return -3;
            }
            Err(e) => {
                set_last_error(format!("em_decide: invalid JSON: {e}"));
                return -3;
            }
        };

        let return_logits = payload
            .get("return_logits")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let enemy_row = engine.normalizer.normalize_decide_request(&payload);
        let decision = match decide_with_engine(
            &engine.em_net,
            engine.allchar_net.as_ref(),
            &payload,
            &enemy_row,
        ) {
            Ok(d) => d,
            Err(e) => {
                set_last_error(format!("em_decide: {e}"));
                return -3;
            }
        };

        let latency_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        let probs_rounded: Vec<f64> = decision
            .probs
            .iter()
            .map(|&p| (p * 1_000_000.0).round() / 1_000_000.0)
            .collect();

        let mut resp = json!({
            "choice_index": decision.chosen_idx,
            "chosen_idx": decision.chosen_idx,
            "move_id": decision.move_id,
            "used_lookahead": decision.used_lookahead,
            "lookahead_k": decision.lookahead_k,
            "latency_ms": latency_ms,
            "backend": BACKEND_NAME,
            "version": VERSION,
            "lookahead_ready": engine.allchar_net.is_some(),
            "probs": probs_rounded,
        });

        if return_logits {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("raw_logits".to_owned(), json!(decision.raw_logits));
                obj.insert("value".to_owned(), json!(decision.value));
            }
        }
        if let Some(reason) = decision.fallback_reason {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("fallback_reason".to_owned(), json!(reason));
            }
        }
        if let Some(warn) = decision.warning {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("warning".to_owned(), json!(warn));
            }
        }

        let out_bytes = match serde_json::to_vec(&resp) {
            Ok(b) => b,
            Err(e) => {
                set_last_error(format!("em_decide: serialize error: {e}"));
                return -3;
            }
        };

        unsafe { write_out_buf(&out_bytes, out_buf, out_cap) }
    }));

    match res {
        Ok(code) => code,
        Err(p) => {
            set_last_error(format!("em_decide panic: {}", panic_to_string(p)));
            -99
        }
    }
}

/// Initialize the native Ambush Director (`ambush_v0_2_0.emw` EMAMB2 or `ambush_v0_1_0.emw` EMW1). Panic-safe.
///
/// Returns `0` on success, negative error code on failure.
#[no_mangle]
pub extern "C" fn em_ambush_init(ambush_emw_path_utf8: *const c_char) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();

        let ambush_path = match unsafe { read_c_str_opt(ambush_emw_path_utf8) } {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            Ok(_) => {
                set_last_error("em_ambush_init: ambush_emw_path_utf8 is null or empty");
                return -1;
            }
            Err(e) => {
                set_last_error(format!("em_ambush_init: ambush_emw_path_utf8 {e}"));
                return -1;
            }
        };

        let bytes = match std::fs::read(Path::new(&ambush_path)) {
            Ok(b) => b,
            Err(e) => {
                set_last_error(format!(
                    "em_ambush_init: failed reading {ambush_path:?}: {e}"
                ));
                return -2;
            }
        };

        let net = match AmbushNet::from_bytes(&bytes) {
            Ok(n) => Arc::new(n),
            Err(e) => {
                set_last_error(format!(
                    "em_ambush_init: failed loading {ambush_path:?}: {e}"
                ));
                return -2;
            }
        };

        // Ensure shared ID normalizer is warmed up once during async init.
        let _ = shared_normalizer();

        match ambush_lock().write() {
            Ok(mut guard) => {
                *guard = Some(net);
                0
            }
            Err(_) => {
                set_last_error("em_ambush_init: ambush RwLock poisoned");
                -99
            }
        }
    }));

    match res {
        Ok(code) => code,
        Err(p) => {
            set_last_error(format!("em_ambush_init panic: {}", panic_to_string(p)));
            -99
        }
    }
}

/// Returns `1` if the loaded Ambush model supports Elite Ambush (`EMAMB2`), `0` otherwise.
#[no_mangle]
pub extern "C" fn em_ambush_supports_elite() -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        match ambush_lock().read() {
            Ok(guard) => guard.as_ref().map_or(0, |net| i32::from(net.supports_elite)),
            Err(_) => 0,
        }
    }));
    res.unwrap_or(0)
}

/// Evaluate a Normal or Elite Ambush decision (`json_payload_utf8`) and write UTF-8 JSON into `out_buf`.
///
/// Output JSON:
/// `{"should_ambush": bool, "room_kind": int, "target_slot": int, "target_encounter_id": str, "advantage": float, "tau_hold": float, "latency_ms": float, "format": str, "supports_elite": bool}`
///
/// Returns positive byte length written (excluding NUL) on success, negative error code on failure.
#[no_mangle]
pub extern "C" fn em_ambush_decide(
    json_payload_utf8: *const c_char,
    out_buf: *mut c_char,
    out_cap: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let t0 = Instant::now();

        let json_str = match unsafe { read_c_str_opt(json_payload_utf8) } {
            Ok(Some(s)) => s,
            Ok(None) => {
                set_last_error("em_ambush_decide: json_payload_utf8 is null");
                return -1;
            }
            Err(e) => {
                set_last_error(format!("em_ambush_decide: {e}"));
                return -1;
            }
        };

        let ambush_net = match ambush_lock().read() {
            Ok(guard) => match guard.as_ref() {
                Some(net) => Arc::clone(net),
                None => {
                    set_last_error("em_ambush_decide: ambush model not initialized");
                    return -2;
                }
            },
            Err(_) => {
                set_last_error("em_ambush_decide: ambush RwLock poisoned");
                return -99;
            }
        };

        let payload: Value = match serde_json::from_str::<Value>(&json_str) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                set_last_error("em_ambush_decide: JSON payload must be an object");
                return -3;
            }
            Err(e) => {
                set_last_error(format!("em_ambush_decide: invalid JSON: {e}"));
                return -3;
            }
        };

        let return_debug = payload
            .get("return_debug")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let dec = ambush_net.decide_from_json(shared_normalizer(), &payload);
        let latency_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;

        let mut resp = json!({
            "should_ambush": dec.should_ambush,
            "room_kind": dec.room_kind,
            "target_slot": dec.target_slot,
            "target_encounter_id": dec.target_encounter_id,
            "advantage": dec.advantage,
            "tau_hold": dec.tau_hold,
            "latency_ms": latency_ms,
            "format": ambush_net.format_magic(),
            "supports_elite": ambush_net.supports_elite,
        });

        if return_debug {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("d_default".to_owned(), json!(dec.d_default));
                obj.insert("best_adv".to_owned(), json!(dec.best_adv));
                obj.insert("effective_tau".to_owned(), json!(dec.effective_tau));
                obj.insert("delta".to_owned(), json!(dec.delta));
                obj.insert(
                    "cand_d_hats".to_owned(),
                    json!(dec
                        .cand_d_hats
                        .iter()
                        .map(|(s, eid, d)| json!({"slot": s, "encounter_id": eid, "d_hat": d}))
                        .collect::<Vec<_>>()),
                );
            }
        }

        let out_bytes = match serde_json::to_vec(&resp) {
            Ok(b) => b,
            Err(e) => {
                set_last_error(format!("em_ambush_decide: serialize error: {e}"));
                return -3;
            }
        };

        unsafe { write_out_buf(&out_bytes, out_buf, out_cap) }
    }));

    match res {
        Ok(code) => code,
        Err(p) => {
            set_last_error(format!("em_ambush_decide panic: {}", panic_to_string(p)));
            -99
        }
    }
}

/// Shut down and release native engine memory. Panic-safe.
#[no_mangle]
pub extern "C" fn em_shutdown() {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(mut guard) = engine_lock().write() {
            *guard = None;
        }
        if let Ok(mut guard) = ambush_lock().write() {
            *guard = None;
        }
    }));
}

/// Copy the last error message (if any) into `out_buf` as NUL-terminated UTF-8.
#[no_mangle]
pub extern "C" fn em_last_error(out_buf: *mut c_char, out_cap: usize) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let msg = LAST_ERROR
            .get_or_init(|| Mutex::new(String::new()))
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        unsafe { write_out_buf(msg.as_bytes(), out_buf, out_cap) }
    }));
    res.unwrap_or(-99)
}
