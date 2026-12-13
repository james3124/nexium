//! Backend-agnostic JavaScript engine model (Phase 1 of
//! `docs/V8_CDP_PLAN.md`).
//!
//! This file is intentionally **not wired in yet**: `javascript/mod.rs`
//! does not declare it, and the parent integration step adds
//! `pub mod engine;` only after the concurrent `mod.rs` work lands.
//! Keeping it self-contained (std + `serde_json`, both already crate
//! dependencies) lets the Boa and V8 backends be built against this
//! model without touching the existing session skeleton.
//!
//! Thread-affinity rules (the contract every backend must keep):
//!
//! - An [`EngineHost`] lives on exactly one OS thread: the dedicated
//!   `nexium-js` thread that already owns each `ScriptSession`
//!   (`javascript/mod.rs`). `new_context`, `eval`, `eval_module` and
//!   `perform_microtasks` may only be called from that thread.
//! - Backend-native handles (Boa `JsObject`, V8 `Local`/`Global`) never
//!   leave that thread and never appear in these types. Cross-thread
//!   traffic uses only [`JsOutcome`], [`JsFailure`], strings and
//!   numeric object ids, over the existing `SessionCommand` channels.
//! - `terminate` is the single exception: it takes `&self`, is safe to
//!   call from a watchdog thread, and for V8 forwards to a cloned
//!   `IsolateHandle::terminate_execution`. A Boa backend has no safe
//!   cross-thread kill, so its `terminate` only records a flag that is
//!   honoured at the next host checkpoint.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde_json::{Number, Value as JsonValue};

/// Which JavaScript engine backs a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EngineKind {
    /// Current embedded engine (`boa_engine`); the default.
    #[default]
    Boa,
    /// V8 via the `v8` crate (denoland/rusty_v8), behind the `v8`
    /// Cargo feature. See `examples/v8_spike.rs`.
    V8,
}

impl EngineKind {
    /// Stable config spelling (`config.rs::javascript_engine`).
    pub fn as_str(&self) -> &'static str {
        match self {
            EngineKind::Boa => "boa",
            EngineKind::V8 => "v8",
        }
    }

    /// Parse a config value (`"boa"` / `"v8"`, case-insensitive;
    /// `"rusty_v8"` / `"rusty-v8"` are accepted as aliases for V8, and
    /// an empty string means the default). Unknown values are an error
    /// here; use [`EngineKind::from_config`] for the lenient path.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "boa" => Ok(EngineKind::Boa),
            "v8" | "rusty_v8" | "rusty-v8" => Ok(EngineKind::V8),
            other => Err(format!(
                "unknown javascript_engine {other:?} (expected \"boa\" or \"v8\")"
            )),
        }
    }

    /// Lenient config path: unknown or empty values fall back to the
    /// default ([`EngineKind::Boa`]) rather than failing session setup.
    pub fn from_config(raw: &str) -> Self {
        Self::parse(raw).unwrap_or_default()
    }
}

impl FromStr for EngineKind {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Options shared by both backends. The parent integration maps these
/// from `Config` (`javascript_engine`, `javascript_max_runtime_ms`,
/// `javascript_heap_limit_mb`) and `ScriptOptions::max_runtime`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineOptions {
    pub kind: EngineKind,
    /// Runtime budget per host-dispatched task. For V8 this becomes a
    /// hard watchdog deadline (`IsolateHandle::terminate_execution`,
    /// Phase 2/3); for Boa it keeps today's semantics (checked between
    /// timers, plus the loop-iteration limit).
    pub max_runtime: Duration,
    /// Per-isolate heap limit in MiB. `0` = engine default (no
    /// Nexium-imposed limit). Ignored by the Boa backend.
    pub heap_limit_mb: usize,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            kind: EngineKind::default(),
            // Mirrors `ScriptOptions::default` and
            // `Config::javascript_max_runtime_ms` (2000 ms).
            max_runtime: Duration::from_millis(2000),
            heap_limit_mb: 0,
        }
    }
}

impl EngineOptions {
    pub fn new(kind: EngineKind, max_runtime: Duration, heap_limit_mb: usize) -> Self {
        Self {
            kind,
            max_runtime,
            heap_limit_mb,
        }
    }

    /// Build from the raw `Config` field values, so this module does
    /// not need to import `crate::config` (keeps it self-contained).
    pub fn from_config_values(engine: &str, max_runtime_ms: u64, heap_limit_mb: usize) -> Self {
        Self {
            kind: EngineKind::from_config(engine),
            max_runtime: Duration::from_millis(max_runtime_ms),
            heap_limit_mb,
        }
    }
}

/// Element kind of a [`JsValue::TypedArray`]; the bytes are stored
/// little-endian, ready to copy into a backend typed array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsTypedArrayKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
}

impl JsTypedArrayKind {
    /// JavaScript constructor name, e.g. `"Uint8Array"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            JsTypedArrayKind::Int8 => "Int8Array",
            JsTypedArrayKind::Uint8 => "Uint8Array",
            JsTypedArrayKind::Uint8Clamped => "Uint8ClampedArray",
            JsTypedArrayKind::Int16 => "Int16Array",
            JsTypedArrayKind::Uint16 => "Uint16Array",
            JsTypedArrayKind::Int32 => "Int32Array",
            JsTypedArrayKind::Uint32 => "Uint32Array",
            JsTypedArrayKind::Float32 => "Float32Array",
            JsTypedArrayKind::Float64 => "Float64Array",
            JsTypedArrayKind::BigInt64 => "BigInt64Array",
            JsTypedArrayKind::BigUint64 => "BigUint64Array",
        }
    }

    fn is_8bit(&self) -> bool {
        matches!(
            self,
            JsTypedArrayKind::Int8 | JsTypedArrayKind::Uint8 | JsTypedArrayKind::Uint8Clamped
        )
    }
}

/// Backend-agnostic value that may cross the JS-thread boundary.
///
/// A backend converts its native value into this enum *on the JS
/// thread* (where handles are valid) and sends only this plain data
/// back over the session channels. Object identity crosses as a
/// numeric registry id; the rooted backend handle stays behind.
#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    /// Decimal string, so integers beyond `i64`/`u64`/`f64` precision
    /// survive the crossing exactly. The receiving backend parses it.
    BigInt(String),
    /// Rooted object handle id (`obj-<n>` in CDP terms); see
    /// [`JsValue::object_id_string`]. Data is *not* copied by value.
    Object(u64),
    /// By-value array snapshot. Backends must bound conversion
    /// (depth/length) before building this; it is not size-capped here.
    Array(Vec<JsValue>),
    /// Typed-array bytes (little-endian) plus the element kind needed
    /// to reinterpret them on the other side.
    TypedArray {
        kind: JsTypedArrayKind,
        bytes: Vec<u8>,
    },
}

impl JsValue {
    pub fn is_undefined(&self) -> bool {
        matches!(self, JsValue::Undefined)
    }

    pub fn is_null(&self) -> bool {
        matches!(self, JsValue::Null)
    }

    /// Numeric registry id if this value is an object handle.
    pub fn as_object_id(&self) -> Option<u64> {
        match self {
            JsValue::Object(id) => Some(*id),
            _ => None,
        }
    }

    /// CDP-facing handle spelling, `obj-<n>` (plan design decision 4).
    pub fn object_id_string(id: u64) -> String {
        format!("obj-{id}")
    }

    /// Convert to the JSON shape used at the existing session
    /// boundary (`SessionCommand::Evaluate` replies carry
    /// `serde_json::Value`).
    ///
    /// Lossy corners, documented rather than hidden: `undefined` and
    /// non-finite numbers become `null` (JSON has neither); `bigint`
    /// becomes its decimal *string* (exact, but not a JSON number);
    /// `Object(id)` becomes the `"obj-<id>"` string — by-value object
    /// data must be resolved by the backend before crossing, this
    /// fallback never fabricates data; typed arrays become arrays of
    /// raw byte values (element view is the caller's job via `kind`).
    pub fn to_json(&self) -> JsonValue {
        match self {
            JsValue::Undefined | JsValue::Null => JsonValue::Null,
            JsValue::Bool(value) => JsonValue::Bool(*value),
            JsValue::Number(value) => Number::from_f64(*value)
                .map(JsonValue::Number)
                .unwrap_or(JsonValue::Null),
            JsValue::String(value) | JsValue::BigInt(value) => JsonValue::String(value.clone()),
            JsValue::Object(id) => JsonValue::String(Self::object_id_string(*id)),
            JsValue::Array(items) => {
                JsonValue::Array(items.iter().map(|item| item.to_json()).collect())
            }
            JsValue::TypedArray { bytes, .. } => JsonValue::Array(
                bytes
                    .iter()
                    .map(|byte| JsonValue::Number(Number::from(*byte)))
                    .collect(),
            ),
        }
    }
}

impl fmt::Display for JsValue {
    /// Approximate JS `String(value)` for plain data. Backends that
    /// need exact engine `String()` semantics do that conversion on
    /// the JS thread before crossing; this is for host-side display
    /// of already-crossed values. Objects render as
    /// `[object Object]`; only 8-bit typed arrays render element-wise
    /// (wider kinds render as `[object <Kind>Array]`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsValue::Undefined => f.write_str("undefined"),
            JsValue::Null => f.write_str("null"),
            JsValue::Bool(value) => write!(f, "{value}"),
            JsValue::Number(value) => {
                if value.is_nan() {
                    f.write_str("NaN")
                } else if value.is_infinite() {
                    f.write_str(if *value > 0.0 {
                        "Infinity"
                    } else {
                        "-Infinity"
                    })
                } else if *value == 0.0 {
                    f.write_str("0")
                } else {
                    write!(f, "{value}")
                }
            }
            JsValue::String(value) | JsValue::BigInt(value) => f.write_str(value),
            JsValue::Object(_) => f.write_str("[object Object]"),
            JsValue::Array(items) => {
                // JS Array#toString: elements joined with ",", with
                // null/undefined rendering as empty.
                let rendered: Vec<String> = items
                    .iter()
                    .map(|item| match item {
                        JsValue::Undefined | JsValue::Null => String::new(),
                        other => other.to_string(),
                    })
                    .collect();
                f.write_str(&rendered.join(","))
            }
            JsValue::TypedArray { kind, bytes } => {
                if kind.is_8bit() {
                    let rendered: Vec<String> = bytes.iter().map(|byte| byte.to_string()).collect();
                    f.write_str(&rendered.join(","))
                } else {
                    write!(f, "[object {}]", kind.as_str())
                }
            }
        }
    }
}

/// Successful result of one `eval`/`eval_module` call.
#[derive(Clone, Debug, PartialEq)]
pub struct JsOutcome {
    pub value: JsValue,
}

impl JsOutcome {
    pub fn new(value: JsValue) -> Self {
        Self { value }
    }

    pub fn undefined() -> Self {
        Self {
            value: JsValue::Undefined,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        self.value.to_json()
    }
}

impl From<JsValue> for JsOutcome {
    fn from(value: JsValue) -> Self {
        Self::new(value)
    }
}

/// Why evaluation failed. `Timeout` and `Terminated` are deliberately
/// distinct: a watchdog kill surfaces as `Terminated` internally and
/// is only mapped to the existing session timeout error shape at the
/// `mod.rs` boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsFailureKind {
    /// Host watchdog budget (`EngineOptions::max_runtime`) expired.
    Timeout,
    /// Uncaught script exception (or host-side evaluation error).
    Exception,
    /// Execution was force-terminated (V8 `terminate_execution`).
    Terminated,
}

/// Backend-agnostic evaluation failure crossing the JS-thread boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsFailure {
    pub message: String,
    /// Formatted stack trace, when the backend captured one.
    pub stack: Option<String>,
    pub kind: JsFailureKind,
}

impl JsFailure {
    pub fn exception(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stack: None,
            kind: JsFailureKind::Exception,
        }
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stack: None,
            kind: JsFailureKind::Timeout,
        }
    }

    pub fn terminated() -> Self {
        Self {
            message: "script execution terminated".to_owned(),
            stack: None,
            kind: JsFailureKind::Terminated,
        }
    }

    pub fn with_stack(mut self, stack: impl Into<String>) -> Self {
        self.stack = Some(stack.into());
        self
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == JsFailureKind::Timeout
    }

    pub fn is_terminated(&self) -> bool {
        self.kind == JsFailureKind::Terminated
    }
}

impl fmt::Display for JsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JsFailure {}

impl From<String> for JsFailure {
    /// Plain messages are treated as script exceptions; use the
    /// `timeout`/`terminated` constructors for the other kinds.
    fn from(message: String) -> Self {
        Self::exception(message)
    }
}

/// One page/worker JavaScript context on the JS thread (Phase 1
/// sketch; Phase 2 provides the V8 implementation, Boa wraps the
/// existing `Context`).
///
/// Implementations are concrete types owned by the session thread,
/// not trait objects: [`EngineHost::new_context`] is an associated
/// function and native contexts are `!Send` in both backends, so the
/// session holds an enum/dispatch over the concrete backend types.
///
/// Value conversion (`to_json`/`to_string`) lives on [`JsValue`]
/// rather than on this trait: conversion happens on the JS thread
/// while producing the [`JsOutcome`], after which the value is plain
/// data either backend can render.
pub trait EngineHost: Sized {
    /// Create the backend context/isolate for one session. Must be
    /// called on the thread that will own the returned host (the
    /// `nexium-js` thread), and applies
    /// [`EngineOptions::heap_limit_mb`] where the backend supports it.
    fn new_context(options: &EngineOptions) -> Result<Self, JsFailure>;

    /// Engine behind this host.
    fn kind(&self) -> EngineKind;

    /// Evaluate classic-script `code`. `name` is the source name/URL
    /// for stack traces (`None` for anonymous/eval code). Runs on the
    /// owning JS thread only.
    fn eval(&mut self, code: &str, name: Option<&str>) -> Result<JsOutcome, JsFailure>;

    /// Compile, link, instantiate and evaluate a module. Module
    /// resolution hooks (import maps, fetch, CORS/MIME gates) are
    /// host-side and installed by `new_context`; this call performs
    /// a microtask checkpoint before returning so top-level await has
    /// settled (or reports the module's rejection as `Err`).
    fn eval_module(&mut self, code: &str, name: Option<&str>) -> Result<JsOutcome, JsFailure>;

    /// Microtask checkpoint — the equivalent of Boa `run_jobs` /
    /// `drain_ready` in `mod.rs` and V8
    /// `perform_microtask_checkpoint`. Host-driven only; timer and
    /// network tasks stay host-scheduled between checkpoints.
    fn perform_microtasks(&mut self);

    /// Force-terminate any running script. The **only** method safe
    /// to call from another thread (watchdog): V8 forwards to its
    /// `IsolateHandle`. Returns `false` when no isolate/context was
    /// running or the termination request could not be delivered.
    fn terminate(&self) -> bool;

    /// Drop the rooted handle for `id`, if this backend registered
    /// one. Phase 2 adds the bounded object registry; the default
    /// (no registry) reports `false`.
    fn release_object(&mut self, _id: u64) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_kind_parses_config_spellings() {
        assert_eq!(EngineKind::parse("boa").unwrap(), EngineKind::Boa);
        assert_eq!(EngineKind::parse(" V8 ").unwrap(), EngineKind::V8);
        assert_eq!(EngineKind::parse("rusty_v8").unwrap(), EngineKind::V8);
        assert_eq!(EngineKind::parse("").unwrap(), EngineKind::Boa);
        assert!(EngineKind::parse("spidermonkey").is_err());
        assert_eq!(EngineKind::from_config("spidermonkey"), EngineKind::Boa);
        assert_eq!("v8".parse::<EngineKind>().unwrap(), EngineKind::V8);
    }

    #[test]
    fn engine_options_from_config_values() {
        let options = EngineOptions::from_config_values("v8", 2500, 128);
        assert_eq!(options.kind, EngineKind::V8);
        assert_eq!(options.max_runtime, Duration::from_millis(2500));
        assert_eq!(options.heap_limit_mb, 128);
        assert_eq!(EngineOptions::default().kind, EngineKind::Boa);
        assert_eq!(
            EngineOptions::default().max_runtime,
            Duration::from_millis(2000)
        );
    }

    #[test]
    fn js_value_to_json_shapes() {
        assert_eq!(JsValue::Undefined.to_json(), JsonValue::Null);
        assert_eq!(JsValue::Number(2.0).to_json(), serde_json::json!(2.0));
        assert_eq!(JsValue::Number(f64::NAN).to_json(), JsonValue::Null);
        assert_eq!(
            JsValue::BigInt("9007199254740993".to_owned()).to_json(),
            serde_json::json!("9007199254740993")
        );
        assert_eq!(
            JsValue::Object(7).to_json(),
            JsonValue::String("obj-7".to_owned())
        );
        assert_eq!(
            JsValue::Array(vec![JsValue::Bool(true), JsValue::Null]).to_json(),
            serde_json::json!([true, null])
        );
        assert_eq!(
            JsValue::TypedArray {
                kind: JsTypedArrayKind::Uint8,
                bytes: vec![1, 255],
            }
            .to_json(),
            serde_json::json!([1, 255])
        );
    }

    #[test]
    fn js_value_display_and_failure_kinds() {
        assert_eq!(JsValue::Number(-0.0).to_string(), "0");
        assert_eq!(
            JsValue::Array(vec![
                JsValue::Number(1.0),
                JsValue::Null,
                JsValue::String("x".to_owned()),
            ])
            .to_string(),
            "1,,x"
        );
        let failure = JsFailure::terminated().with_stack("at <spike>:1:1");
        assert!(failure.is_terminated());
        assert!(!failure.is_timeout());
        assert_eq!(failure.kind, JsFailureKind::Terminated);
        assert_eq!(failure.stack.as_deref(), Some("at <spike>:1:1"));
        assert_eq!(
            JsFailure::from("boom".to_owned()).kind,
            JsFailureKind::Exception
        );
    }
}
