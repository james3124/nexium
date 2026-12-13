//! A focused IndexedDB subset persisted per profile and origin: open/upgrade,
//! object stores, transactions, get/put/delete/getAll/getKey/count, key
//! ranges (`IDBKeyRange`), autoIncrement key generators, secondary indexes
//! (including unique constraints), cursors with direction control, and
//! compound (array) keys.
//!
//! Cross-runtime freshness (multiple runtimes/tabs/processes sharing one
//! profile directory): each in-memory database tracks a fingerprint
//! (mtime + length + FNV-1a hash) of the file it was loaded from or last
//! persisted to, plus the content of that file as a merge baseline.
//! `ensure_loaded` re-reads the file when the fingerprint changed and no
//! transaction of this runtime has uncommitted writes in flight, so an
//! already-open runtime observes other runtimes' committed writes without
//! reopening the database. While a transaction is dirty (writes applied
//! in memory, persist deferred) the reload is deferred: at transaction
//! completion — before the deferred persist — this runtime's delta since
//! the baseline is replayed onto the newer on-disk state (per-key 3-way
//! merge: keys this runtime added/changed/deleted win for those keys,
//! everything else comes from disk; see `merge_delta`). An aborted
//! transaction discards its delta; the next clean access reloads disk
//! state wholesale. In in-memory mode (`indexeddb_dir` is `None`) there is
//! no file and freshness is a no-op. This is best-effort within the
//! single-runtime task model: two runtimes racing between the check and
//! the atomic rename can still lose a whole-file write (last rename wins,
//! the documented same-key concurrent-write rule, unchanged by blocking).
//!
//! Cross-runtime connection registry / blocking (process-local): a static
//! registry keyed by database file path (or, in in-memory mode, by database
//! name alone — there is no file and no cross-process coordination either
//! way) tracks every open connection by a process-unique connection id.
//! An upgrade open that would bump the version while other connections
//! (different connection ids, including another `IDBDatabase` object in
//! the same runtime) are registered does not bump or upgrade yet: the
//! opener's request fires `onblocked` and stays pending in the registry.
//! `process_one` — the per-runtime task pump behind `drive_event_loop` /
//! `drain_ready` — polls the registry on entry: a runtime holding a
//! blocking connection fires that connection's `onversionchange` exactly
//! once per pending upgrade/delete, and the blocked opener's runtime
//! completes the pending upgrade (or delete) once no other connections
//! remain registered, re-checking at execution time. Equal/lower version
//! opens never block; failed opens never register. Polling is therefore
//! pump-driven: a blocked request only progresses when its runtime (and,
//! for `onversionchange`, the blocking connection's runtime) next pumps
//! the task queue — issuing any further operation or evaluation does so.
//! Separate processes are not coordinated (the registry is in-process
//! memory); a runtime that exits without `close()` has its connections
//! dropped best-effort via a thread-local cleanup hook.
//!
//! Stored values use the structured-clone codec (`clone_to_json` /
//! `clone_from_json` below) rather than plain JSON: values that JSON cannot
//! represent (`undefined`, `NaN`/infinities/`-0`, `bigint`, `Date`,
//! `RegExp`, `Map`/`Set`, binary buffers, `Error`, shared references and
//! cycles) are wrapped in tag objects keyed by `$nexium_clone`, while
//! plain JSON-compatible values stay plain so older files and downgrade
//! readers keep working (old code reading a new file sees tags as ordinary
//! objects — a degraded but non-crashing read). Files written before this
//! codec carry no `format_version` (0) and their values are plain JSON
//! forever: on load they are escaped so a plain object that merely looks
//! like a tag is never reinterpreted. New files carry
//! `format_version: 1` (the version gate). Residual collision risk is
//! limited to hand-crafted format-version-1 files (or worker /
//! `structuredClone` transports, which are always tag-aware) containing
//! a plain object that exactly matches a tag shape; values written by
//! this codec escape such objects on encode.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use base64::Engine as _;
use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::{
    AlignedVec, JsArray, JsArrayBuffer, JsDataView, JsDate, JsMap, JsRegExp, JsSet, JsTypedArray,
};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsBigInt, JsObject, JsResult, JsString, JsValue, NativeFunction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{host_error, js_string_value, string_arg, with_state};
use crate::storage::{read_locked, write_atomic};

const REQUEST_STORE_KEY: &str = "__nexium_idb_requests";
const TX_STORE_KEY: &str = "__nexium_idb_txs";
const DB_NAME_KEY: &str = "__nexium_idb_name";
const STORE_NAME_KEY: &str = "__nexium_idb_store";
const INDEX_NAME_KEY: &str = "__nexium_idb_index";
const TX_ID_KEY: &str = "__nexium_idb_tx";
const RANGE_KEY: &str = "__nexium_idb_range";
const CURSOR_MARK_KEY: &str = "__nexium_idb_cursor_mark";
const CURSOR_REQUEST_KEY: &str = "__nexium_idb_cursor_request";
const CURSOR_DIRECTION_KEY: &str = "__nexium_idb_cursor_direction";
const CURSOR_PRIMARY_KEY: &str = "__nexium_idb_cursor_primary";
const CURSOR_KEYS_ONLY_KEY: &str = "__nexium_idb_cursor_keys_only";
const CONN_ID_KEY: &str = "__nexium_idb_conn";
const CONNECTIONS_STORE_KEY: &str = "__nexium_idb_connections";
const RUNTIME_ID_KEY: &str = "__nexium_idb_runtime";

/// Marker prefix for canonical (typed) key encodings. Legacy databases stored
/// plain string keys such as `k1`; anything without the prefix is decoded as a
/// string key so old files keep loading.
const KEY_PREFIX: char = '\u{1}';

type Method = (
    &'static str,
    fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
);

// ---------------------------------------------------------------------------
// Keys and key ranges
// ---------------------------------------------------------------------------

/// A normalised IndexedDB key. Arrays are compound keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Key {
    Number(f64),
    String(String),
    Array(Vec<Key>),
}

impl Key {
    fn rank(&self) -> u8 {
        match self {
            Key::Number(_) => 0,
            Key::String(_) => 1,
            Key::Array(_) => 2,
        }
    }
}

fn key_encode(key: &Key) -> String {
    match serde_json::to_string(key) {
        Ok(text) => format!("{KEY_PREFIX}{text}"),
        Err(_) => format!("{KEY_PREFIX}{{\"String\":\"\"}}"),
    }
}

fn key_decode(raw: &str) -> Key {
    if let Some(rest) = raw.strip_prefix(KEY_PREFIX) {
        if let Ok(key) = serde_json::from_str::<Key>(rest) {
            return key;
        }
        return Key::String(rest.to_owned());
    }
    Key::String(raw.to_owned())
}

fn key_compare(left: &Key, right: &Key) -> Ordering {
    match (left, right) {
        (Key::Number(left), Key::Number(right)) => {
            left.partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        (Key::String(left), Key::String(right)) => left.cmp(right),
        (Key::Array(left), Key::Array(right)) => {
            for (left, right) in left.iter().zip(right.iter()) {
                let ordering = key_compare(left, right);
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            left.len().cmp(&right.len())
        }
        _ => left.rank().cmp(&right.rank()),
    }
}

fn key_to_json(key: &Key) -> Value {
    match key {
        Key::Number(number) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Key::String(string) => Value::String(string.clone()),
        Key::Array(keys) => Value::Array(keys.iter().map(key_to_json).collect()),
    }
}

fn key_to_js(key: &Key, context: &mut Context) -> JsValue {
    json_to_js(&key_to_json(key), context)
}

fn json_value_to_key(value: &Value) -> Option<Key> {
    match value {
        Value::Number(number) => number.as_f64().map(Key::Number),
        Value::String(string) => Some(Key::String(string.clone())),
        Value::Bool(boolean) => Some(Key::Number(if *boolean { 1.0 } else { 0.0 })),
        Value::Array(values) => {
            let mut keys = Vec::with_capacity(values.len());
            for value in values {
                keys.push(json_value_to_key(value)?);
            }
            Some(Key::Array(keys))
        }
        _ => None,
    }
}

fn js_key_from_value(value: &JsValue, context: &mut Context, depth: usize) -> Option<Key> {
    if depth > 16 {
        return None;
    }
    if let Some(number) = value.as_number() {
        return Some(Key::Number(number));
    }
    if let Some(boolean) = value.as_boolean() {
        return Some(Key::Number(if boolean { 1.0 } else { 0.0 }));
    }
    if let Some(string) = value.as_string() {
        return Some(Key::String(string.to_std_string_escaped()));
    }
    let object = value.as_object()?;
    if let Ok(array) = JsArray::from_object(object.clone()) {
        let length = array.length(context).ok()?;
        let mut keys = Vec::with_capacity(length as usize);
        for index in 0..length {
            let item = array.get(index, context).ok()?;
            keys.push(js_key_from_value(&item, context, depth + 1)?);
        }
        return Some(Key::Array(keys));
    }
    None
}

/// A half-open/closed key range, serialisable so it can travel through hidden
/// JS properties and the task queue.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeyRange {
    #[serde(default)]
    lower: Option<(Key, bool)>,
    #[serde(default)]
    upper: Option<(Key, bool)>,
}

impl KeyRange {
    fn includes(&self, key: &Key) -> bool {
        if let Some((lower, open)) = &self.lower {
            let ordering = key_compare(key, lower);
            if ordering == Ordering::Less || (*open && ordering == Ordering::Equal) {
                return false;
            }
        }
        if let Some((upper, open)) = &self.upper {
            let ordering = key_compare(key, upper);
            if ordering == Ordering::Greater || (*open && ordering == Ordering::Equal) {
                return false;
            }
        }
        true
    }

    fn only(key: Key) -> Self {
        KeyRange {
            lower: Some((key.clone(), false)),
            upper: Some((key, false)),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Query {
    Key(Key),
    Range(KeyRange),
}

impl Query {
    fn matches(&self, key: &Key) -> bool {
        match self {
            Query::Key(target) => key_compare(key, target) == Ordering::Equal,
            Query::Range(range) => range.includes(key),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Next,
    NextUnique,
    Prev,
    PrevUnique,
}

impl Direction {
    fn parse(value: Option<String>) -> Self {
        match value.as_deref() {
            Some("prev") => Direction::Prev,
            Some("nextunique") => Direction::NextUnique,
            Some("prevunique") => Direction::PrevUnique,
            _ => Direction::Next,
        }
    }

    fn reversed(self) -> bool {
        matches!(self, Direction::Prev | Direction::PrevUnique)
    }

    fn unique(self) -> bool {
        matches!(self, Direction::NextUnique | Direction::PrevUnique)
    }

    fn as_str(self) -> &'static str {
        match self {
            Direction::Next => "next",
            Direction::NextUnique => "nextunique",
            Direction::Prev => "prev",
            Direction::PrevUnique => "prevunique",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum QueryKind {
    Get,
    GetKey,
    GetAll,
    GetAllKeys,
    Count,
}

// ---------------------------------------------------------------------------
// State and operations
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoreMeta {
    #[serde(default)]
    key_path: Option<String>,
    #[serde(default)]
    auto_increment: bool,
    #[serde(default)]
    generator: f64,
    #[serde(default)]
    indexes: HashMap<String, IndexMeta>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct IndexMeta {
    #[serde(default)]
    key_path: Vec<String>,
    #[serde(default)]
    unique: bool,
}

/// Fingerprint of the on-disk file an in-memory database was loaded from
/// or last persisted to. Change detection is `stat` first (mtime + length);
/// only when those differ is the file read and its FNV-1a content hash
/// compared, so a rewrite with identical content (e.g. only the mtime
/// moved) is not treated as a change. A same-length rewrite within one
/// mtime tick of the tracked stat can be missed until mtime/length move;
/// on nanosecond filesystems this does not arise in practice. The hash is
/// a cheap change detector, not a security boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DiskFingerprint {
    exists: bool,
    len: u64,
    hash: u64,
    mtime: Option<SystemTime>,
}

impl DiskFingerprint {
    fn missing() -> Self {
        Self::default()
    }
}

/// The persistable content of one database (version, stores, metadata),
/// used as the merge baseline: the content corresponding to the tracked
/// [`DiskFingerprint`]. Invariant: `baseline` always equals the content of
/// the file identified by `disk` — at first load, after a wholesale reload,
/// after adopting a merged disk state (baseline becomes the disk content),
/// and after every successful persist (baseline becomes what was written).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DbContent {
    pub version: u64,
    pub stores: HashMap<String, HashMap<String, Value>>,
    pub meta: HashMap<String, StoreMeta>,
}

#[derive(Clone, Debug, Default)]
pub struct IdbDatabase {
    pub version: u64,
    pub stores: HashMap<String, HashMap<String, Value>>,
    pub meta: HashMap<String, StoreMeta>,
    /// On-disk fingerprint of the loaded/last-persisted file. Not persisted.
    pub(crate) disk: DiskFingerprint,
    /// Content of that file, i.e. the state before any in-memory writes
    /// that have not been persisted yet. Not persisted.
    pub(crate) baseline: DbContent,
}

/// Transaction mode. The JS default for `db.transaction(names)` (no mode
/// argument) is `readwrite`, matching the IndexedDB API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdbTxMode {
    Readonly,
    #[default]
    Readwrite,
}

impl IdbTxMode {
    fn as_str(self) -> &'static str {
        match self {
            IdbTxMode::Readonly => "readonly",
            IdbTxMode::Readwrite => "readwrite",
        }
    }
}

/// Lazily taken undo snapshot for one store written by a transaction: a deep
/// clone of the store's records plus its metadata (key generator and index
/// definitions). Restoring it undoes every write the transaction made to
/// that store, including generator advances from autoIncrement puts.
pub struct StoreSnapshot {
    records: HashMap<String, Value>,
    meta: Option<StoreMeta>,
}

pub struct IdbTransaction {
    pub db: String,
    pub pending: usize,
    pub completed: bool,
    pub mode: IdbTxMode,
    /// Object-store scope captured at `db.transaction(...)` time.
    pub stores: Vec<String>,
    pub aborted: bool,
    pub abort_notified: bool,
    /// Set by a successful transactional write; completion persists once.
    pub dirty: bool,
    /// Per-store undo snapshots, taken on the first write to each store.
    pub snapshots: HashMap<String, StoreSnapshot>,
}

#[derive(Clone)]
pub enum IdbOperation {
    Open {
        db: String,
        version: u64,
    },
    DeleteDatabase {
        db: String,
    },
    Put {
        db: String,
        store: String,
        key: Option<Key>,
        value: Value,
        add_only: bool,
    },
    /// Internal checkpoint queued at transaction creation. If the
    /// transaction still has no requests when this runs, it completes
    /// (zero-request completion) instead of staying open forever.
    TransactionCheckpoint {
        tx: u64,
    },
    /// Internal notification queued by `tx.abort()`; fires `onabort` once,
    /// after any already-queued requests have been failed.
    AbortNotify {
        tx: u64,
    },
    Get {
        db: String,
        store: String,
        query: Query,
    },
    GetKey {
        db: String,
        store: String,
        query: Query,
    },
    GetAll {
        db: String,
        store: String,
        query: Option<Query>,
        count: Option<usize>,
    },
    Delete {
        db: String,
        store: String,
        query: Query,
    },
    Clear {
        db: String,
        store: String,
    },
    Count {
        db: String,
        store: String,
        query: Option<Query>,
    },
    CreateIndex {
        db: String,
        store: String,
        index: String,
        key_path: Vec<String>,
        unique: bool,
    },
    DeleteIndex {
        db: String,
        store: String,
        index: String,
    },
    IndexQuery {
        db: String,
        store: String,
        index: String,
        kind: QueryKind,
        query: Option<Query>,
        count: Option<usize>,
    },
    Cursor {
        db: String,
        store: String,
        index: Option<String>,
        range: Option<KeyRange>,
        direction: Direction,
        cursor: JsObject,
        advance: usize,
        initial: bool,
    },
}

pub struct IdbTask {
    pub request: u64,
    pub tx: Option<u64>,
    pub operation: IdbOperation,
}

#[derive(Serialize, Deserialize)]
struct PersistedDb {
    #[serde(default)]
    version: u64,
    /// Stored-value encoding version: `0` (absent) is the legacy plain-JSON
    /// format; `1` means values use the structured-clone codec
    /// (`$nexium_clone` tags). See the module docs for the gate and the
    /// residual collision risk.
    #[serde(default)]
    format_version: u32,
    #[serde(default)]
    stores: HashMap<String, HashMap<String, Value>>,
    /// Per-store metadata (key paths, autoIncrement generators, indexes).
    /// Absent in databases written before indexes/autoIncrement existed.
    #[serde(default)]
    meta: HashMap<String, StoreMeta>,
}

struct CursorRow {
    index_key: Option<Key>,
    key: Key,
    value: Value,
}

/// The cursor's last-returned position, recorded by value rather than by list
/// index so deletions or insertions elsewhere cannot make it skip records.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CursorMark {
    #[serde(default)]
    index_key: Option<Key>,
    key: Key,
}

fn cursor_order(row: &CursorRow, mark: &CursorMark) -> Ordering {
    match (&row.index_key, &mark.index_key) {
        (Some(index_key), Some(mark_index)) => {
            key_compare(index_key, mark_index).then_with(|| key_compare(&row.key, &mark.key))
        }
        (None, None) => key_compare(&row.key, &mark.key),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
    }
}

struct CursorConfig {
    db: String,
    store: String,
    index: Option<String>,
    range: Option<KeyRange>,
    direction: Direction,
    request: u64,
    tx: Option<u64>,
    keys_only: bool,
}

struct Outcome {
    success: bool,
    result: Option<Value>,
    result_js: Option<JsValue>,
    error: Option<String>,
    persist: Option<String>,
    /// `result` is an array of independent stored values (getAll): each
    /// element is a separate clone-encode root, so `finish` decodes them
    /// with separate identity tables (their numeric ids may collide).
    split_values: bool,
}

fn success_json(value: Option<Value>) -> Outcome {
    Outcome {
        success: true,
        result: value,
        result_js: None,
        error: None,
        persist: None,
        split_values: false,
    }
}

fn success_js(value: JsValue) -> Outcome {
    Outcome {
        success: true,
        result: None,
        result_js: Some(value),
        error: None,
        persist: None,
        split_values: false,
    }
}

fn failure(message: &str) -> Outcome {
    Outcome {
        success: false,
        result: None,
        result_js: None,
        error: Some(message.to_owned()),
        persist: None,
        split_values: false,
    }
}

// ---------------------------------------------------------------------------
// Process-wide connection registry (blocking upgrades / deleteDatabase)
// ---------------------------------------------------------------------------

/// One registered open connection. Identity is the process-unique
/// connection id (the map key); `runtime_id` distinguishes which JS
/// runtime (context) owns the connection, so a second `IDBDatabase`
/// object for the same database in the same runtime still blocks.
#[derive(Clone, Debug)]
struct ConnInfo {
    version: u64,
    runtime_id: u64,
}

/// A version-bump open parked because other connections were registered
/// for the database. `request_id` is only meaningful together with
/// `runtime_id` (request ids restart per runtime). `notified` holds the
/// connection ids whose `onversionchange` has already fired, so each
/// blocking connection is notified exactly once per pending upgrade.
#[derive(Clone, Debug)]
struct PendingUpgrade {
    runtime_id: u64,
    request_id: u64,
    db: String,
    db_key: String,
    /// The raw requested version (`0` = "existing version", as passed to
    /// `indexedDB.open`); re-evaluated against the then-current version
    /// when the pending open completes.
    requested_version: u64,
    notified: HashSet<u64>,
}

/// A `deleteDatabase` parked for the same reason; see [`PendingUpgrade`].
#[derive(Clone, Debug)]
struct PendingDelete {
    runtime_id: u64,
    request_id: u64,
    db: String,
    db_key: String,
    notified: HashSet<u64>,
}

#[derive(Clone, Debug, Default)]
struct DbConnections {
    connections: HashMap<u64, ConnInfo>,
    pending_upgrades: Vec<PendingUpgrade>,
    pending_deletes: Vec<PendingDelete>,
}

/// Process-wide registry keyed by [`registry_key`]. Process-local only:
/// separate OS processes sharing a profile directory are not coordinated.
static CONN_REGISTRY: LazyLock<Mutex<HashMap<String, DbConnections>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

fn registry_lock() -> std::sync::MutexGuard<'static, HashMap<String, DbConnections>> {
    CONN_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Registry key for a database: its file path when an IndexedDB directory
/// is configured (which already encodes profile + origin), otherwise the
/// database name alone (in-memory mode is process-local coordination
/// only; each runtime still keeps its own in-memory contents).
fn registry_key(name: &str) -> String {
    match with_state(|state| state.indexeddb_dir.clone()).flatten() {
        Some(dir) => db_path(&dir, name).to_string_lossy().into_owned(),
        None => format!("__nexium_memory__:{name}"),
    }
}

fn register_connection(key: &str, conn_id: u64, info: ConnInfo) {
    registry_lock()
        .entry(key.to_owned())
        .or_default()
        .connections
        .insert(conn_id, info);
}

/// Remove a connection; returns whether it was registered.
fn unregister_connection(key: &str, conn_id: u64) -> bool {
    let mut registry = registry_lock();
    let Some(entry) = registry.get_mut(key) else {
        return false;
    };
    let removed = entry.connections.remove(&conn_id).is_some();
    removed
}

fn registry_has_connections(key: &str) -> bool {
    registry_lock()
        .get(key)
        .map(|entry| !entry.connections.is_empty())
        .unwrap_or(false)
}

fn register_pending_upgrade(pending: PendingUpgrade) {
    let mut registry = registry_lock();
    let entry = registry.entry(pending.db_key.clone()).or_default();
    if entry.pending_upgrades.iter().any(|existing| {
        existing.runtime_id == pending.runtime_id && existing.request_id == pending.request_id
    }) {
        return;
    }
    entry.pending_upgrades.push(pending);
}

fn register_pending_delete(pending: PendingDelete) {
    let mut registry = registry_lock();
    let entry = registry.entry(pending.db_key.clone()).or_default();
    if entry.pending_deletes.iter().any(|existing| {
        existing.runtime_id == pending.runtime_id && existing.request_id == pending.request_id
    }) {
        return;
    }
    entry.pending_deletes.push(pending);
}

fn requeue_pending_upgrade(pending: PendingUpgrade) {
    register_pending_upgrade(pending);
}

fn requeue_pending_delete(pending: PendingDelete) {
    register_pending_delete(pending);
}

/// Drop every connection and pending request owned by `runtime_id`
/// (best-effort cleanup when a JS runtime/thread goes away without
/// closing its databases; see [`RuntimeCleanup`]).
fn unregister_runtime(runtime_id: u64) {
    if runtime_id == 0 {
        return;
    }
    let mut registry = registry_lock();
    registry.retain(|_, entry| {
        entry
            .connections
            .retain(|_, info| info.runtime_id != runtime_id);
        entry
            .pending_upgrades
            .retain(|pending| pending.runtime_id != runtime_id);
        entry
            .pending_deletes
            .retain(|pending| pending.runtime_id != runtime_id);
        !entry.connections.is_empty()
            || !entry.pending_upgrades.is_empty()
            || !entry.pending_deletes.is_empty()
    });
}

/// Thread-local hook: the runtime that last ran on this thread. Replacing
/// it (a new runtime on a reused thread) unregisters the previous
/// runtime, and thread exit drops it, unregistering that runtime's
/// connections. Long-lived runtimes on their own session threads are
/// affected only when they actually exit.
struct RuntimeCleanup(u64);

impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        unregister_runtime(self.0);
    }
}

thread_local! {
    static RUNTIME_CLEANUP: std::cell::RefCell<Option<RuntimeCleanup>> =
        std::cell::RefCell::new(None);
}

fn note_runtime_on_thread(runtime_id: u64) {
    if runtime_id == 0 {
        return;
    }
    let _ = RUNTIME_CLEANUP.try_with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().map(|cleanup| cleanup.0) != Some(runtime_id) {
            // Dropping the previous cleanup here unregisters that runtime.
            *slot = Some(RuntimeCleanup(runtime_id));
        }
    });
}

/// The process-unique id of the JS runtime owning `context`, assigned at
/// `install_globals` time and stored as a hidden global so contexts that
/// reach the registry without it lazily acquire (and register) one.
fn runtime_id(context: &mut Context) -> u64 {
    if let Ok(value) = context
        .global_object()
        .get(JsString::from(RUNTIME_ID_KEY), context)
        && let Some(id) = value.as_number()
        && id > 0.0
    {
        let id = id as u64;
        note_runtime_on_thread(id);
        return id;
    }
    let id = NEXT_RUNTIME_ID.fetch_add(1, AtomicOrdering::SeqCst);
    let _ = context.register_global_property(
        JsString::from(RUNTIME_ID_KEY),
        JsValue::from(id as f64),
        Attribute::empty(),
    );
    note_runtime_on_thread(id);
    id
}

/// Per-runtime store of live `IDBDatabase` objects by connection id, so
/// the owning runtime can find its objects to fire `onversionchange`.
/// Created lazily for contexts that bypassed `install_globals`.
fn connections_store(context: &mut Context) -> Option<JsObject> {
    if let Ok(value) = context
        .global_object()
        .get(JsString::from(CONNECTIONS_STORE_KEY), context)
        && let Some(store) = value.as_object()
    {
        return Some(store);
    }
    let store = ObjectInitializer::new(context).build();
    context
        .register_global_property(
            JsString::from(CONNECTIONS_STORE_KEY),
            JsValue::from(store.clone()),
            Attribute::empty(),
        )
        .ok()?;
    Some(store)
}

fn register_connection_object(conn_id: u64, object: &JsObject, context: &mut Context) {
    if let Some(store) = connections_store(context) {
        let _ = store.set(
            JsString::from(conn_id.to_string()),
            JsValue::from(object.clone()),
            false,
            context,
        );
    }
}

fn connection_object(conn_id: u64, context: &mut Context) -> Option<JsObject> {
    let store = connections_store(context)?;
    store
        .get(JsString::from(conn_id.to_string()), context)
        .ok()
        .and_then(|value| value.as_object())
}

fn unregister_connection_object(conn_id: u64, context: &mut Context) {
    if let Some(store) = connections_store(context) {
        let _ = store.delete_property_or_throw(JsString::from(conn_id.to_string()), context);
    }
}

fn conn_id_of(this: &JsValue, context: &mut Context) -> Option<u64> {
    this.as_object()?
        .get(JsString::from(CONN_ID_KEY), context)
        .ok()?
        .as_number()
        .filter(|id| *id > 0.0)
        .map(|id| id as u64)
}

// ---------------------------------------------------------------------------
// Globals
// ---------------------------------------------------------------------------

pub(crate) fn install_globals(context: &mut Context) -> JsResult<()> {
    let requests = ObjectInitializer::new(context).build();
    context.register_global_property(
        JsString::from(REQUEST_STORE_KEY),
        JsValue::from(requests.clone()),
        Attribute::empty(),
    )?;
    let txs = ObjectInitializer::new(context).build();
    context.register_global_property(
        JsString::from(TX_STORE_KEY),
        JsValue::from(txs.clone()),
        Attribute::empty(),
    )?;
    with_state(|state| {
        state.idb_request_store = Some(requests);
        state.idb_tx_store = Some(txs);
    });
    // Connection-registry identity for this runtime (see the registry
    // section): a process-unique runtime id plus the per-runtime store
    // of live IDBDatabase objects used to fire `onversionchange`.
    let runtime = NEXT_RUNTIME_ID.fetch_add(1, AtomicOrdering::SeqCst);
    context.register_global_property(
        JsString::from(RUNTIME_ID_KEY),
        JsValue::from(runtime as f64),
        Attribute::empty(),
    )?;
    note_runtime_on_thread(runtime);
    let connections = ObjectInitializer::new(context).build();
    context.register_global_property(
        JsString::from(CONNECTIONS_STORE_KEY),
        JsValue::from(connections),
        Attribute::empty(),
    )?;

    let realm = context.realm().clone();
    let mut indexed_db = ObjectInitializer::new(context);
    let methods: [Method; 2] = [
        ("open", js_idb_open),
        ("deleteDatabase", js_idb_delete_database),
    ];
    for (name, function) in methods {
        let function = NativeFunction::from_fn_ptr(function);
        indexed_db.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let indexed_db = indexed_db.build();
    context.register_global_property(
        JsString::from("indexedDB"),
        JsValue::from(indexed_db),
        Attribute::all(),
    )?;

    let realm = context.realm().clone();
    let mut key_range = ObjectInitializer::new(context);
    let range_methods: [Method; 4] = [
        ("only", js_key_range_only),
        ("lowerBound", js_key_range_lower_bound),
        ("upperBound", js_key_range_upper_bound),
        ("bound", js_key_range_bound),
    ];
    for (name, function) in range_methods {
        let function = NativeFunction::from_fn_ptr(function);
        key_range.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let key_range = key_range.build();
    context.register_global_property(
        JsString::from("IDBKeyRange"),
        JsValue::from(key_range),
        Attribute::all(),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn next_id() -> Option<u64> {
    with_state(|state| {
        let id = state.idb_next_id;
        state.idb_next_id += 1;
        id
    })
}

fn new_request(context: &mut Context) -> JsResult<(u64, JsObject)> {
    let id = next_id().ok_or_else(|| host_error("IndexedDB runtime is not active"))?;
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("__nexium_idb_id"),
            JsValue::from(id as f64),
            Attribute::empty(),
        )
        .property(JsString::from("result"), JsValue::null(), Attribute::all())
        .property(JsString::from("error"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("readyState"),
            js_string_value("pending"),
            Attribute::all(),
        )
        .property(
            JsString::from("onsuccess"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(JsString::from("onerror"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("onupgradeneeded"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(
            JsString::from("onblocked"),
            JsValue::null(),
            Attribute::all(),
        );
    let request = object.build();
    if let Some(store) = with_state(|state| state.idb_request_store.clone()).flatten() {
        store.set(
            JsString::from(id.to_string()),
            JsValue::from(request.clone()),
            false,
            context,
        )?;
    }
    Ok((id, request))
}

fn push_task(task: IdbTask) {
    with_state(|state| state.idb_tasks.push_back(task));
}

fn bump_pending(tx: Option<u64>) {
    let Some(tx) = tx else {
        return;
    };
    with_state(|state| {
        if let Some(transaction) = state.idb_txs.get_mut(&tx) {
            transaction.pending += 1;
        }
    });
}

/// Enforce transaction state at request-queueing time, mirroring the
/// synchronous DOMExceptions a browser raises: writes on a readonly
/// transaction, stores outside the transaction scope, and any use of an
/// aborted or finished transaction all throw `host_error`s here so no
/// request is ever queued (or applied) for them. A missing transaction
/// record (store created outside a transaction) is not checked.
fn check_tx_access(tx: Option<u64>, store: Option<&str>, write: bool) -> JsResult<()> {
    let Some(tx_id) = tx else {
        return Ok(());
    };
    let status = with_state(|state| {
        state.idb_txs.get(&tx_id).map(|transaction| {
            (
                transaction.mode,
                transaction.aborted,
                transaction.completed,
                store
                    .map(|name| transaction.stores.iter().any(|scoped| scoped == name))
                    .unwrap_or(true),
            )
        })
    })
    .flatten();
    let Some((mode, aborted, completed, in_scope)) = status else {
        return Ok(());
    };
    if aborted {
        return Err(host_error("AbortError: transaction has been aborted"));
    }
    if completed {
        return Err(host_error("InvalidStateError: transaction is finished"));
    }
    if !in_scope {
        let name = store.unwrap_or("");
        return Err(host_error(&format!(
            "NotFoundError: object store '{name}' is not in the transaction scope"
        )));
    }
    if write && mode == IdbTxMode::Readonly {
        return Err(host_error(
            "ReadOnlyError: cannot write to a readonly transaction",
        ));
    }
    Ok(())
}

fn tx_is_aborted(tx: Option<u64>) -> bool {
    let Some(tx_id) = tx else {
        return false;
    };
    with_state(|state| {
        state
            .idb_txs
            .get(&tx_id)
            .map(|transaction| transaction.aborted)
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

/// Take the undo snapshot for `store` the first time a transaction writes
/// to it. Must not be called from inside another `with_state` closure.
fn snapshot_store(tx_id: u64, db: &str, store: &str) {
    ensure_loaded(db);
    with_state(|state| {
        let Some(transaction) = state.idb_txs.get(&tx_id) else {
            return;
        };
        if transaction.snapshots.contains_key(store) {
            return;
        }
        let Some(database) = state.idb_databases.get(db) else {
            return;
        };
        let Some(records) = database.stores.get(store).cloned() else {
            return;
        };
        let meta = database.meta.get(store).cloned();
        if let Some(transaction) = state.idb_txs.get_mut(&tx_id) {
            transaction
                .snapshots
                .insert(store.to_owned(), StoreSnapshot { records, meta });
        }
    });
}

/// Restore every snapshot taken by `tx` and drop them. Must not be called
/// from inside another `with_state` closure.
fn rollback_tx(tx_id: u64) {
    with_state(|state| {
        let Some(transaction) = state.idb_txs.get_mut(&tx_id) else {
            return;
        };
        let db = transaction.db.clone();
        let snapshots = std::mem::take(&mut transaction.snapshots);
        if snapshots.is_empty() {
            return;
        }
        let Some(database) = state.idb_databases.get_mut(&db) else {
            return;
        };
        for (store, snapshot) in snapshots {
            database.stores.insert(store.clone(), snapshot.records);
            match snapshot.meta {
                Some(meta) => {
                    database.meta.insert(store, meta);
                }
                None => {
                    database.meta.remove(&store);
                }
            }
        }
    });
}

fn mark_tx_dirty(tx: Option<u64>) {
    let Some(tx_id) = tx else {
        return;
    };
    with_state(|state| {
        if let Some(transaction) = state.idb_txs.get_mut(&tx_id) {
            transaction.dirty = true;
        }
    });
}

/// Outcome for a successful write: inside a transaction the write is only
/// marked dirty (persisted once at transaction completion); outside one it
/// persists immediately, as before.
fn write_outcome(tx: Option<u64>, db: String) -> Outcome {
    if tx.is_some() {
        mark_tx_dirty(tx);
        success_json(None)
    } else {
        let mut outcome = success_json(None);
        outcome.persist = Some(db);
        outcome
    }
}

fn db_name(this: &JsValue, context: &mut Context) -> Option<String> {
    this.as_object()?
        .get(JsString::from(DB_NAME_KEY), context)
        .ok()?
        .as_string()
        .map(|value| value.to_std_string_escaped())
}

fn store_name(this: &JsValue, context: &mut Context) -> Option<String> {
    this.as_object()?
        .get(JsString::from(STORE_NAME_KEY), context)
        .ok()?
        .as_string()
        .map(|value| value.to_std_string_escaped())
}

fn index_name(this: &JsValue, context: &mut Context) -> Option<String> {
    this.as_object()?
        .get(JsString::from(INDEX_NAME_KEY), context)
        .ok()?
        .as_string()
        .map(|value| value.to_std_string_escaped())
}

fn tx_id(this: &JsValue, context: &mut Context) -> Option<u64> {
    this.as_object()?
        .get(JsString::from(TX_ID_KEY), context)
        .ok()?
        .as_number()
        .map(|value| value as u64)
}

fn range_from_value(value: &JsValue, context: &mut Context) -> Option<KeyRange> {
    let object = value.as_object()?;
    let text = object
        .get(JsString::from(RANGE_KEY), context)
        .ok()?
        .as_string()?
        .to_std_string_escaped();
    serde_json::from_str(&text).ok()
}

fn parse_query(value: &JsValue, context: &mut Context) -> JsResult<Query> {
    if let Some(range) = range_from_value(value, context) {
        return Ok(Query::Range(range));
    }
    match js_key_from_value(value, context, 0) {
        Some(key) => Ok(Query::Key(key)),
        None => Err(host_error(
            "DataError: value is not a valid key or key range",
        )),
    }
}

fn parse_optional_query(
    args: &[JsValue],
    index: usize,
    context: &mut Context,
) -> JsResult<Option<Query>> {
    match args.get(index) {
        Some(value) if !value.is_null_or_undefined() => Ok(Some(parse_query(value, context)?)),
        _ => Ok(None),
    }
}

fn parse_count(value: &JsValue) -> Option<usize> {
    value
        .as_number()
        .map(|number| if number <= 0.0 { 0 } else { number as usize })
}

fn key_paths_from_value(value: &JsValue, context: &mut Context) -> JsResult<Vec<String>> {
    if let Some(string) = value.as_string() {
        return Ok(vec![string.to_std_string_escaped()]);
    }
    if let Some(object) = value.as_object()
        && let Ok(array) = JsArray::from_object(object.clone())
    {
        let length = array.length(context)?;
        let mut paths = Vec::with_capacity(length as usize);
        for index in 0..length {
            let item = array.get(index, context)?;
            let Some(path) = item.as_string() else {
                return Err(host_error("createIndex keyPath array must contain strings"));
            };
            paths.push(path.to_std_string_escaped());
        }
        if paths.is_empty() {
            return Err(host_error("createIndex requires a keyPath"));
        }
        return Ok(paths);
    }
    Err(host_error(
        "createIndex keyPath must be a string or an array of strings",
    ))
}

fn key_paths_to_js(paths: &[String], context: &mut Context) -> JsResult<JsValue> {
    if paths.len() == 1 {
        return Ok(js_string_value(&paths[0]));
    }
    let array = JsArray::new(context)?;
    for path in paths {
        array.push(js_string_value(path), context)?;
    }
    Ok(JsValue::from(array))
}

// ---------------------------------------------------------------------------
// IndexedDB / IDBKeyRange entry points
// ---------------------------------------------------------------------------

fn build_range(range: &KeyRange, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let lower = range
        .lower
        .as_ref()
        .map(|(key, _)| key_to_js(key, context))
        .unwrap_or_else(JsValue::undefined);
    let upper = range
        .upper
        .as_ref()
        .map(|(key, _)| key_to_js(key, context))
        .unwrap_or_else(JsValue::undefined);
    let lower_open = range.lower.as_ref().map(|(_, open)| *open).unwrap_or(false);
    let upper_open = range.upper.as_ref().map(|(_, open)| *open).unwrap_or(false);
    let text = serde_json::to_string(range).unwrap_or_else(|_| "{}".to_owned());
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(RANGE_KEY),
            js_string_value(&text),
            Attribute::empty(),
        )
        .property(JsString::from("lower"), lower, Attribute::all())
        .property(JsString::from("upper"), upper, Attribute::all())
        .property(
            JsString::from("lowerOpen"),
            JsValue::from(lower_open),
            Attribute::all(),
        )
        .property(
            JsString::from("upperOpen"),
            JsValue::from(upper_open),
            Attribute::all(),
        );
    let function = NativeFunction::from_fn_ptr(js_range_includes);
    object.property(
        JsString::from("includes"),
        function.to_js_function(&realm),
        Attribute::all(),
    );
    Ok(object.build())
}

fn js_range_includes(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(range) = range_from_value(this, context) else {
        return Ok(JsValue::from(false));
    };
    let Some(key) = args
        .first()
        .and_then(|value| js_key_from_value(value, context, 0))
    else {
        return Ok(JsValue::from(false));
    };
    Ok(JsValue::from(range.includes(&key)))
}

fn js_key_range_only(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(key) = args
        .first()
        .and_then(|value| js_key_from_value(value, context, 0))
    else {
        return Err(host_error("IDBKeyRange.only requires a key"));
    };
    Ok(JsValue::from(build_range(&KeyRange::only(key), context)?))
}

fn js_key_range_lower_bound(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(key) = args
        .first()
        .and_then(|value| js_key_from_value(value, context, 0))
    else {
        return Err(host_error("IDBKeyRange.lowerBound requires a key"));
    };
    let open = args.get(1).and_then(JsValue::as_boolean).unwrap_or(false);
    let range = KeyRange {
        lower: Some((key, open)),
        upper: None,
    };
    Ok(JsValue::from(build_range(&range, context)?))
}

fn js_key_range_upper_bound(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(key) = args
        .first()
        .and_then(|value| js_key_from_value(value, context, 0))
    else {
        return Err(host_error("IDBKeyRange.upperBound requires a key"));
    };
    let open = args.get(1).and_then(JsValue::as_boolean).unwrap_or(false);
    let range = KeyRange {
        lower: None,
        upper: Some((key, open)),
    };
    Ok(JsValue::from(build_range(&range, context)?))
}

fn js_key_range_bound(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(lower) = args
        .first()
        .and_then(|value| js_key_from_value(value, context, 0))
    else {
        return Err(host_error("IDBKeyRange.bound requires a lower key"));
    };
    let Some(upper) = args
        .get(1)
        .and_then(|value| js_key_from_value(value, context, 0))
    else {
        return Err(host_error("IDBKeyRange.bound requires an upper key"));
    };
    if key_compare(&lower, &upper) == Ordering::Greater {
        return Err(host_error(
            "DataError: the lower bound is greater than the upper bound",
        ));
    }
    let range = KeyRange {
        lower: Some((
            lower,
            args.get(2).and_then(JsValue::as_boolean).unwrap_or(false),
        )),
        upper: Some((
            upper,
            args.get(3).and_then(JsValue::as_boolean).unwrap_or(false),
        )),
    };
    Ok(JsValue::from(build_range(&range, context)?))
}

fn js_idb_open(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(name) = string_arg(args, 0, context) else {
        return Err(host_error("indexedDB.open requires a database name"));
    };
    let version = args
        .get(1)
        .and_then(JsValue::as_number)
        .unwrap_or(0.0)
        .max(0.0) as u64;
    let (request_id, request) = new_request(context)?;
    push_task(IdbTask {
        request: request_id,
        tx: None,
        operation: IdbOperation::Open { db: name, version },
    });
    Ok(JsValue::from(request))
}

fn js_idb_delete_database(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(name) = string_arg(args, 0, context) else {
        return Err(host_error("deleteDatabase requires a name"));
    };
    let (request_id, request) = new_request(context)?;
    push_task(IdbTask {
        request: request_id,
        tx: None,
        operation: IdbOperation::DeleteDatabase { db: name },
    });
    Ok(JsValue::from(request))
}

// ---------------------------------------------------------------------------
// Objects
// ---------------------------------------------------------------------------

fn build_database(
    name: &str,
    database: &IdbDatabase,
    conn_id: u64,
    context: &mut Context,
) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let store_names = JsArray::new(context)?;
    for store in database.stores.keys() {
        store_names.push(js_string_value(store), context)?;
    }
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(DB_NAME_KEY),
            js_string_value(name),
            Attribute::empty(),
        )
        .property(
            JsString::from("name"),
            js_string_value(name),
            Attribute::all(),
        )
        .property(
            JsString::from("version"),
            JsValue::from(database.version as f64),
            Attribute::all(),
        )
        .property(
            JsString::from("objectStoreNames"),
            JsValue::from(store_names),
            Attribute::all(),
        )
        .property(
            JsString::from(CONN_ID_KEY),
            JsValue::from(conn_id as f64),
            Attribute::empty(),
        )
        .property(
            JsString::from("onversionchange"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(JsString::from("onclose"), JsValue::null(), Attribute::all());
    let methods: [Method; 4] = [
        ("createObjectStore", js_idb_create_store),
        ("deleteObjectStore", js_idb_delete_store),
        ("transaction", js_idb_transaction),
        ("close", js_idb_close),
    ];
    for (method, function) in methods {
        let function = NativeFunction::from_fn_ptr(function);
        object.property(
            JsString::from(method),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(object.build())
}

fn build_transaction(
    id: u64,
    db: &str,
    stores: &[String],
    mode: &str,
    context: &mut Context,
) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let store_names = JsArray::new(context)?;
    for store in stores {
        store_names.push(js_string_value(store), context)?;
    }
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(TX_ID_KEY),
            JsValue::from(id as f64),
            Attribute::empty(),
        )
        .property(
            JsString::from(DB_NAME_KEY),
            js_string_value(db),
            Attribute::empty(),
        )
        .property(
            JsString::from("mode"),
            js_string_value(mode),
            Attribute::all(),
        )
        .property(
            JsString::from("objectStoreNames"),
            JsValue::from(store_names),
            Attribute::all(),
        )
        .property(
            JsString::from("oncomplete"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(JsString::from("onerror"), JsValue::null(), Attribute::all())
        .property(JsString::from("onabort"), JsValue::null(), Attribute::all());
    let methods: [Method; 2] = [
        ("objectStore", js_idb_tx_object_store),
        ("abort", js_idb_tx_abort),
    ];
    for (method, function) in methods {
        let function = NativeFunction::from_fn_ptr(function);
        object.property(
            JsString::from(method),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let transaction = object.build();
    if let Some(store) = with_state(|state| state.idb_tx_store.clone()).flatten() {
        store.set(
            JsString::from(id.to_string()),
            JsValue::from(transaction.clone()),
            false,
            context,
        )?;
    }
    Ok(transaction)
}

fn build_store(
    db: &str,
    store: &str,
    transaction: Option<u64>,
    context: &mut Context,
) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let meta = store_meta(db, store);
    let index_names = JsArray::new(context)?;
    let mut indexes: Vec<&String> = meta.indexes.keys().collect();
    indexes.sort();
    for index in indexes {
        index_names.push(js_string_value(index), context)?;
    }
    let key_path = match &meta.key_path {
        Some(path) => js_string_value(path),
        None => JsValue::null(),
    };
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(DB_NAME_KEY),
            js_string_value(db),
            Attribute::empty(),
        )
        .property(
            JsString::from(STORE_NAME_KEY),
            js_string_value(store),
            Attribute::empty(),
        )
        .property(
            JsString::from("name"),
            js_string_value(store),
            Attribute::all(),
        )
        .property(JsString::from("keyPath"), key_path, Attribute::all())
        .property(
            JsString::from("autoIncrement"),
            JsValue::from(meta.auto_increment),
            Attribute::all(),
        )
        .property(
            JsString::from("indexNames"),
            JsValue::from(index_names),
            Attribute::all(),
        );
    if let Some(transaction) = transaction {
        object.property(
            JsString::from(TX_ID_KEY),
            JsValue::from(transaction as f64),
            Attribute::empty(),
        );
    }
    let methods: [Method; 12] = [
        ("put", js_idb_store_put),
        ("add", js_idb_store_add),
        ("get", js_idb_store_get),
        ("getKey", js_idb_store_get_key),
        ("getAll", js_idb_store_get_all),
        ("delete", js_idb_store_delete),
        ("clear", js_idb_store_clear),
        ("count", js_idb_store_count),
        ("createIndex", js_idb_create_index),
        ("deleteIndex", js_idb_delete_index),
        ("index", js_idb_store_index),
        ("openCursor", js_idb_store_open_cursor),
    ];
    for (method, function) in methods {
        let function = NativeFunction::from_fn_ptr(function);
        object.property(
            JsString::from(method),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let function = NativeFunction::from_fn_ptr(js_idb_store_open_key_cursor);
    object.property(
        JsString::from("openKeyCursor"),
        function.to_js_function(&realm),
        Attribute::all(),
    );
    Ok(object.build())
}

fn build_index(
    db: &str,
    store: &str,
    name: &str,
    meta: &IndexMeta,
    transaction: Option<u64>,
    context: &mut Context,
) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let key_path = key_paths_to_js(&meta.key_path, context)?;
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(DB_NAME_KEY),
            js_string_value(db),
            Attribute::empty(),
        )
        .property(
            JsString::from(STORE_NAME_KEY),
            js_string_value(store),
            Attribute::empty(),
        )
        .property(
            JsString::from(INDEX_NAME_KEY),
            js_string_value(name),
            Attribute::empty(),
        )
        .property(
            JsString::from("name"),
            js_string_value(name),
            Attribute::all(),
        )
        .property(JsString::from("keyPath"), key_path, Attribute::all())
        .property(
            JsString::from("unique"),
            JsValue::from(meta.unique),
            Attribute::all(),
        )
        .property(
            JsString::from("multiEntry"),
            JsValue::from(false),
            Attribute::all(),
        )
        .property(
            JsString::from("objectStoreName"),
            js_string_value(store),
            Attribute::all(),
        );
    if let Some(transaction) = transaction {
        object.property(
            JsString::from(TX_ID_KEY),
            JsValue::from(transaction as f64),
            Attribute::empty(),
        );
    }
    let methods: [Method; 6] = [
        ("get", js_idb_index_get),
        ("getKey", js_idb_index_get_key),
        ("getAll", js_idb_index_get_all),
        ("getAllKeys", js_idb_index_get_all_keys),
        ("count", js_idb_index_count),
        ("openCursor", js_idb_index_open_cursor),
    ];
    for (method, function) in methods {
        let function = NativeFunction::from_fn_ptr(function);
        object.property(
            JsString::from(method),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let function = NativeFunction::from_fn_ptr(js_idb_index_open_key_cursor);
    object.property(
        JsString::from("openKeyCursor"),
        function.to_js_function(&realm),
        Attribute::all(),
    );
    Ok(object.build())
}

// ---------------------------------------------------------------------------
// Database methods
// ---------------------------------------------------------------------------

fn js_idb_create_store(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("createObjectStore requires a database"));
    };
    let Some(store) = string_arg(args, 0, context) else {
        return Err(host_error("createObjectStore requires a name"));
    };
    let options = args.get(1).and_then(|value| value.as_object());
    let mut key_path = None;
    let mut auto_increment = false;
    if let Some(options) = &options {
        if let Ok(value) = options.get(JsString::from("keyPath"), context) {
            key_path = value
                .as_string()
                .map(|value| value.to_std_string_escaped())
                .filter(|value| !value.is_empty());
        }
        if let Ok(value) = options.get(JsString::from("autoIncrement"), context) {
            auto_increment = value.as_boolean().unwrap_or(false);
        }
    }
    ensure_loaded(&db);
    with_state(|state| {
        if let Some(database) = state.idb_databases.get_mut(&db) {
            database.stores.entry(store.clone()).or_default();
            // Keep existing metadata (notably the autoIncrement generator)
            // when the store is created again on a later upgrade.
            if !database.meta.contains_key(&store) {
                database.meta.insert(
                    store.clone(),
                    StoreMeta {
                        key_path,
                        auto_increment,
                        generator: 0.0,
                        indexes: HashMap::new(),
                    },
                );
            }
        }
    });
    persist_db(&db);
    Ok(JsValue::from(build_store(&db, &store, None, context)?))
}

fn js_idb_delete_store(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("deleteObjectStore requires a database"));
    };
    let Some(store) = string_arg(args, 0, context) else {
        return Ok(JsValue::undefined());
    };
    ensure_loaded(&db);
    with_state(|state| {
        if let Some(database) = state.idb_databases.get_mut(&db) {
            database.stores.remove(&store);
            database.meta.remove(&store);
        }
    });
    persist_db(&db);
    Ok(JsValue::undefined())
}

fn js_idb_transaction(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("transaction requires a database"));
    };
    let mut stores = Vec::new();
    if let Some(value) = args.first() {
        if let Some(name) = value.as_string() {
            stores.push(name.to_std_string_escaped());
        } else if let Some(object) = value.as_object()
            && let Ok(array) = JsArray::from_object(object.clone())
        {
            let length = array.length(context)?;
            for index in 0..length {
                if let Ok(value) = array.get(index, context)
                    && let Some(name) = value.as_string()
                {
                    stores.push(name.to_std_string_escaped());
                }
            }
        }
    }
    // The mode defaults to "readwrite" when omitted, per the IDL: an
    // explicit "readonly" (or, leniently, anything that is not exactly
    // that) selects the mode; unknown strings keep the readwrite default.
    let mode = match string_arg(args, 1, context).as_deref() {
        Some("readonly") => IdbTxMode::Readonly,
        _ => IdbTxMode::Readwrite,
    };
    ensure_loaded(&db);
    let id = next_id().ok_or_else(|| host_error("runtime is not active"))?;
    with_state(|state| {
        state.idb_txs.insert(
            id,
            IdbTransaction {
                db: db.clone(),
                pending: 0,
                completed: false,
                mode,
                stores: stores.clone(),
                aborted: false,
                abort_notified: false,
                dirty: false,
                snapshots: HashMap::new(),
            },
        );
    });
    let transaction = build_transaction(id, &db, &stores, mode.as_str(), context)?;
    // Queue a checkpoint so a transaction that never receives a request
    // still completes on the next drain instead of never firing.
    push_task(IdbTask {
        request: 0,
        tx: None,
        operation: IdbOperation::TransactionCheckpoint { tx: id },
    });
    Ok(JsValue::from(transaction))
}

fn js_idb_close(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    // Really unregister the connection (idempotently): pending upgrades
    // and deletes blocked on other connections observe the close at
    // their next registry poll / execution check. The object stays
    // usable as a handle to the in-memory database, as before; `close`
    // only drops its registry registration. Fires `onclose` once.
    let Some(name) = db_name(this, context) else {
        return Ok(JsValue::undefined());
    };
    let Some(conn_id) = conn_id_of(this, context) else {
        return Ok(JsValue::undefined());
    };
    let key = registry_key(&name);
    if unregister_connection(&key, conn_id) {
        unregister_connection_object(conn_id, context);
        if let Some(object) = this.as_object() {
            let _ = object.set(JsString::from(CONN_ID_KEY), JsValue::null(), false, context);
            fire_handler(&object, "onclose", context);
        }
    }
    Ok(JsValue::undefined())
}

fn js_idb_tx_abort(this: &JsValue, _args: &[JsValue], _context: &mut Context) -> JsResult<JsValue> {
    let Some(tx) = tx_id(this, _context) else {
        return Ok(JsValue::undefined());
    };
    let should_abort = with_state(|state| {
        let Some(transaction) = state.idb_txs.get_mut(&tx) else {
            return false;
        };
        if transaction.aborted || transaction.completed {
            return false;
        }
        transaction.aborted = true;
        true
    })
    .unwrap_or(false);
    if !should_abort {
        return Ok(JsValue::undefined());
    }
    // Undo writes already applied by this transaction. Writes still queued
    // are failed by the aborted gate in `process_one` when they are reached,
    // and later requests throw in `check_tx_access`.
    rollback_tx(tx);
    // Fire `onabort` asynchronously, behind any queued requests, so a
    // handler assigned after `abort()` in the same turn still runs.
    push_task(IdbTask {
        request: 0,
        tx: None,
        operation: IdbOperation::AbortNotify { tx },
    });
    Ok(JsValue::undefined())
}

fn js_idb_tx_object_store(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("objectStore requires a transaction"));
    };
    let Some(tx) = tx_id(this, context) else {
        return Err(host_error("objectStore requires a transaction"));
    };
    let Some(store) = string_arg(args, 0, context) else {
        return Err(host_error("objectStore requires a name"));
    };
    ensure_loaded(&db);
    // Scope (and aborted/finished) enforcement: a store outside this
    // transaction's scope is a NotFoundError, as in a browser.
    check_tx_access(Some(tx), Some(&store), false)?;
    let exists = with_state(|state| {
        state
            .idb_databases
            .get(&db)
            .map(|database| database.stores.contains_key(&store))
    })
    .flatten()
    .unwrap_or(false);
    if !exists {
        return Err(host_error("NotFoundError: object store does not exist"));
    }
    Ok(JsValue::from(build_store(&db, &store, Some(tx), context)?))
}

// ---------------------------------------------------------------------------
// Store requests
// ---------------------------------------------------------------------------

fn store_request(
    this: &JsValue,
    context: &mut Context,
    operation: impl FnOnce(&str, &str, Option<u64>) -> IdbOperation,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("invalid object store"));
    };
    let Some(store) = store_name(this, context) else {
        return Err(host_error("invalid object store"));
    };
    let transaction = tx_id(this, context);
    let operation = operation(&db, &store, transaction);
    let write = matches!(
        &operation,
        IdbOperation::Put { .. }
            | IdbOperation::Delete { .. }
            | IdbOperation::Clear { .. }
            | IdbOperation::CreateIndex { .. }
            | IdbOperation::DeleteIndex { .. }
    );
    check_tx_access(transaction, Some(&store), write)?;
    let (request_id, request) = new_request(context)?;
    bump_pending(transaction);
    push_task(IdbTask {
        request: request_id,
        tx: transaction,
        operation,
    });
    Ok(JsValue::from(request))
}

fn index_request(
    this: &JsValue,
    context: &mut Context,
    operation: impl FnOnce(&str, &str, &str, Option<u64>) -> IdbOperation,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("invalid index"));
    };
    let Some(store) = store_name(this, context) else {
        return Err(host_error("invalid index"));
    };
    let Some(index) = index_name(this, context) else {
        return Err(host_error("invalid index"));
    };
    let transaction = tx_id(this, context);
    let operation = operation(&db, &store, &index, transaction);
    check_tx_access(transaction, Some(&store), false)?;
    let (request_id, request) = new_request(context)?;
    bump_pending(transaction);
    push_task(IdbTask {
        request: request_id,
        tx: transaction,
        operation,
    });
    Ok(JsValue::from(request))
}

fn js_idb_store_put(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    store_put_common(this, args, context, false)
}

fn js_idb_store_add(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    store_put_common(this, args, context, true)
}

fn store_put_common(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    add_only: bool,
) -> JsResult<JsValue> {
    // Structured-clone the value synchronously (as browsers do): function,
    // symbol, and DOM-node values throw a DataCloneError here instead of
    // being silently degraded to null.
    let value = match args.first() {
        Some(value) => clone_to_json(value, context)?,
        None => Value::Null,
    };
    let key = match args.get(1) {
        Some(key) if !key.is_null_or_undefined() => {
            let Some(key) = js_key_from_value(key, context, 0) else {
                return Err(host_error("DataError: value is not a valid IndexedDB key"));
            };
            Some(key)
        }
        _ => None,
    };
    store_request(this, context, move |db, store, _| IdbOperation::Put {
        db: db.to_owned(),
        store: store.to_owned(),
        key,
        value,
        add_only,
    })
}

fn js_idb_store_get(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?
        .ok_or_else(|| host_error("get requires a key or key range"))?;
    store_request(this, context, move |db, store, _| IdbOperation::Get {
        db: db.to_owned(),
        store: store.to_owned(),
        query,
    })
}

fn js_idb_store_get_key(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?
        .ok_or_else(|| host_error("getKey requires a key or key range"))?;
    store_request(this, context, move |db, store, _| IdbOperation::GetKey {
        db: db.to_owned(),
        store: store.to_owned(),
        query,
    })
}

fn parse_all_args(
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<(Option<Query>, Option<usize>)> {
    let mut query = None;
    let mut count = None;
    match args.first() {
        Some(value) if value.as_number().is_some() => {
            count = parse_count(value);
        }
        Some(value) if !value.is_null_or_undefined() => {
            query = Some(parse_query(value, context)?);
            count = args.get(1).and_then(parse_count);
        }
        _ => {}
    }
    Ok((query, count))
}

fn js_idb_store_get_all(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (query, count) = parse_all_args(args, context)?;
    store_request(this, context, move |db, store, _| IdbOperation::GetAll {
        db: db.to_owned(),
        store: store.to_owned(),
        query,
        count,
    })
}

fn js_idb_store_delete(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?
        .ok_or_else(|| host_error("delete requires a key or key range"))?;
    store_request(this, context, move |db, store, _| IdbOperation::Delete {
        db: db.to_owned(),
        store: store.to_owned(),
        query,
    })
}

fn js_idb_store_clear(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    store_request(this, context, |db, store, _| IdbOperation::Clear {
        db: db.to_owned(),
        store: store.to_owned(),
    })
}

fn js_idb_store_count(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?;
    store_request(this, context, move |db, store, _| IdbOperation::Count {
        db: db.to_owned(),
        store: store.to_owned(),
        query,
    })
}

fn js_idb_create_index(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("createIndex requires an object store"));
    };
    let Some(store) = store_name(this, context) else {
        return Err(host_error("createIndex requires an object store"));
    };
    let Some(name) = string_arg(args, 0, context) else {
        return Err(host_error("createIndex requires a name"));
    };
    let Some(key_path_value) = args.get(1) else {
        return Err(host_error("createIndex requires a keyPath"));
    };
    if key_path_value.is_null_or_undefined() {
        return Err(host_error("createIndex requires a keyPath"));
    }
    let key_path = key_paths_from_value(key_path_value, context)?;
    let unique = args
        .get(2)
        .and_then(|value| value.as_object())
        .and_then(|options| {
            options
                .get(JsString::from("unique"), context)
                .ok()
                .and_then(|value| value.as_boolean())
        })
        .unwrap_or(false);
    let index_meta = IndexMeta { key_path, unique };
    ensure_loaded(&db);
    let transaction = tx_id(this, context);
    check_tx_access(transaction, Some(&store), true)?;
    if let Some(tx_id) = transaction {
        snapshot_store(tx_id, &db, &store);
    }
    let created = with_state(|state| {
        let Some(database) = state.idb_databases.get_mut(&db) else {
            return false;
        };
        if !database.stores.contains_key(&store) {
            return false;
        }
        database
            .meta
            .entry(store.clone())
            .or_default()
            .indexes
            .insert(name.clone(), index_meta.clone());
        true
    })
    .unwrap_or(false);
    if !created {
        return Err(host_error("NotFoundError: object store does not exist"));
    }
    // Schema changes outside a transaction (the upgrade path, where the
    // store carries no transaction) persist immediately as before; inside
    // a transaction persistence is deferred to successful completion.
    if transaction.is_some() {
        mark_tx_dirty(transaction);
    } else {
        persist_db(&db);
    }
    Ok(JsValue::from(build_index(
        &db,
        &store,
        &name,
        &index_meta,
        transaction,
        context,
    )?))
}

fn js_idb_delete_index(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("deleteIndex requires an object store"));
    };
    let Some(store) = store_name(this, context) else {
        return Err(host_error("deleteIndex requires an object store"));
    };
    let Some(name) = string_arg(args, 0, context) else {
        return Ok(JsValue::undefined());
    };
    ensure_loaded(&db);
    let transaction = tx_id(this, context);
    check_tx_access(transaction, Some(&store), true)?;
    if let Some(tx_id) = transaction {
        snapshot_store(tx_id, &db, &store);
    }
    with_state(|state| {
        if let Some(database) = state.idb_databases.get_mut(&db)
            && let Some(meta) = database.meta.get_mut(&store)
        {
            meta.indexes.remove(&name);
        }
    });
    if transaction.is_some() {
        mark_tx_dirty(transaction);
    } else {
        persist_db(&db);
    }
    Ok(JsValue::undefined())
}

fn js_idb_store_index(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("index requires an object store"));
    };
    let Some(store) = store_name(this, context) else {
        return Err(host_error("index requires an object store"));
    };
    let Some(name) = string_arg(args, 0, context) else {
        return Err(host_error("index requires a name"));
    };
    let meta = store_meta(&db, &store);
    let Some(index_meta) = meta.indexes.get(&name).cloned() else {
        return Err(host_error("NotFoundError: index does not exist"));
    };
    let transaction = tx_id(this, context);
    Ok(JsValue::from(build_index(
        &db,
        &store,
        &name,
        &index_meta,
        transaction,
        context,
    )?))
}

// ---------------------------------------------------------------------------
// Index requests
// ---------------------------------------------------------------------------

fn js_idb_index_get(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?;
    index_request(this, context, move |db, store, index, _| {
        IdbOperation::IndexQuery {
            db: db.to_owned(),
            store: store.to_owned(),
            index: index.to_owned(),
            kind: QueryKind::Get,
            query,
            count: None,
        }
    })
}

fn js_idb_index_get_key(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?;
    index_request(this, context, move |db, store, index, _| {
        IdbOperation::IndexQuery {
            db: db.to_owned(),
            store: store.to_owned(),
            index: index.to_owned(),
            kind: QueryKind::GetKey,
            query,
            count: None,
        }
    })
}

fn js_idb_index_get_all(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (query, count) = parse_all_args(args, context)?;
    index_request(this, context, move |db, store, index, _| {
        IdbOperation::IndexQuery {
            db: db.to_owned(),
            store: store.to_owned(),
            index: index.to_owned(),
            kind: QueryKind::GetAll,
            query,
            count,
        }
    })
}

fn js_idb_index_get_all_keys(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (query, count) = parse_all_args(args, context)?;
    index_request(this, context, move |db, store, index, _| {
        IdbOperation::IndexQuery {
            db: db.to_owned(),
            store: store.to_owned(),
            index: index.to_owned(),
            kind: QueryKind::GetAllKeys,
            query,
            count,
        }
    })
}

fn js_idb_index_count(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = parse_optional_query(args, 0, context)?;
    index_request(this, context, move |db, store, index, _| {
        IdbOperation::IndexQuery {
            db: db.to_owned(),
            store: store.to_owned(),
            index: index.to_owned(),
            kind: QueryKind::Count,
            query,
            count: None,
        }
    })
}

// ---------------------------------------------------------------------------
// Cursors
// ---------------------------------------------------------------------------

fn build_cursor(config: &CursorConfig, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(CURSOR_REQUEST_KEY),
            JsValue::from(config.request as f64),
            Attribute::empty(),
        )
        .property(
            JsString::from(CURSOR_KEYS_ONLY_KEY),
            JsValue::from(config.keys_only),
            Attribute::empty(),
        )
        .property(
            JsString::from(CURSOR_DIRECTION_KEY),
            js_string_value(config.direction.as_str()),
            Attribute::empty(),
        )
        .property(
            JsString::from(CURSOR_PRIMARY_KEY),
            js_string_value(""),
            Attribute::all(),
        )
        .property(
            JsString::from(DB_NAME_KEY),
            js_string_value(&config.db),
            Attribute::empty(),
        )
        .property(
            JsString::from(STORE_NAME_KEY),
            js_string_value(&config.store),
            Attribute::empty(),
        )
        .property(
            JsString::from("key"),
            JsValue::undefined(),
            Attribute::all(),
        )
        .property(
            JsString::from("primaryKey"),
            JsValue::undefined(),
            Attribute::all(),
        )
        .property(
            JsString::from("value"),
            JsValue::undefined(),
            Attribute::all(),
        );
    match &config.index {
        Some(index) => {
            object.property(
                JsString::from(INDEX_NAME_KEY),
                js_string_value(index),
                Attribute::empty(),
            );
        }
        None => {
            object.property(
                JsString::from(INDEX_NAME_KEY),
                JsValue::null(),
                Attribute::empty(),
            );
        }
    }
    if let Some(range) = &config.range
        && let Ok(text) = serde_json::to_string(range)
    {
        object.property(
            JsString::from(RANGE_KEY),
            js_string_value(&text),
            Attribute::empty(),
        );
    }
    if let Some(tx) = config.tx {
        object.property(
            JsString::from(TX_ID_KEY),
            JsValue::from(tx as f64),
            Attribute::empty(),
        );
    }
    let cursor_methods: [Method; 3] = [
        ("continue", js_cursor_continue),
        ("advance", js_cursor_advance),
        ("delete", js_cursor_delete),
    ];
    for (name, function) in cursor_methods {
        let function = NativeFunction::from_fn_ptr(function);
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(object.build())
}

fn cursor_config(cursor: &JsObject, context: &mut Context) -> Option<CursorConfig> {
    let mut read = |cursor: &JsObject, key: &str| cursor.get(JsString::from(key), context).ok();
    let request = read(cursor, CURSOR_REQUEST_KEY)?.as_number()? as u64;
    let db = read(cursor, DB_NAME_KEY)?
        .as_string()?
        .to_std_string_escaped();
    let store = read(cursor, STORE_NAME_KEY)?
        .as_string()?
        .to_std_string_escaped();
    let index = read(cursor, INDEX_NAME_KEY)
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped());
    let direction = Direction::parse(
        read(cursor, CURSOR_DIRECTION_KEY)
            .and_then(|value| value.as_string())
            .map(|value| value.to_std_string_escaped()),
    );
    let range = read(cursor, RANGE_KEY)
        .and_then(|value| value.as_string())
        .and_then(|value| serde_json::from_str(&value.to_std_string_escaped()).ok());
    let tx = read(cursor, TX_ID_KEY)
        .and_then(|value| value.as_number())
        .map(|value| value as u64);
    let keys_only = read(cursor, CURSOR_KEYS_ONLY_KEY)
        .and_then(|value| value.as_boolean())
        .unwrap_or(false);
    Some(CursorConfig {
        db,
        store,
        index,
        range,
        direction,
        request,
        tx,
        keys_only,
    })
}

fn start_cursor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    keys_only: bool,
) -> JsResult<JsValue> {
    let Some(db) = db_name(this, context) else {
        return Err(host_error("invalid object store or index"));
    };
    let Some(store) = store_name(this, context) else {
        return Err(host_error("invalid object store or index"));
    };
    let index = index_name(this, context);
    let transaction = tx_id(this, context);
    // Opening a cursor is a read: allowed in readonly transactions too.
    check_tx_access(transaction, Some(&store), false)?;
    let mut range = args
        .first()
        .filter(|value| !value.is_null_or_undefined())
        .and_then(|value| range_from_value(value, context));
    if range.is_none()
        && let Some(key) = args
            .first()
            .filter(|value| !value.is_null_or_undefined())
            .and_then(|value| js_key_from_value(value, context, 0))
    {
        // Be lenient: a bare key is treated as a single-key range.
        range = Some(KeyRange::only(key));
    }
    let direction = Direction::parse(
        args.get(1)
            .and_then(|value| value.as_string())
            .map(|value| value.to_std_string_escaped()),
    );
    let (request_id, request) = new_request(context)?;
    bump_pending(transaction);
    let config = CursorConfig {
        db,
        store,
        index,
        range,
        direction,
        request: request_id,
        tx: transaction,
        keys_only,
    };
    let cursor = build_cursor(&config, context)?;
    let _ = cursor.set(
        JsString::from("request"),
        JsValue::from(request.clone()),
        false,
        context,
    );
    push_task(IdbTask {
        request: request_id,
        tx: transaction,
        operation: IdbOperation::Cursor {
            db: config.db,
            store: config.store,
            index: config.index,
            range: config.range,
            direction: config.direction,
            cursor,
            advance: 0,
            initial: true,
        },
    });
    Ok(JsValue::from(request))
}

fn js_idb_store_open_cursor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    start_cursor(this, args, context, false)
}

fn js_idb_store_open_key_cursor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    start_cursor(this, args, context, true)
}

fn js_idb_index_open_cursor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    start_cursor(this, args, context, false)
}

fn js_idb_index_open_key_cursor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    start_cursor(this, args, context, true)
}

fn push_cursor_step(this: &JsValue, advance: usize, context: &mut Context) -> JsResult<JsValue> {
    let Some(cursor) = this.as_object() else {
        return Err(host_error("invalid cursor"));
    };
    let Some(config) = cursor_config(&cursor, context) else {
        return Err(host_error("invalid cursor"));
    };
    check_tx_access(config.tx, Some(&config.store), false)?;
    bump_pending(config.tx);
    if let Some(request) = request_object(config.request, context) {
        let _ = request.set(
            JsString::from("readyState"),
            js_string_value("pending"),
            false,
            context,
        );
    }
    push_task(IdbTask {
        request: config.request,
        tx: config.tx,
        operation: IdbOperation::Cursor {
            db: config.db,
            store: config.store,
            index: config.index,
            range: config.range,
            direction: config.direction,
            cursor,
            advance,
            initial: false,
        },
    });
    Ok(JsValue::undefined())
}

fn js_cursor_continue(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    push_cursor_step(this, 1, context)
}

fn js_cursor_advance(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let count = args.first().and_then(JsValue::as_number).unwrap_or(1.0);
    let steps = if count < 1.0 { 1 } else { count as usize };
    push_cursor_step(this, steps, context)
}

fn js_cursor_delete(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(cursor) = this.as_object() else {
        return Err(host_error("invalid cursor"));
    };
    let Some(config) = cursor_config(&cursor, context) else {
        return Err(host_error("invalid cursor"));
    };
    let encoded = cursor
        .get(JsString::from(CURSOR_PRIMARY_KEY), context)
        .ok()
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    if encoded.is_empty() {
        return Err(host_error("InvalidStateError: cursor is not positioned"));
    }
    // Cursor deletion is a write and obeys the transaction mode.
    check_tx_access(config.tx, Some(&config.store), true)?;
    let primary = key_decode(&encoded);
    let (request_id, request) = new_request(context)?;
    bump_pending(config.tx);
    push_task(IdbTask {
        request: request_id,
        tx: config.tx,
        operation: IdbOperation::Delete {
            db: config.db,
            store: config.store,
            query: Query::Key(primary),
        },
    });
    Ok(JsValue::from(request))
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

fn normalize_store(values: HashMap<String, Value>) -> HashMap<String, Value> {
    let mut normalized = HashMap::with_capacity(values.len());
    for (key, value) in values {
        normalized.insert(key_encode(&key_decode(&key)), value);
    }
    normalized
}

fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn content_of(database: &IdbDatabase) -> DbContent {
    DbContent {
        version: database.version,
        stores: database.stores.clone(),
        meta: database.meta.clone(),
    }
}

fn persisted_to_db(persisted: PersistedDb, disk: DiskFingerprint) -> IdbDatabase {
    let mut meta = persisted.meta;
    // Version gate: legacy (format_version 0) files hold plain JSON values.
    // Escape any that exactly match a clone-tag shape so they keep decoding
    // as the plain objects they were stored as; format-version >= 1 values
    // are already clone-encoded (the encoder escapes tag-shaped plain
    // objects itself). Either way the in-memory stores are always
    // clone-decodable, which keeps the freshness merge purely opaque.
    let legacy = persisted.format_version == 0;
    let stores: HashMap<String, HashMap<String, Value>> = persisted
        .stores
        .into_iter()
        .map(|(store, values)| {
            meta.entry(store.clone()).or_default();
            let values = if legacy {
                values
                    .into_iter()
                    .map(|(key, value)| {
                        let mut next_id = 0usize;
                        (key, escape_legacy_clone_value(&value, &mut next_id))
                    })
                    .collect()
            } else {
                values
            };
            (store, normalize_store(values))
        })
        .collect();
    let baseline = DbContent {
        version: persisted.version,
        stores: stores.clone(),
        meta: meta.clone(),
    };
    IdbDatabase {
        version: persisted.version,
        stores,
        meta,
        disk,
        baseline,
    }
}

/// First load of a database: read the file (if any) and remember its
/// fingerprint and content as the merge baseline. A missing or unreadable
/// file yields an empty database, as before; a present-but-corrupt file
/// still gets its fingerprint tracked so a later external fix is noticed.
fn load_db_from_disk(dir: &Path, name: &str) -> IdbDatabase {
    let path = db_path(dir, name);
    let bytes = read_locked(&path).ok().flatten();
    let disk = match &bytes {
        Some(bytes) => DiskFingerprint {
            exists: true,
            len: bytes.len() as u64,
            hash: fnv1a_hash(bytes),
            mtime: std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .ok(),
        },
        None => DiskFingerprint::missing(),
    };
    bytes
        .and_then(|bytes| serde_json::from_slice::<PersistedDb>(&bytes).ok())
        .map(|persisted| persisted_to_db(persisted, disk.clone()))
        .unwrap_or_else(|| IdbDatabase {
            disk,
            ..IdbDatabase::default()
        })
}

/// Result of comparing the file on disk with a tracked fingerprint.
enum DiskProbe {
    /// File matches the tracked fingerprint (the carried fingerprint may
    /// have a refreshed mtime after an identical-content rewrite).
    Unchanged(DiskFingerprint),
    /// File exists with different content; carries the parsed database.
    Changed(IdbDatabase),
    /// File existed when tracked but is now gone (external deletion).
    Missing,
}

fn probe_disk(path: &Path, tracked: &DiskFingerprint) -> DiskProbe {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return if tracked.exists {
                DiskProbe::Missing
            } else {
                DiskProbe::Unchanged(DiskFingerprint::missing())
            };
        }
    };
    let len = metadata.len();
    let mtime = metadata.modified().ok();
    // Cheap path: identical stat means identical file in this task model.
    if tracked.exists && tracked.len == len && tracked.mtime.is_some() && tracked.mtime == mtime {
        return DiskProbe::Unchanged(tracked.clone());
    }
    let bytes = match read_locked(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return if tracked.exists {
                DiskProbe::Missing
            } else {
                DiskProbe::Unchanged(DiskFingerprint::missing())
            };
        }
        // Unreadable for any other reason: keep the in-memory state rather
        // than clobbering it or panicking.
        Err(_) => return DiskProbe::Unchanged(tracked.clone()),
    };
    let fingerprint = DiskFingerprint {
        exists: true,
        len: bytes.len() as u64,
        hash: fnv1a_hash(&bytes),
        mtime,
    };
    if tracked.exists && tracked.len == fingerprint.len && tracked.hash == fingerprint.hash {
        // Same content, only the mtime moved (identical rewrite).
        return DiskProbe::Unchanged(fingerprint);
    }
    match serde_json::from_slice::<PersistedDb>(&bytes) {
        Ok(persisted) => DiskProbe::Changed(persisted_to_db(persisted, fingerprint)),
        // Corrupt on-disk content: keep serving the in-memory state.
        Err(_) => DiskProbe::Unchanged(tracked.clone()),
    }
}

/// Whether any transaction of this runtime holds applied-but-unpersisted
/// writes for `name` (deferred persist pending). Completed and aborted
/// transactions do not count: a completing transaction's persist is the
/// boundary at which the deferred merge runs.
fn db_has_uncommitted_writes(name: &str) -> bool {
    with_state(|state| {
        state
            .idb_txs
            .values()
            .any(|tx| tx.db == name && tx.dirty && !tx.completed && !tx.aborted)
    })
    .unwrap_or(false)
}

fn set_disk_fingerprint(name: &str, fingerprint: DiskFingerprint) {
    with_state(|state| {
        if let Some(database) = state.idb_databases.get_mut(name) {
            database.disk = fingerprint;
        }
    });
}

/// Per-key three-way merge of `current` onto `disk`, where `baseline` is
/// the content both diverged from:
///
/// - a store/key deleted in `current` (present in `baseline`, absent in
///   `current`) is removed from the result, even if `disk` changed it;
/// - a key added or changed in `current` wins over `disk`'s value for that
///   key (so for same-key concurrent writes the runtime persisting now —
///   typically the later transaction completion — wins);
/// - keys untouched by `current` take `disk`'s state, including stores
///   only `disk` has, so other runtimes' committed keys survive;
/// - a store cleared in `current` removes the baseline keys, but keys
///   another runtime added concurrently (absent from `baseline`) survive;
/// - metadata follows the same rule, except the autoIncrement generator
///   always takes the maximum so key generation cannot regress and reuse
///   a key the other runtime already handed out;
/// - the version is `current`'s if this runtime changed it, else `disk`'s.
fn merge_delta(baseline: &DbContent, current: &DbContent, disk: &DbContent) -> DbContent {
    let version = if current.version != baseline.version {
        current.version
    } else {
        disk.version
    };

    let mut stores: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let store_names: HashSet<&String> = baseline
        .stores
        .keys()
        .chain(current.stores.keys())
        .chain(disk.stores.keys())
        .collect();
    for name in store_names {
        let base = baseline.stores.get(name);
        match current.stores.get(name) {
            // Deleted by this runtime: wins over any concurrent disk state.
            None if base.is_some() => {}
            None => {
                if let Some(values) = disk.stores.get(name) {
                    stores.insert(name.clone(), values.clone());
                }
            }
            Some(current_values) => {
                let mut merged = disk.stores.get(name).cloned().unwrap_or_default();
                if let Some(base_values) = base {
                    for key in base_values.keys() {
                        if !current_values.contains_key(key) {
                            merged.remove(key);
                        }
                    }
                }
                for (key, value) in current_values {
                    let unchanged = base
                        .map(|values| values.get(key) == Some(value))
                        .unwrap_or(false);
                    if !unchanged {
                        merged.insert(key.clone(), value.clone());
                    }
                }
                stores.insert(name.clone(), merged);
            }
        }
    }

    let mut meta: HashMap<String, StoreMeta> = HashMap::new();
    let meta_names: HashSet<&String> = baseline
        .meta
        .keys()
        .chain(current.meta.keys())
        .chain(disk.meta.keys())
        .collect();
    for name in meta_names {
        let base = baseline.meta.get(name);
        match current.meta.get(name) {
            None if base.is_some() => {}
            None => {
                if let Some(store_meta) = disk.meta.get(name) {
                    meta.insert(name.clone(), store_meta.clone());
                }
            }
            Some(current_meta) => {
                if base == Some(current_meta) {
                    // Untouched here: the disk metadata (if any) wins.
                    let chosen = disk.meta.get(name).unwrap_or(current_meta).clone();
                    meta.insert(name.clone(), chosen);
                } else {
                    let mut merged = current_meta.clone();
                    if let Some(disk_meta) = disk.meta.get(name)
                        && disk_meta.generator > merged.generator
                    {
                        merged.generator = disk_meta.generator;
                    }
                    meta.insert(name.clone(), merged);
                }
            }
        }
    }

    DbContent {
        version,
        stores,
        meta,
    }
}

/// Adopt disk content as the new on-disk state: replace the in-memory
/// content wholesale when nothing is unpersisted, otherwise replay the
/// local delta onto the disk content with [`merge_delta`]. The merge
/// baseline becomes the disk content (matching the new fingerprint).
/// Returns the adopted content.
fn adopt_disk_content(
    name: &str,
    disk_content: DbContent,
    disk_fingerprint: DiskFingerprint,
) -> DbContent {
    let mut adopted = disk_content.clone();
    with_state(|state| {
        if let Some(database) = state.idb_databases.get_mut(name) {
            let current = content_of(database);
            if current != database.baseline {
                adopted = merge_delta(&database.baseline, &current, &disk_content);
            }
            database.version = adopted.version;
            database.stores.clone_from(&adopted.stores);
            database.meta.clone_from(&adopted.meta);
            database.disk = disk_fingerprint;
            database.baseline = disk_content;
        }
    });
    adopted
}

/// Empty content for an externally deleted database file. The version is
/// preserved so a later open with a higher version runs an upgrade (and
/// can recreate stores) instead of silently reviving the old version.
fn missing_disk_content(current_version: u64) -> DbContent {
    DbContent {
        version: current_version,
        ..DbContent::default()
    }
}

fn ensure_loaded(name: &str) {
    let dir = with_state(|state| state.indexeddb_dir.clone()).flatten();
    let already = with_state(|state| state.idb_databases.contains_key(name)).unwrap_or(false);
    if already {
        // In-memory mode (`indexeddb_dir` is `None`): there is no file to
        // be fresh against, so freshness is a no-op (single-runtime only).
        let Some(dir) = dir else {
            return;
        };
        // A dirty transaction holds applied-but-unpersisted writes; never
        // reload underneath it. The deferred reload runs as a merge at
        // transaction completion, inside `persist_db`.
        if db_has_uncommitted_writes(name) {
            return;
        }
        let Some(tracked) = with_state(|state| {
            state
                .idb_databases
                .get(name)
                .map(|database| database.disk.clone())
        })
        .flatten() else {
            return;
        };
        match probe_disk(&db_path(&dir, name), &tracked) {
            DiskProbe::Unchanged(fingerprint) => {
                if fingerprint != tracked {
                    set_disk_fingerprint(name, fingerprint);
                }
            }
            DiskProbe::Changed(disk_database) => {
                let fingerprint = disk_database.disk.clone();
                adopt_disk_content(name, content_of(&disk_database), fingerprint);
            }
            DiskProbe::Missing => {
                let current_version = with_state(|state| {
                    state
                        .idb_databases
                        .get(name)
                        .map(|database| database.version)
                })
                .flatten()
                .unwrap_or(0);
                adopt_disk_content(
                    name,
                    missing_disk_content(current_version),
                    DiskFingerprint::missing(),
                );
            }
        }
        return;
    }
    let database = match dir {
        Some(dir) => load_db_from_disk(&dir, name),
        None => IdbDatabase::default(),
    };
    with_state(|state| state.idb_databases.insert(name.to_owned(), database));
}

fn persist_db(name: &str) {
    // In-memory mode: nothing to write and no freshness to maintain.
    let Some(dir) = with_state(|state| state.indexeddb_dir.clone()).flatten() else {
        return;
    };
    let path = db_path(&dir, name);
    let Some((tracked, current)) = with_state(|state| {
        state
            .idb_databases
            .get(name)
            .map(|database| (database.disk.clone(), content_of(database)))
    })
    .flatten() else {
        return;
    };
    // Freshness checkpoint immediately before writing. When the file
    // changed under us and a transaction still has uncommitted writes,
    // do not overwrite it: the write is deferred to that transaction's
    // completion, where its delta is merged onto the newer disk state.
    // (The completing transaction itself is already marked completed by
    // the time its persist runs, so its persist proceeds to the merge.)
    let content_to_write = match probe_disk(&path, &tracked) {
        DiskProbe::Unchanged(fingerprint) => {
            if fingerprint != tracked {
                set_disk_fingerprint(name, fingerprint);
            }
            current
        }
        DiskProbe::Changed(disk_database) => {
            if db_has_uncommitted_writes(name) {
                return;
            }
            let fingerprint = disk_database.disk.clone();
            adopt_disk_content(name, content_of(&disk_database), fingerprint)
        }
        DiskProbe::Missing => {
            if db_has_uncommitted_writes(name) {
                return;
            }
            adopt_disk_content(
                name,
                missing_disk_content(current.version),
                DiskFingerprint::missing(),
            )
        }
    };
    let persisted = PersistedDb {
        version: content_to_write.version,
        format_version: CLONE_FORMAT_VERSION,
        stores: content_to_write.stores.clone(),
        meta: content_to_write.meta.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&persisted) else {
        return;
    };
    if write_atomic(&path, &bytes).is_err() {
        return;
    }
    let fingerprint = DiskFingerprint {
        exists: true,
        len: bytes.len() as u64,
        hash: fnv1a_hash(&bytes),
        mtime: std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok(),
    };
    with_state(|state| {
        if let Some(database) = state.idb_databases.get_mut(name) {
            database.version = content_to_write.version;
            database.stores.clone_from(&content_to_write.stores);
            database.meta.clone_from(&content_to_write.meta);
            database.disk = fingerprint;
            database.baseline = content_to_write;
        }
    });
}

fn db_path(dir: &Path, name: &str) -> PathBuf {
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    dir.join(format!("{sanitized}-{:016x}.json", hasher.finish()))
}

fn store_meta(db: &str, store: &str) -> StoreMeta {
    ensure_loaded(db);
    with_state(|state| {
        state
            .idb_databases
            .get(db)
            .and_then(|database| database.meta.get(store).cloned())
    })
    .flatten()
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

pub(crate) fn process_one(context: &mut Context) -> bool {
    // Registry poll on every pump (see `poll_connection_registry`): fires
    // `onversionchange` for this runtime's blocking connections and
    // completes this runtime's pending upgrades/deletes once unblocked.
    // Runs before the queued task so a same-task close-then-delete (the
    // close already unregistered synchronously) is observed here and at
    // the delete/open execution checks below.
    let polled = poll_connection_registry(context);
    let Some(task) = with_state(|state| state.idb_tasks.pop_front()).flatten() else {
        return polled;
    };
    // Internal transaction bookkeeping tasks carry no request and do not
    // count against the transaction's pending-request tally.
    match &task.operation {
        IdbOperation::TransactionCheckpoint { tx } => {
            let tx = *tx;
            maybe_complete_zero_request_tx(tx, context);
            return true;
        }
        IdbOperation::AbortNotify { tx } => {
            let tx = *tx;
            fire_tx_aborted(tx, context);
            return true;
        }
        _ => {}
    }
    // Requests queued before `abort()` was called must not be applied.
    if tx_is_aborted(task.tx) {
        finish(
            &task,
            failure("AbortError: transaction was aborted"),
            context,
        );
        return true;
    }
    match task.operation.clone() {
        IdbOperation::Open { db, version } => complete_open(&task, &db, version, context),
        IdbOperation::DeleteDatabase { db } => {
            let key = registry_key(&db);
            if registry_has_connections(&key) {
                // Blocked identically to an upgrade: fire `onblocked`,
                // park the request in the registry, and defer deletion
                // until the poll in the deleter's runtime observes that
                // every connection has been unregistered.
                register_pending_delete(PendingDelete {
                    runtime_id: runtime_id(context),
                    request_id: task.request,
                    db: db.clone(),
                    db_key: key,
                    notified: HashSet::new(),
                });
                ensure_loaded(&db);
                let current = with_state(|state| {
                    state
                        .idb_databases
                        .get(&db)
                        .map(|database| database.version)
                })
                .flatten()
                .unwrap_or(0);
                if let Some(request) = request_object(task.request, context) {
                    fire_version_change_event(&request, "onblocked", current, 0, context);
                }
            } else {
                execute_delete(task.request, &db, context);
            }
        }
        IdbOperation::Cursor {
            db,
            store,
            index,
            range,
            direction,
            cursor,
            advance,
            initial,
        } => {
            let outcome = apply_cursor(
                CursorStep {
                    db: &db,
                    store: &store,
                    index: index.as_deref(),
                    range: range.as_ref(),
                    direction,
                    cursor: &cursor,
                    advance,
                    initial,
                },
                context,
            );
            finish(&task, outcome, context);
        }
        operation => {
            let outcome = apply_operation(operation, task.tx);
            finish(&task, outcome, context);
        }
    }
    true
}

fn sorted_entries(values: &HashMap<String, Value>) -> Vec<(Key, Value)> {
    let mut entries: Vec<(Key, Value)> = values
        .iter()
        .map(|(key, value)| (key_decode(key), value.clone()))
        .collect();
    entries.sort_by(|left, right| key_compare(&left.0, &right.0));
    entries
}

fn index_keys(database: &IdbDatabase, store: &str, index: &str) -> Option<Vec<(Key, Key, Value)>> {
    let meta = database.meta.get(store)?;
    let index_meta = meta.indexes.get(index)?;
    let values = database.stores.get(store)?;
    let mut entries = Vec::new();
    for (key, value) in values {
        if let Some(index_key) = index_key(value, &index_meta.key_path) {
            entries.push((index_key, key_decode(key), value.clone()));
        }
    }
    entries.sort_by(|left, right| {
        key_compare(&left.0, &right.0).then_with(|| key_compare(&left.1, &right.1))
    });
    Some(entries)
}

fn cursor_rows(
    database: &IdbDatabase,
    store: &str,
    index: Option<&str>,
    direction: Direction,
) -> Option<Vec<CursorRow>> {
    let mut rows: Vec<CursorRow> = match index {
        None => sorted_entries(database.stores.get(store)?)
            .into_iter()
            .map(|(key, value)| CursorRow {
                index_key: None,
                key,
                value,
            })
            .collect(),
        Some(name) => {
            let entries = index_keys(database, store, name)?;
            if direction.unique() {
                let mut unique_rows = Vec::new();
                let mut previous: Option<Key> = None;
                for (index_key, key, value) in entries {
                    if previous
                        .as_ref()
                        .map(|last| key_compare(last, &index_key) == Ordering::Equal)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    previous = Some(index_key.clone());
                    unique_rows.push(CursorRow {
                        index_key: Some(index_key),
                        key,
                        value,
                    });
                }
                unique_rows
            } else {
                entries
                    .into_iter()
                    .map(|(index_key, key, value)| CursorRow {
                        index_key: Some(index_key),
                        key,
                        value,
                    })
                    .collect()
            }
        }
    };
    if direction.reversed() {
        rows.reverse();
    }
    Some(rows)
}

/// One cursor step: the query to iterate plus the cursor being advanced.
struct CursorStep<'a> {
    db: &'a str,
    store: &'a str,
    index: Option<&'a str>,
    range: Option<&'a KeyRange>,
    direction: Direction,
    cursor: &'a JsObject,
    advance: usize,
    initial: bool,
}

fn apply_cursor(step: CursorStep<'_>, context: &mut Context) -> Outcome {
    let CursorStep {
        db,
        store,
        index,
        range,
        direction,
        cursor,
        advance,
        initial,
    } = step;
    ensure_loaded(db);
    let keys_only = cursor
        .get(JsString::from(CURSOR_KEYS_ONLY_KEY), context)
        .ok()
        .and_then(|value| value.as_boolean())
        .unwrap_or(false);
    let rows = with_state(|state| {
        state
            .idb_databases
            .get(db)
            .and_then(|database| cursor_rows(database, store, index, direction))
    })
    .flatten();
    let Some(rows) = rows else {
        return failure("NotFoundError: object store or index does not exist");
    };
    let rows: Vec<CursorRow> = rows
        .into_iter()
        .filter(|row| {
            range
                .map(|range| range.includes(row.index_key.as_ref().unwrap_or(&row.key)))
                .unwrap_or(true)
        })
        .collect();
    let mark: Option<CursorMark> = cursor
        .get(JsString::from(CURSOR_MARK_KEY), context)
        .ok()
        .and_then(|value| value.as_string())
        .and_then(|value| serde_json::from_str(&value.to_std_string_escaped()).ok());
    let position = if initial {
        0
    } else {
        let start = match &mark {
            Some(mark) => rows
                .iter()
                .position(|row| {
                    let ordering = cursor_order(row, mark);
                    if direction.reversed() {
                        ordering == Ordering::Less
                    } else {
                        ordering == Ordering::Greater
                    }
                })
                .unwrap_or(rows.len()),
            None => 0,
        };
        start.saturating_add(advance.max(1) - 1)
    };
    let Some(row) = rows.get(position) else {
        let _ = cursor.set(JsString::from("key"), JsValue::undefined(), false, context);
        let _ = cursor.set(
            JsString::from("primaryKey"),
            JsValue::undefined(),
            false,
            context,
        );
        let _ = cursor.set(
            JsString::from("value"),
            JsValue::undefined(),
            false,
            context,
        );
        let _ = cursor.set(
            JsString::from(CURSOR_PRIMARY_KEY),
            js_string_value(""),
            false,
            context,
        );
        return success_js(JsValue::null());
    };
    if let Ok(text) = serde_json::to_string(&CursorMark {
        index_key: row.index_key.clone(),
        key: row.key.clone(),
    }) {
        let _ = cursor.set(
            JsString::from(CURSOR_MARK_KEY),
            js_string_value(&text),
            false,
            context,
        );
    }
    let key = key_to_js(row.index_key.as_ref().unwrap_or(&row.key), context);
    let primary = key_to_js(&row.key, context);
    let value = if keys_only {
        JsValue::undefined()
    } else {
        clone_from_json(&row.value, context)
    };
    let _ = cursor.set(JsString::from("key"), key, false, context);
    let _ = cursor.set(JsString::from("primaryKey"), primary, false, context);
    let _ = cursor.set(JsString::from("value"), value, false, context);
    let _ = cursor.set(
        JsString::from(CURSOR_PRIMARY_KEY),
        js_string_value(&key_encode(&row.key)),
        false,
        context,
    );
    success_js(JsValue::from(cursor.clone()))
}

fn apply_operation(operation: IdbOperation, tx: Option<u64>) -> Outcome {
    match operation {
        IdbOperation::Put {
            db,
            store,
            key,
            value,
            add_only,
        } => apply_put(&db, &store, key, value, tx, add_only),
        IdbOperation::Get { db, store, query } => {
            ensure_loaded(&db);
            let found = with_state(|state| {
                state
                    .idb_databases
                    .get(&db)
                    .and_then(|database| database.stores.get(&store))
                    .and_then(|values| {
                        if let Query::Key(key) = &query
                            && let Some(value) = values.get(&key_encode(key))
                        {
                            return Some(value.clone());
                        }
                        sorted_entries(values)
                            .into_iter()
                            .find(|(key, _)| query.matches(key))
                            .map(|(_, value)| value)
                    })
            })
            .flatten();
            success_json(found)
        }
        IdbOperation::GetKey { db, store, query } => {
            ensure_loaded(&db);
            let found = with_state(|state| {
                state
                    .idb_databases
                    .get(&db)
                    .and_then(|database| database.stores.get(&store))
                    .and_then(|values| {
                        sorted_entries(values)
                            .into_iter()
                            .find(|(key, _)| query.matches(key))
                            .map(|(key, _)| key_to_json(&key))
                    })
            })
            .flatten();
            success_json(found)
        }
        IdbOperation::GetAll {
            db,
            store,
            query,
            count,
        } => {
            ensure_loaded(&db);
            let values = with_state(|state| {
                state
                    .idb_databases
                    .get(&db)
                    .and_then(|database| database.stores.get(&store))
                    .map(|values| {
                        let mut matched: Vec<Value> = sorted_entries(values)
                            .into_iter()
                            .filter(|(key, _)| {
                                query.as_ref().map(|q| q.matches(key)).unwrap_or(true)
                            })
                            .map(|(_, value)| value)
                            .collect();
                        if let Some(count) = count {
                            matched.truncate(count);
                        }
                        matched
                    })
            })
            .flatten()
            .unwrap_or_default();
            let mut outcome = success_json(Some(Value::Array(values)));
            outcome.split_values = true;
            outcome
        }
        IdbOperation::Delete { db, store, query } => {
            ensure_loaded(&db);
            if let Some(tx_id) = tx {
                snapshot_store(tx_id, &db, &store);
            }
            let found = with_state(|state| {
                let database = state.idb_databases.get_mut(&db)?;
                let values = database.stores.get_mut(&store)?;
                match &query {
                    Query::Key(key) => {
                        values.remove(&key_encode(key));
                    }
                    Query::Range(range) => {
                        let doomed: Vec<String> = values
                            .keys()
                            .filter(|key| range.includes(&key_decode(key)))
                            .cloned()
                            .collect();
                        for key in doomed {
                            values.remove(&key);
                        }
                    }
                }
                Some(())
            })
            .flatten();
            match found {
                Some(()) => write_outcome(tx, db),
                None => failure("NotFoundError: object store does not exist"),
            }
        }
        IdbOperation::Clear { db, store } => {
            ensure_loaded(&db);
            if let Some(tx_id) = tx {
                snapshot_store(tx_id, &db, &store);
            }
            let found = with_state(|state| {
                state
                    .idb_databases
                    .get_mut(&db)
                    .and_then(|database| database.stores.get_mut(&store))
                    .map(|values| values.clear())
                    .is_some()
            })
            .unwrap_or(false);
            if found {
                write_outcome(tx, db)
            } else {
                failure("NotFoundError: object store does not exist")
            }
        }
        IdbOperation::Count { db, store, query } => {
            ensure_loaded(&db);
            let count = with_state(|state| {
                state
                    .idb_databases
                    .get(&db)
                    .and_then(|database| database.stores.get(&store))
                    .map(|values| {
                        sorted_entries(values)
                            .into_iter()
                            .filter(|(key, _)| {
                                query.as_ref().map(|q| q.matches(key)).unwrap_or(true)
                            })
                            .count()
                    })
            })
            .flatten()
            .unwrap_or(0);
            success_json(Some(Value::from(count as u64)))
        }
        IdbOperation::CreateIndex {
            db,
            store,
            index,
            key_path,
            unique,
        } => {
            ensure_loaded(&db);
            if let Some(tx_id) = tx {
                snapshot_store(tx_id, &db, &store);
            }
            let index_meta = IndexMeta { key_path, unique };
            let created = with_state(|state| {
                let Some(database) = state.idb_databases.get_mut(&db) else {
                    return false;
                };
                if !database.stores.contains_key(&store) {
                    return false;
                }
                database
                    .meta
                    .entry(store.clone())
                    .or_default()
                    .indexes
                    .insert(index, index_meta);
                true
            })
            .unwrap_or(false);
            if created {
                write_outcome(tx, db)
            } else {
                failure("NotFoundError: object store does not exist")
            }
        }
        IdbOperation::DeleteIndex { db, store, index } => {
            ensure_loaded(&db);
            if let Some(tx_id) = tx {
                snapshot_store(tx_id, &db, &store);
            }
            with_state(|state| {
                if let Some(database) = state.idb_databases.get_mut(&db)
                    && let Some(meta) = database.meta.get_mut(&store)
                {
                    meta.indexes.remove(&index);
                }
            });
            write_outcome(tx, db)
        }
        IdbOperation::IndexQuery {
            db,
            store,
            index,
            kind,
            query,
            count,
        } => {
            ensure_loaded(&db);
            let entries = with_state(|state| {
                state
                    .idb_databases
                    .get(&db)
                    .and_then(|database| index_keys(database, &store, &index))
            })
            .flatten();
            let Some(entries) = entries else {
                return failure("NotFoundError: index does not exist");
            };
            let matches =
                |index_key: &Key| query.as_ref().map(|q| q.matches(index_key)).unwrap_or(true);
            match kind {
                QueryKind::Get => {
                    let value = entries
                        .into_iter()
                        .find(|(index_key, _, _)| matches(index_key))
                        .map(|(_, _, value)| value);
                    success_json(value)
                }
                QueryKind::GetKey => {
                    let key = entries
                        .into_iter()
                        .find(|(index_key, _, _)| matches(index_key))
                        .map(|(_, key, _)| key_to_json(&key));
                    success_json(key)
                }
                QueryKind::GetAll => {
                    let mut values: Vec<Value> = entries
                        .into_iter()
                        .filter(|(index_key, _, _)| matches(index_key))
                        .map(|(_, _, value)| value)
                        .collect();
                    if let Some(count) = count {
                        values.truncate(count);
                    }
                    let mut outcome = success_json(Some(Value::Array(values)));
                    outcome.split_values = true;
                    outcome
                }
                QueryKind::GetAllKeys => {
                    let mut keys: Vec<Value> = entries
                        .into_iter()
                        .filter(|(index_key, _, _)| matches(index_key))
                        .map(|(_, key, _)| key_to_json(&key))
                        .collect();
                    if let Some(count) = count {
                        keys.truncate(count);
                    }
                    success_json(Some(Value::Array(keys)))
                }
                QueryKind::Count => {
                    let total = entries
                        .into_iter()
                        .filter(|(index_key, _, _)| matches(index_key))
                        .count();
                    success_json(Some(Value::from(total as u64)))
                }
            }
        }
        _ => failure("InvalidStateError"),
    }
}

fn apply_put(
    db: &str,
    store: &str,
    key: Option<Key>,
    value: Value,
    tx: Option<u64>,
    add_only: bool,
) -> Outcome {
    ensure_loaded(db);
    if let Some(tx_id) = tx {
        snapshot_store(tx_id, db, store);
    }
    let outcome = with_state(|state| {
        let Some(database) = state.idb_databases.get_mut(db) else {
            return failure("InvalidStateError: database is not open");
        };
        if !database.stores.contains_key(store) {
            return failure("NotFoundError: object store does not exist");
        }
        let mut meta = database.meta.get(store).cloned().unwrap_or_default();
        let primary = match key {
            Some(key) => Some(key),
            None => {
                let inline = meta
                    .key_path
                    .as_ref()
                    .and_then(|path| value_key(&value, path));
                match inline {
                    Some(key) => Some(key),
                    None if meta.auto_increment => {
                        meta.generator += 1.0;
                        Some(Key::Number(meta.generator))
                    }
                    None => None,
                }
            }
        };
        let Some(primary) = primary else {
            return failure("DataError: the object store requires a key and has no key generator");
        };
        if meta.auto_increment
            && let Key::Number(number) = &primary
            && *number > meta.generator
        {
            meta.generator = *number;
        }
        let encoded = key_encode(&primary);
        if add_only
            && database
                .stores
                .get(store)
                .map(|values| values.contains_key(&encoded))
                .unwrap_or(false)
        {
            return failure("ConstraintError: key already exists");
        }
        for (name, index) in &meta.indexes {
            if !index.unique {
                continue;
            }
            let Some(candidate) = index_key(&value, &index.key_path) else {
                continue;
            };
            let conflict = database
                .stores
                .get(store)
                .map(|values| {
                    values.iter().any(|(existing_key, existing_value)| {
                        existing_key != &encoded
                            && index_key(existing_value, &index.key_path)
                                .map(|other| key_compare(&other, &candidate) == Ordering::Equal)
                                .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if conflict {
                return failure(&format!(
                    "ConstraintError: unique index '{name}' already holds this key"
                ));
            }
        }
        if let Some(values) = database.stores.get_mut(store) {
            values.insert(encoded, value);
        }
        database.meta.insert(store.to_owned(), meta);
        success_json(Some(key_to_json(&primary)))
    })
    .unwrap_or_else(|| failure("InvalidStateError: runtime is not active"));
    let mut outcome = outcome;
    if outcome.success {
        if tx.is_some() {
            // Deferred: persisted once when the transaction completes.
            mark_tx_dirty(tx);
        } else {
            outcome.persist = Some(db.to_owned());
        }
    }
    outcome
}

fn complete_open(task: &IdbTask, name: &str, version: u64, context: &mut Context) {
    ensure_loaded(name);
    let Some(current) = with_state(|state| {
        state
            .idb_databases
            .get(name)
            .map(|database| database.version)
    })
    .flatten() else {
        finish(
            task,
            failure("InvalidStateError: database could not be opened"),
            context,
        );
        return;
    };
    if version != 0 && version < current {
        finish(
            task,
            failure("VersionError: requested version is lower than the existing version"),
            context,
        );
        return;
    }
    let effective = if version == 0 {
        current.max(1)
    } else {
        version
    };
    let upgraded = effective > current;
    if upgraded {
        // Blocking check: a version bump waits until every other
        // registered connection (any different connection id, including
        // another IDBDatabase object in this same runtime) has closed.
        // The opener is not registered yet, so every registered
        // connection for this database is "other" to it. Equal/lower
        // opens never reach this branch and never block.
        let key = registry_key(name);
        if registry_has_connections(&key) {
            register_pending_upgrade(PendingUpgrade {
                runtime_id: runtime_id(context),
                request_id: task.request,
                db: name.to_owned(),
                db_key: key,
                requested_version: version,
                notified: HashSet::new(),
            });
            if let Some(request) = request_object(task.request, context) {
                fire_version_change_event(&request, "onblocked", current, effective, context);
            }
            return;
        }
    }
    finish_open(task.request, name, effective, upgraded, task.tx, context);
}

/// Finish an open that is allowed to proceed: bump the version if this is
/// an upgrade, build and register the new connection, then fire
/// `onupgradeneeded` (if upgraded) and `onsuccess` with existing
/// semantics. Failed opens register no connection.
fn finish_open(
    request_id: u64,
    name: &str,
    effective_version: u64,
    upgraded: bool,
    tx: Option<u64>,
    context: &mut Context,
) {
    ensure_loaded(name);
    let previous_version = with_state(|state| {
        state
            .idb_databases
            .get(name)
            .map(|database| database.version)
    })
    .flatten()
    .unwrap_or(0);
    let database = with_state(|state| {
        let database = state.idb_databases.get_mut(name)?;
        if upgraded {
            database.version = effective_version;
        }
        Some(database.clone())
    })
    .flatten();
    let Some(database) = database else {
        complete_request_error(
            request_id,
            "InvalidStateError: database could not be opened",
            context,
        );
        if let Some(tx) = tx {
            transaction_done(tx, context);
        }
        return;
    };
    let conn_id = NEXT_CONN_ID.fetch_add(1, AtomicOrdering::SeqCst);
    let db_object = match build_database(name, &database, conn_id, context) {
        Ok(object) => object,
        Err(error) => {
            complete_request_error(request_id, &error.to_string(), context);
            if let Some(tx) = tx {
                transaction_done(tx, context);
            }
            return;
        }
    };
    register_connection(
        &registry_key(name),
        conn_id,
        ConnInfo {
            version: database.version,
            runtime_id: runtime_id(context),
        },
    );
    register_connection_object(conn_id, &db_object, context);
    if let Some(request) = request_object(request_id, context) {
        let _ = request.set(
            JsString::from("result"),
            JsValue::from(db_object.clone()),
            false,
            context,
        );
        let _ = request.set(
            JsString::from("readyState"),
            js_string_value("done"),
            false,
            context,
        );
        if upgraded {
            fire_version_change_event(
                &request,
                "onupgradeneeded",
                previous_version,
                effective_version,
                context,
            );
        }
        fire_handler(&request, "onsuccess", context);
    }
    if upgraded {
        persist_db(name);
    }
    if let Some(tx) = tx {
        transaction_done(tx, context);
    }
}

/// Perform a deletion that is allowed to proceed (no registered
/// connections): drop this runtime's in-memory state, remove the file,
/// and fire `onsuccess`. Other runtimes observe the missing file through
/// the freshness probe on their next clean access.
fn execute_delete(request_id: u64, db: &str, context: &mut Context) {
    with_state(|state| {
        state.idb_databases.remove(db);
    });
    if let Some(dir) = with_state(|state| state.indexeddb_dir.clone()).flatten() {
        let _ = std::fs::remove_file(db_path(&dir, db));
    }
    // Drop the now-idle registry entry (connections are empty here and
    // this request's pending entry was already claimed/removed).
    let key = registry_key(db);
    {
        let mut registry = registry_lock();
        let idle = registry
            .get(&key)
            .map(|entry| {
                entry.connections.is_empty()
                    && entry.pending_upgrades.is_empty()
                    && entry.pending_deletes.is_empty()
            })
            .unwrap_or(false);
        if idle {
            registry.remove(&key);
        }
    }
    let task = IdbTask {
        request: request_id,
        tx: None,
        operation: IdbOperation::DeleteDatabase { db: db.to_owned() },
    };
    finish(&task, success_json(None), context);
}

/// Complete a pending upgrade claimed by the poll. Re-validates against
/// fresh state (another pending may have registered a connection first,
/// or the version may have moved beyond the request): re-parks if other
/// connections now block, errors `VersionError` if now too low, else
/// finishes the open with the original semantics.
fn complete_pending_upgrade(pending: PendingUpgrade, context: &mut Context) {
    ensure_loaded(&pending.db);
    let Some(current) = with_state(|state| {
        state
            .idb_databases
            .get(&pending.db)
            .map(|database| database.version)
    })
    .flatten() else {
        complete_request_error(
            pending.request_id,
            "InvalidStateError: database could not be opened",
            context,
        );
        return;
    };
    let raw = pending.requested_version;
    if raw != 0 && raw < current {
        complete_request_error(
            pending.request_id,
            "VersionError: requested version is lower than the existing version",
            context,
        );
        return;
    }
    let effective = if raw == 0 { current.max(1) } else { raw };
    if effective > current && registry_has_connections(&pending.db_key) {
        requeue_pending_upgrade(pending);
        return;
    }
    finish_open(
        pending.request_id,
        &pending.db,
        effective,
        effective > current,
        None,
        context,
    );
}

/// Complete a pending delete claimed by the poll; re-parks if a
/// connection was registered after the claim.
fn complete_pending_delete(pending: PendingDelete, context: &mut Context) {
    if registry_has_connections(&pending.db_key) {
        requeue_pending_delete(pending);
        return;
    }
    execute_delete(pending.request_id, &pending.db, context);
}

/// Poll the process-wide registry from this runtime's pump. Two jobs:
/// (1) for every pending upgrade/delete blocked by a connection owned
/// by *this* runtime, fire that connection's `onversionchange` exactly
/// once (`notified` is marked under the lock, before firing);
/// (2) claim this runtime's own pending upgrades/deletes when no
/// connections remain registered for the database, and complete them
/// after releasing the lock (completion re-validates, so a connection
/// registered by an earlier completion in the same poll re-parks the
/// later pending instead of racing it).
///
/// Returns whether anything fired or completed; `process_one` folds
/// that into its result so `drive_event_loop`/`drain_ready` keep pumping
/// work queued by the fired handlers without busy-spinning (a fully
/// blocked pending with no local connections to notify is a no-op).
fn poll_connection_registry(context: &mut Context) -> bool {
    let runtime = runtime_id(context);
    // (conn_id, old_version, new_version) for each versionchange event.
    let mut fires: Vec<(u64, u64, u64)> = Vec::new();
    let mut upgrades: Vec<PendingUpgrade> = Vec::new();
    let mut deletes: Vec<PendingDelete> = Vec::new();
    {
        let mut registry = registry_lock();
        for entry in registry.values_mut() {
            let blocked = !entry.connections.is_empty();
            // This runtime's connections on the database, pre-collected
            // so the pending vectors can be rebuilt without borrow
            // conflicts.
            let local: Vec<(u64, u64)> = entry
                .connections
                .iter()
                .filter(|(_, info)| info.runtime_id == runtime)
                .map(|(conn_id, info)| (*conn_id, info.version))
                .collect();
            let taken_upgrades = std::mem::take(&mut entry.pending_upgrades);
            for mut pending in taken_upgrades {
                if pending.runtime_id == runtime && !blocked {
                    upgrades.push(pending);
                    continue;
                }
                for &(conn_id, conn_version) in &local {
                    if pending.notified.insert(conn_id) {
                        let new_version = if pending.requested_version == 0 {
                            conn_version.max(1)
                        } else {
                            pending.requested_version
                        };
                        fires.push((conn_id, conn_version, new_version));
                    }
                }
                entry.pending_upgrades.push(pending);
            }
            let taken_deletes = std::mem::take(&mut entry.pending_deletes);
            for mut pending in taken_deletes {
                if pending.runtime_id == runtime && !blocked {
                    deletes.push(pending);
                    continue;
                }
                for &(conn_id, conn_version) in &local {
                    if pending.notified.insert(conn_id) {
                        fires.push((conn_id, conn_version, 0));
                    }
                }
                entry.pending_deletes.push(pending);
            }
        }
        registry.retain(|_, entry| {
            !entry.connections.is_empty()
                || !entry.pending_upgrades.is_empty()
                || !entry.pending_deletes.is_empty()
        });
    }
    let mut did_work = false;
    for (conn_id, old_version, new_version) in fires {
        if let Some(object) = connection_object(conn_id, context) {
            fire_version_change_event(
                &object,
                "onversionchange",
                old_version,
                new_version,
                context,
            );
            did_work = true;
        }
    }
    for pending in upgrades {
        complete_pending_upgrade(pending, context);
        did_work = true;
    }
    for pending in deletes {
        complete_pending_delete(pending, context);
        did_work = true;
    }
    did_work
}

fn finish(task: &IdbTask, outcome: Outcome, context: &mut Context) {
    if let Some(request) = request_object(task.request, context) {
        let _ = request.set(
            JsString::from("readyState"),
            js_string_value("done"),
            false,
            context,
        );
        if outcome.success {
            let value = match outcome.result_js {
                Some(value) => value,
                None => outcome
                    .result
                    .as_ref()
                    .map(|value| {
                        if outcome.split_values
                            && let Value::Array(values) = value
                            && let Ok(array) = JsArray::new(context)
                        {
                            for entry in values {
                                let _ = array.push(clone_from_json(entry, context), context);
                            }
                            JsValue::from(array)
                        } else {
                            clone_from_json(value, context)
                        }
                    })
                    .unwrap_or(JsValue::undefined()),
            };
            let _ = request.set(JsString::from("result"), value, false, context);
            fire_handler(&request, "onsuccess", context);
        } else {
            let message = outcome
                .error
                .unwrap_or_else(|| "IndexedDB error".to_owned());
            let _ = request.set(
                JsString::from("error"),
                js_string_value(&message),
                false,
                context,
            );
            fire_handler(&request, "onerror", context);
        }
    }
    if let Some(db) = outcome.persist {
        persist_db(&db);
    }
    if let Some(tx) = task.tx {
        transaction_done(tx, context);
    }
}

fn complete_request_error(request: u64, message: &str, context: &mut Context) {
    if let Some(request) = request_object(request, context) {
        let _ = request.set(
            JsString::from("readyState"),
            js_string_value("done"),
            false,
            context,
        );
        let _ = request.set(
            JsString::from("error"),
            js_string_value(message),
            false,
            context,
        );
        fire_handler(&request, "onerror", context);
    }
}

fn request_object(id: u64, context: &mut Context) -> Option<JsObject> {
    let store = with_state(|state| state.idb_request_store.clone()).flatten()?;
    store
        .get(JsString::from(id.to_string()), context)
        .ok()
        .and_then(|value| value.as_object())
}

fn fire_tx_complete(id: u64, db: &str, dirty: bool, context: &mut Context) {
    // Transactional writes were applied in memory as their requests ran
    // but deliberately not persisted; the single commit-time write happens
    // here, before `oncomplete` runs.
    if dirty {
        persist_db(db);
    }
    let Some(store) = with_state(|state| state.idb_tx_store.clone()).flatten() else {
        return;
    };
    let Ok(transaction) = store.get(JsString::from(id.to_string()), context) else {
        return;
    };
    let Some(transaction) = transaction.as_object() else {
        return;
    };
    fire_handler(&transaction, "oncomplete", context);
}

fn transaction_done(id: u64, context: &mut Context) {
    let completion = with_state(|state| {
        let tx = state.idb_txs.get_mut(&id)?;
        tx.pending = tx.pending.saturating_sub(1);
        if tx.pending != 0 || tx.completed {
            return None;
        }
        tx.completed = true;
        tx.snapshots.clear();
        if tx.aborted {
            // Aborted transactions never complete and never persist; the
            // rollback in `js_idb_tx_abort` already restored the database.
            return None;
        }
        Some((tx.db.clone(), tx.dirty))
    })
    .flatten();
    if let Some((db, dirty)) = completion {
        fire_tx_complete(id, &db, dirty, context);
    }
}

/// Zero-request completion: the checkpoint queued at creation finds no
/// pending requests (requests queued synchronously or in microtasks before
/// the checkpoint runs have already bumped `pending`, so those transactions
/// complete through `transaction_done` instead).
fn maybe_complete_zero_request_tx(id: u64, context: &mut Context) {
    let completion = with_state(|state| {
        let tx = state.idb_txs.get_mut(&id)?;
        if tx.completed || tx.aborted || tx.pending != 0 {
            return None;
        }
        tx.completed = true;
        tx.snapshots.clear();
        Some((tx.db.clone(), tx.dirty))
    })
    .flatten();
    if let Some((db, dirty)) = completion {
        fire_tx_complete(id, &db, dirty, context);
    }
}

fn fire_tx_aborted(id: u64, context: &mut Context) {
    let should_fire = with_state(|state| {
        let Some(tx) = state.idb_txs.get_mut(&id) else {
            return false;
        };
        if tx.aborted && !tx.abort_notified {
            tx.abort_notified = true;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if !should_fire {
        return;
    }
    let Some(store) = with_state(|state| state.idb_tx_store.clone()).flatten() else {
        return;
    };
    let Ok(transaction) = store.get(JsString::from(id.to_string()), context) else {
        return;
    };
    let Some(transaction) = transaction.as_object() else {
        return;
    };
    fire_handler(&transaction, "onabort", context);
}

/// Fire an `IDBVersionChangeEvent`-style handler (`onblocked` /
/// `onversionchange`) carrying `oldVersion`/`newVersion` alongside the
/// usual `type`/`target`. A missing or non-callable handler is a no-op,
/// exactly as in [`fire_handler`]; a throwing handler is recorded in the
/// runtime errors instead of propagating.
fn fire_version_change_event(
    target: &JsObject,
    handler: &str,
    old_version: u64,
    new_version: u64,
    context: &mut Context,
) {
    let Ok(value) = target.get(JsString::from(handler), context) else {
        return;
    };
    let Some(function) = value.as_function() else {
        return;
    };
    let mut event = ObjectInitializer::new(context);
    event
        .property(
            JsString::from("type"),
            js_string_value(handler.trim_start_matches("on")),
            Attribute::all(),
        )
        .property(
            JsString::from("target"),
            JsValue::from(target.clone()),
            Attribute::all(),
        )
        .property(
            JsString::from("oldVersion"),
            JsValue::from(old_version as f64),
            Attribute::all(),
        )
        .property(
            JsString::from("newVersion"),
            JsValue::from(new_version as f64),
            Attribute::all(),
        );
    let event = event.build();
    let this = JsValue::from(target.clone());
    if let Err(error) = function.call(&this, &[JsValue::from(event)], context) {
        with_state(|state| state.errors.push(error.to_string()));
    }
}

fn fire_handler(target: &JsObject, handler: &str, context: &mut Context) {
    let Ok(value) = target.get(JsString::from(handler), context) else {
        return;
    };
    let Some(function) = value.as_function() else {
        return;
    };
    let mut event = ObjectInitializer::new(context);
    event
        .property(
            JsString::from("type"),
            js_string_value(handler.trim_start_matches("on")),
            Attribute::all(),
        )
        .property(
            JsString::from("target"),
            JsValue::from(target.clone()),
            Attribute::all(),
        );
    let event = event.build();
    let this = JsValue::from(target.clone());
    if let Err(error) = function.call(&this, &[JsValue::from(event)], context) {
        with_state(|state| state.errors.push(error.to_string()));
    }
}

// ---------------------------------------------------------------------------
// Key path extraction
// ---------------------------------------------------------------------------

/// One key-path step into a clone-encoded stored value. Plain objects are
/// traversed by key and promoted (`object`-tagged) objects by entry name;
/// every other tag (and arrays, matching the legacy `Value::get` behaviour
/// for string segments) ends the walk with no key.
fn clone_object_get<'a>(value: &'a Value, segment: &str) -> Option<&'a Value> {
    let Value::Object(map) = value else {
        return None;
    };
    match clone_tag_of(map) {
        Some((CLONE_TAG_OBJECT, _)) => {
            let entries = map.get("entries")?.as_array()?;
            entries.iter().find_map(|entry| {
                let pair = entry.as_array()?;
                if pair.first()?.as_str()? == segment {
                    pair.get(1)
                } else {
                    None
                }
            })
        }
        Some(_) => None,
        None => map.get(segment),
    }
}

/// Unwrap a clone-encoded value at a key path to an IndexedDB key. Plain
/// JSON values follow the legacy rules (`json_value_to_key`); tagged
/// primitives unwrap to their real value (`number` specials, promoted
/// arrays element-wise). Non-key types (undefined, bigint, Date, Map, …)
/// and plain objects yield no key, preserving the previous
/// autoIncrement / no-index semantics. `ref` nodes cannot be resolved from
/// a subtree alone and also yield no key.
fn clone_value_to_key(value: &Value) -> Option<Key> {
    match value {
        Value::Object(map) => {
            let (tag, _) = clone_tag_of(map)?;
            match tag {
                CLONE_TAG_NUMBER => {
                    let raw = map.get("v")?.as_str()?;
                    Some(Key::Number(match raw {
                        "NaN" => f64::NAN,
                        "Infinity" => f64::INFINITY,
                        "-Infinity" => f64::NEG_INFINITY,
                        "-0" => -0.0,
                        _ => return None,
                    }))
                }
                CLONE_TAG_ARRAY => {
                    let items = map.get("items")?.as_array()?;
                    let mut keys = Vec::with_capacity(items.len());
                    for item in items {
                        keys.push(clone_value_to_key(item)?);
                    }
                    Some(Key::Array(keys))
                }
                _ => None,
            }
        }
        other => json_value_to_key(other),
    }
}

fn value_key(value: &Value, path: &str) -> Option<Key> {
    if path.is_empty() {
        return clone_value_to_key(value);
    }
    let mut current = value;
    for segment in path.split('.') {
        current = clone_object_get(current, segment)?;
    }
    clone_value_to_key(current)
}

fn index_key(value: &Value, paths: &[String]) -> Option<Key> {
    if paths.is_empty() {
        return None;
    }
    if paths.len() == 1 {
        return value_key(value, &paths[0]);
    }
    let mut keys = Vec::with_capacity(paths.len());
    for path in paths {
        keys.push(value_key(value, path)?);
    }
    Some(Key::Array(keys))
}

// ---------------------------------------------------------------------------
// JSON conversion (shared with the rest of the runtime)
// ---------------------------------------------------------------------------

pub(crate) fn js_to_json(value: &JsValue, context: &mut Context, depth: usize) -> Option<Value> {
    if depth > 32 {
        return None;
    }
    if value.is_null_or_undefined() {
        return Some(Value::Null);
    }
    if let Some(boolean) = value.as_boolean() {
        return Some(Value::Bool(boolean));
    }
    if let Some(number) = value.as_number() {
        return serde_json::Number::from_f64(number).map(Value::Number);
    }
    if let Some(string) = value.as_string() {
        return Some(Value::String(string.to_std_string_escaped()));
    }
    let object = value.as_object()?;
    // DOM nodes and callables pull in unbounded graphs of accessors and
    // prototype properties. Serializing them can stall the runtime; callers
    // should return a primitive such as outerHTML or textContent instead.
    if object.is_callable()
        || object
            .has_own_property(JsString::from(super::NODE_ID_KEY), context)
            .unwrap_or(false)
    {
        return None;
    }
    if let Ok(array) = JsArray::from_object(object.clone()) {
        let length = array.length(context).ok()?;
        let mut values = Vec::new();
        for index in 0..length {
            let item = array.get(index, context).ok()?;
            values.push(js_to_json(&item, context, depth + 1)?);
        }
        return Some(Value::Array(values));
    }
    let keys = object.own_property_keys(context).ok()?;
    let mut map = serde_json::Map::new();
    for key in keys {
        if let boa_engine::property::PropertyKey::String(name) = key {
            let name = name.to_std_string_escaped();
            let value = object.get(JsString::from(name.clone()), context).ok()?;
            if let Some(value) = js_to_json(&value, context, depth + 1) {
                map.insert(name, value);
            }
        }
    }
    Some(Value::Object(map))
}

pub(crate) fn json_to_js(value: &Value, context: &mut Context) -> JsValue {
    match value {
        Value::Null => JsValue::null(),
        Value::Bool(value) => JsValue::from(*value),
        Value::Number(value) => JsValue::from(value.as_f64().unwrap_or(0.0)),
        Value::String(value) => js_string_value(value),
        Value::Array(values) => {
            if let Ok(array) = JsArray::new(context) {
                for value in values {
                    let _ = array.push(json_to_js(value, context), context);
                }
                JsValue::from(array)
            } else {
                JsValue::null()
            }
        }
        Value::Object(map) => {
            let entries: Vec<(String, JsValue)> = map
                .iter()
                .map(|(key, value)| (key.clone(), json_to_js(value, context)))
                .collect();
            let mut object = ObjectInitializer::new(context);
            for (key, value) in entries {
                object.property(JsString::from(key), value, Attribute::all());
            }
            JsValue::from(object.build())
        }
    }
}

// ---------------------------------------------------------------------------
// Structured-clone codec (IndexedDB stored values, `structuredClone`,
// Worker postMessage)
// ---------------------------------------------------------------------------
//
// Encoding summary (see also the module docs). Plain JSON-compatible
// values encode as themselves — `null`, booleans, finite non-`-0` numbers,
// strings, and plain objects/arrays with no shared references — so simple
// records stay byte-identical to the legacy format. Everything JSON
// cannot represent becomes a tag object (`$nexium_clone` marker):
//
// - `undefined`: `{m:"undefined"}` (object properties keep their key)
// - `number`: specials only — `{m:"number", v:"NaN"|"Infinity"|"-Infinity"|"-0"}`
// - `bigint`: `{m:"bigint", v:"<decimal>"}`
// - `date`: `{m:"date", id, v:<millis>|"NaN"}`
// - `regexp`: `{m:"regexp", id, source, flags, lastIndex}`
// - `map`: `{m:"map", id, entries:[[key, value], ...]}` (any cloneable keys)
// - `set`: `{m:"set", id, values:[...]}`
// - `arraybuffer` / `dataview`: `{m, id, data:<base64 of the viewed bytes>}`
// - `typedarray`: `{m:"typedarray", id, kind:"Uint8Array"|…, data:<base64>}`
//   (the viewed byte range; distinct views over one buffer decode as
//   independent buffers — buffer sharing between views is not preserved)
// - `error`: `{m:"error", id, name, message, stack:<string|null>, cause?}`
// - `blob`: `{m:"blob", id, data:<base64>, type, file?, name?, lastModified?}`
//   for this engine's Blob/File representation (`__nexium_bytes`)
// - shared/cyclic plain objects and arrays are *promoted* once encoded
//   more than once: `{m:"object", id, entries:[[key, value], ...]}` /
//   `{m:"array", id, items:[...]}`, and later occurrences become
//   `{m:"ref", id}`. Every tagged object carries an `id` from the
//   per-encode identity table; decoding registers each id before filling
//   children so cycles and shared references identity-preserve.
// - a plain object whose emitted shape would exactly match a tag shape
//   is escaped into the promoted `object` form, so only hand-crafted
//   format-version-1 files can collide with the marker.
//
// Functions, symbols, and DOM nodes raise a `DataCloneError` (via
// `host_error`, matching this module's other errors). The freshness
// merge needs no changes: stored values are opaque JSON compared by
// equality, tagged or not.

const CLONE_FORMAT_VERSION: u32 = 1;
const CLONE_MARKER: &str = "$nexium_clone";
const CLONE_TAG_UNDEFINED: &str = "undefined";
const CLONE_TAG_NUMBER: &str = "number";
const CLONE_TAG_BIGINT: &str = "bigint";
const CLONE_TAG_DATE: &str = "date";
const CLONE_TAG_REGEXP: &str = "regexp";
const CLONE_TAG_MAP: &str = "map";
const CLONE_TAG_SET: &str = "set";
const CLONE_TAG_ARRAY_BUFFER: &str = "arraybuffer";
const CLONE_TAG_TYPED_ARRAY: &str = "typedarray";
const CLONE_TAG_DATA_VIEW: &str = "dataview";
const CLONE_TAG_ERROR: &str = "error";
const CLONE_TAG_BLOB: &str = "blob";
const CLONE_TAG_OBJECT: &str = "object";
const CLONE_TAG_ARRAY: &str = "array";
const CLONE_TAG_REF: &str = "ref";
const CLONE_MAX_DEPTH: usize = 512;
const CLONE_TYPED_ARRAY_KINDS: [&str; 11] = [
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "BigInt64Array",
    "BigUint64Array",
    "Float32Array",
    "Float64Array",
];
const CLONE_ERROR_CTORS: [&str; 7] = [
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "EvalError",
    "URIError",
];

fn clone_data_error(message: &str) -> boa_engine::JsError {
    host_error(format!("DataCloneError: {message}"))
}

fn clone_keys_subset(map: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    map.keys()
        .all(|key| allowed.iter().any(|candidate| *candidate == key.as_str()))
}

fn clone_id_of(map: &serde_json::Map<String, Value>) -> Option<usize> {
    map.get("id")?.as_u64().map(|id| id as usize)
}

/// If `map` exactly matches a clone-tag shape, returns its tag. This is
/// the single source of truth shared by decoding, encode-time escaping,
/// legacy-file escaping, and key-path unwrapping.
fn clone_tag_of(
    map: &serde_json::Map<String, Value>,
) -> Option<(&'static str, &serde_json::Map<String, Value>)> {
    let marker = map.get(CLONE_MARKER)?.as_str()?;
    let exact = |keys: &[&str]| -> bool { map.len() == keys.len() && clone_keys_subset(map, keys) };
    let id_ok = || map.get("id").is_none_or(|id| id.as_u64().is_some());
    let tag = match marker {
        CLONE_TAG_UNDEFINED if exact(&[CLONE_MARKER]) => CLONE_TAG_UNDEFINED,
        CLONE_TAG_NUMBER if exact(&[CLONE_MARKER, "v"]) => {
            match map.get("v").and_then(Value::as_str) {
                Some("NaN" | "Infinity" | "-Infinity" | "-0") => CLONE_TAG_NUMBER,
                _ => return None,
            }
        }
        CLONE_TAG_BIGINT if exact(&[CLONE_MARKER, "v"]) => {
            match map.get("v").and_then(Value::as_str) {
                Some(raw) if !raw.is_empty() && JsBigInt::from_string(raw).is_some() => {
                    CLONE_TAG_BIGINT
                }
                _ => return None,
            }
        }
        CLONE_TAG_DATE
            if clone_keys_subset(map, &[CLONE_MARKER, "v", "id"])
                && map.contains_key("v")
                && id_ok()
                && match map.get("v") {
                    Some(Value::Number(_)) => true,
                    Some(Value::String(raw)) => raw == "NaN",
                    _ => false,
                } =>
        {
            CLONE_TAG_DATE
        }
        CLONE_TAG_REGEXP
            if clone_keys_subset(map, &[CLONE_MARKER, "source", "flags", "id", "lastIndex"])
                && map.get("source").is_some_and(Value::is_string)
                && map.get("flags").is_some_and(Value::is_string)
                && id_ok() =>
        {
            CLONE_TAG_REGEXP
        }
        CLONE_TAG_MAP
            if clone_keys_subset(map, &[CLONE_MARKER, "entries", "id"])
                && id_ok()
                && map
                    .get("entries")
                    .and_then(Value::as_array)
                    .is_some_and(|entries| {
                        entries
                            .iter()
                            .all(|entry| entry.as_array().is_some_and(|pair| pair.len() == 2))
                    }) =>
        {
            CLONE_TAG_MAP
        }
        CLONE_TAG_SET
            if clone_keys_subset(map, &[CLONE_MARKER, "values", "id"])
                && id_ok()
                && map.get("values").is_some_and(Value::is_array) =>
        {
            CLONE_TAG_SET
        }
        CLONE_TAG_ARRAY_BUFFER
            if clone_keys_subset(map, &[CLONE_MARKER, "data", "id"])
                && map.get("data").is_some_and(Value::is_string)
                && id_ok() =>
        {
            CLONE_TAG_ARRAY_BUFFER
        }
        CLONE_TAG_TYPED_ARRAY
            if clone_keys_subset(map, &[CLONE_MARKER, "kind", "data", "id"])
                && map.get("data").is_some_and(Value::is_string)
                && map
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| CLONE_TYPED_ARRAY_KINDS.contains(&kind))
                && id_ok() =>
        {
            CLONE_TAG_TYPED_ARRAY
        }
        CLONE_TAG_DATA_VIEW
            if clone_keys_subset(map, &[CLONE_MARKER, "data", "id"])
                && map.get("data").is_some_and(Value::is_string)
                && id_ok() =>
        {
            CLONE_TAG_DATA_VIEW
        }
        CLONE_TAG_ERROR
            if clone_keys_subset(
                map,
                &[CLONE_MARKER, "name", "message", "id", "stack", "cause"],
            ) && map.get("name").is_some_and(Value::is_string)
                && map.get("message").is_some_and(Value::is_string)
                && map
                    .get("stack")
                    .is_none_or(|stack| stack.is_string() || stack.is_null())
                && id_ok() =>
        {
            CLONE_TAG_ERROR
        }
        CLONE_TAG_BLOB
            if clone_keys_subset(
                map,
                &[
                    CLONE_MARKER,
                    "data",
                    "type",
                    "id",
                    "name",
                    "lastModified",
                    "file",
                ],
            ) && map.get("data").is_some_and(Value::is_string)
                && map.get("type").is_some_and(Value::is_string)
                && map.get("name").is_none_or(Value::is_string)
                && map.get("lastModified").is_none_or(Value::is_number)
                && map.get("file").is_none_or(Value::is_boolean)
                && id_ok() =>
        {
            CLONE_TAG_BLOB
        }
        CLONE_TAG_OBJECT
            if exact(&[CLONE_MARKER, "id", "entries"])
                && map.get("id").is_some_and(|id| id.as_u64().is_some())
                && map
                    .get("entries")
                    .and_then(Value::as_array)
                    .is_some_and(|entries| {
                        entries.iter().all(|entry| {
                            entry.as_array().is_some_and(|pair| {
                                pair.len() == 2 && pair.first().is_some_and(Value::is_string)
                            })
                        })
                    }) =>
        {
            CLONE_TAG_OBJECT
        }
        CLONE_TAG_ARRAY
            if exact(&[CLONE_MARKER, "id", "items"])
                && map.get("id").is_some_and(|id| id.as_u64().is_some())
                && map.get("items").is_some_and(Value::is_array) =>
        {
            CLONE_TAG_ARRAY
        }
        CLONE_TAG_REF
            if exact(&[CLONE_MARKER, "id"])
                && map.get("id").is_some_and(|id| id.as_u64().is_some()) =>
        {
            CLONE_TAG_REF
        }
        _ => return None,
    };
    Some((tag, map))
}

/// Escape a legacy (format-version 0) plain-JSON value for the clone
/// codec: structurally unchanged except that any object exactly matching
/// a tag shape is wrapped in promoted-object form, so it still decodes
/// as the plain object it was stored as.
fn escape_legacy_clone_value(value: &Value, next_id: &mut usize) -> Value {
    match value {
        Value::Object(map) => {
            let mut plain = serde_json::Map::new();
            for (key, entry) in map {
                plain.insert(key.clone(), escape_legacy_clone_value(entry, next_id));
            }
            let plain = Value::Object(plain);
            let Some(map) = plain.as_object() else {
                return plain;
            };
            if clone_tag_of(map).is_none() {
                return plain;
            }
            let entries: Vec<Value> = map
                .iter()
                .map(|(key, entry)| Value::Array(vec![Value::String(key.clone()), entry.clone()]))
                .collect();
            let id = *next_id;
            *next_id += 1;
            let mut wrapped = serde_json::Map::new();
            wrapped.insert(
                CLONE_MARKER.to_owned(),
                Value::String(CLONE_TAG_OBJECT.to_owned()),
            );
            wrapped.insert("id".to_owned(), Value::from(id as u64));
            wrapped.insert("entries".to_owned(), Value::Array(entries));
            Value::Object(wrapped)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| escape_legacy_clone_value(item, next_id))
                .collect(),
        ),
        other => other.clone(),
    }
}

enum CloneNode {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    BigInt(String),
    Undefined,
    Ref(usize),
    Object {
        id: usize,
        entries: Vec<(String, CloneNode)>,
    },
    Array {
        id: usize,
        items: Vec<CloneNode>,
    },
    Date {
        id: usize,
        time: f64,
    },
    RegExp {
        id: usize,
        source: String,
        flags: String,
        last_index: f64,
    },
    Map {
        id: usize,
        entries: Vec<(CloneNode, CloneNode)>,
    },
    Set {
        id: usize,
        values: Vec<CloneNode>,
    },
    ArrayBuffer {
        id: usize,
        bytes: Vec<u8>,
    },
    TypedArray {
        id: usize,
        kind: String,
        bytes: Vec<u8>,
    },
    DataView {
        id: usize,
        bytes: Vec<u8>,
    },
    Error {
        id: usize,
        name: String,
        message: String,
        stack: Option<String>,
        cause: Option<Box<CloneNode>>,
    },
    Blob {
        id: usize,
        bytes: Vec<u8>,
        content_type: String,
        is_file: bool,
        name: Option<String>,
        last_modified: Option<f64>,
    },
}

struct CloneEncodeState {
    ids: HashMap<JsObject, usize>,
    counts: Vec<usize>,
}

impl CloneEncodeState {
    fn register(&mut self, object: &JsObject) -> usize {
        let id = self.counts.len();
        self.ids.insert(object.clone(), id);
        self.counts.push(1);
        id
    }
}

fn clone_string_prop(object: &JsObject, name: &str, context: &mut Context) -> Option<String> {
    object
        .get(JsString::from(name), context)
        .ok()?
        .as_string()
        .map(|value| value.to_std_string_escaped())
}

fn clone_view_bytes(
    object: &JsObject,
    context: &mut Context,
    offset: usize,
    length: usize,
) -> Option<Vec<u8>> {
    let buffer_value = object.get(JsString::from("buffer"), context).ok()?;
    let buffer = JsArrayBuffer::from_object(buffer_value.as_object()?).ok()?;
    let all = buffer.to_vec()?;
    let end = offset.checked_add(length)?;
    all.get(offset..end).map(<[u8]>::to_vec)
}

/// This engine's Blob/File payload (`__nexium_bytes`, mirroring
/// `webapi.rs`): `(bytes, content_type, is_file, name, last_modified)`.
fn clone_blob_parts(
    object: &JsObject,
    context: &mut Context,
) -> Option<(Vec<u8>, String, bool, Option<String>, Option<f64>)> {
    let hidden = object.get(JsString::from("__nexium_bytes"), context).ok()?;
    if hidden.is_undefined() {
        return None;
    }
    if !object
        .has_own_property(JsString::from("size"), context)
        .ok()?
        || !object
            .has_own_property(JsString::from("type"), context)
            .ok()?
    {
        return None;
    }
    let hidden_object = hidden.as_object()?;
    let length = hidden_object
        .get(JsString::from("length"), context)
        .ok()?
        .as_number()? as usize;
    let mut bytes = Vec::with_capacity(length);
    for index in 0..length {
        let byte = hidden_object.get(index, context).ok()?.as_number()? as u8;
        bytes.push(byte);
    }
    let content_type = clone_string_prop(object, "type", context)?;
    let is_file = object
        .has_own_property(JsString::from("name"), context)
        .ok()?
        && object
            .has_own_property(JsString::from("lastModified"), context)
            .ok()?;
    let name = is_file
        .then(|| clone_string_prop(object, "name", context))
        .flatten();
    let last_modified = if is_file {
        object
            .get(JsString::from("lastModified"), context)
            .ok()
            .and_then(|value| value.as_number())
    } else {
        None
    };
    Some((bytes, content_type, is_file, name, last_modified))
}

fn clone_is_error_instance(object: &JsObject, context: &mut Context) -> bool {
    let Some(error_prototype) = context
        .global_object()
        .get(JsString::from("Error"), context)
        .ok()
        .and_then(|value| value.as_object())
        .and_then(|ctor| ctor.get(JsString::from("prototype"), context).ok())
        .and_then(|value| value.as_object())
    else {
        return false;
    };
    let mut current = object.prototype();
    let mut hops = 0usize;
    while let Some(prototype) = current {
        if JsObject::equals(&prototype, &error_prototype) {
            return true;
        }
        current = prototype.prototype();
        hops += 1;
        if hops > 64 {
            return false;
        }
    }
    false
}

fn clone_encode(
    value: &JsValue,
    context: &mut Context,
    state: &mut CloneEncodeState,
    depth: usize,
) -> JsResult<CloneNode> {
    if depth > CLONE_MAX_DEPTH {
        return Err(clone_data_error("value is nested too deeply"));
    }
    if value.is_undefined() {
        return Ok(CloneNode::Undefined);
    }
    if value.is_null() {
        return Ok(CloneNode::Null);
    }
    if let Some(boolean) = value.as_boolean() {
        return Ok(CloneNode::Bool(boolean));
    }
    if let Some(number) = value.as_number() {
        return Ok(CloneNode::Number(number));
    }
    if let Some(string) = value.as_string() {
        return Ok(CloneNode::String(string.to_std_string_escaped()));
    }
    if value.is_symbol() {
        return Err(clone_data_error("symbol values are not cloneable"));
    }
    if let Some(bigint) = value.as_bigint() {
        return Ok(CloneNode::BigInt(bigint.to_string_radix(10)));
    }
    let Some(object) = value.as_object() else {
        return Err(clone_data_error("value is not cloneable"));
    };
    if object.is_callable() {
        return Err(clone_data_error("function values are not cloneable"));
    }
    if object
        .has_own_property(JsString::from(super::NODE_ID_KEY), context)
        .unwrap_or(false)
    {
        return Err(clone_data_error("DOM nodes are not cloneable"));
    }
    if let Some(&id) = state.ids.get(&object) {
        state.counts[id] += 1;
        return Ok(CloneNode::Ref(id));
    }
    let id = state.register(&object);
    if let Ok(array) = JsArray::from_object(object.clone()) {
        let length = array.length(context)?;
        let mut items = Vec::with_capacity(length as usize);
        for index in 0..length {
            let item = array.get(index, context)?;
            items.push(clone_encode(&item, context, state, depth + 1)?);
        }
        return Ok(CloneNode::Array { id, items });
    }
    if let Ok(date) = JsDate::from_object(object.clone()) {
        let time = date.get_time(context)?.as_number().unwrap_or(f64::NAN);
        return Ok(CloneNode::Date { id, time });
    }
    if let Ok(regexp) = JsRegExp::from_object(object.clone()) {
        let source = regexp.source(context).unwrap_or_default();
        let flags = regexp.flags(context).unwrap_or_default();
        let last_index = object
            .get(JsString::from("lastIndex"), context)
            .ok()
            .and_then(|value| value.as_number())
            .unwrap_or(0.0);
        return Ok(CloneNode::RegExp {
            id,
            source,
            flags,
            last_index,
        });
    }
    if let Ok(buffer) = JsArrayBuffer::from_object(object.clone()) {
        let Some(bytes) = buffer.to_vec() else {
            return Err(clone_data_error("ArrayBuffer is detached"));
        };
        return Ok(CloneNode::ArrayBuffer { id, bytes });
    }
    if let Ok(array) = JsTypedArray::from_object(object.clone()) {
        let kind = array
            .to_string_tag(context)
            .ok()
            .and_then(|value| value.as_string())
            .map(|value| value.to_std_string_escaped())
            .unwrap_or_else(|| "Uint8Array".to_owned());
        let offset = array.byte_offset(context).unwrap_or(0);
        let length = array.byte_length(context).unwrap_or(0);
        let Some(bytes) = clone_view_bytes(&object, context, offset, length) else {
            return Err(clone_data_error("typed array buffer is not cloneable"));
        };
        return Ok(CloneNode::TypedArray { id, kind, bytes });
    }
    if let Ok(view) = JsDataView::from_object(object.clone()) {
        let offset = view.byte_offset(context).unwrap_or(0) as usize;
        let length = view.byte_length(context).unwrap_or(0) as usize;
        let Some(bytes) = clone_view_bytes(&object, context, offset, length) else {
            return Err(clone_data_error("DataView buffer is not cloneable"));
        };
        return Ok(CloneNode::DataView { id, bytes });
    }
    if let Ok(map) = JsMap::from_object(object.clone()) {
        let mut pairs: Vec<(JsValue, JsValue)> = Vec::new();
        map.for_each_native(|key, entry| {
            pairs.push((key, entry));
            Ok(())
        })?;
        let mut entries = Vec::with_capacity(pairs.len());
        for (key, entry) in pairs {
            entries.push((
                clone_encode(&key, context, state, depth + 1)?,
                clone_encode(&entry, context, state, depth + 1)?,
            ));
        }
        return Ok(CloneNode::Map { id, entries });
    }
    if let Ok(set) = JsSet::from_object(object.clone()) {
        let mut values: Vec<JsValue> = Vec::new();
        set.for_each_native(|entry| {
            values.push(entry);
            Ok(())
        })?;
        let mut encoded = Vec::with_capacity(values.len());
        for entry in values {
            encoded.push(clone_encode(&entry, context, state, depth + 1)?);
        }
        return Ok(CloneNode::Set {
            id,
            values: encoded,
        });
    }
    if let Some((bytes, content_type, is_file, name, last_modified)) =
        clone_blob_parts(&object, context)
    {
        return Ok(CloneNode::Blob {
            id,
            bytes,
            content_type,
            is_file,
            name,
            last_modified,
        });
    }
    if clone_is_error_instance(&object, context) {
        let name =
            clone_string_prop(&object, "name", context).unwrap_or_else(|| "Error".to_owned());
        let message = clone_string_prop(&object, "message", context).unwrap_or_default();
        let stack = clone_string_prop(&object, "stack", context);
        let cause = if object
            .has_own_property(JsString::from("cause"), context)
            .unwrap_or(false)
        {
            let raw = object.get(JsString::from("cause"), context)?;
            Some(Box::new(clone_encode(&raw, context, state, depth + 1)?))
        } else {
            None
        };
        return Ok(CloneNode::Error {
            id,
            name,
            message,
            stack,
            cause,
        });
    }
    let keys = object.own_property_keys(context)?;
    let mut entries = Vec::new();
    for key in keys {
        if let boa_engine::property::PropertyKey::String(name) = key {
            let name = name.to_std_string_escaped();
            let entry = object.get(JsString::from(name.clone()), context)?;
            entries.push((name, clone_encode(&entry, context, state, depth + 1)?));
        }
    }
    Ok(CloneNode::Object { id, entries })
}

fn clone_tagged_value(pairs: Vec<(&str, Value)>) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in pairs {
        map.insert(key.to_owned(), value);
    }
    Value::Object(map)
}

fn clone_id_value(id: usize) -> Value {
    Value::from(id as u64)
}

fn clone_number_value(number: f64) -> Value {
    serde_json::Number::from_f64(number)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn clone_special_number(raw: &str) -> Value {
    clone_tagged_value(vec![
        (CLONE_MARKER, Value::String(CLONE_TAG_NUMBER.to_owned())),
        ("v", Value::String(raw.to_owned())),
    ])
}

fn clone_base64(bytes: &[u8]) -> Value {
    Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn clone_node_to_json(node: &CloneNode, counts: &[usize]) -> Value {
    let shared = |id: usize| counts.get(id).copied().unwrap_or(1) > 1;
    match node {
        CloneNode::Null => Value::Null,
        CloneNode::Bool(value) => Value::Bool(*value),
        CloneNode::Number(number) => {
            if number.is_nan() {
                clone_special_number("NaN")
            } else if *number == f64::INFINITY {
                clone_special_number("Infinity")
            } else if *number == f64::NEG_INFINITY {
                clone_special_number("-Infinity")
            } else if *number == 0.0 && number.is_sign_negative() {
                clone_special_number("-0")
            } else {
                clone_number_value(*number)
            }
        }
        CloneNode::String(value) => Value::String(value.clone()),
        CloneNode::BigInt(value) => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_BIGINT.to_owned())),
            ("v", Value::String(value.clone())),
        ]),
        CloneNode::Undefined => clone_tagged_value(vec![(
            CLONE_MARKER,
            Value::String(CLONE_TAG_UNDEFINED.to_owned()),
        )]),
        CloneNode::Ref(id) => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_REF.to_owned())),
            ("id", clone_id_value(*id)),
        ]),
        CloneNode::Object { id, entries } => {
            let encoded: Vec<Value> = entries
                .iter()
                .map(|(key, entry)| {
                    Value::Array(vec![
                        Value::String(key.clone()),
                        clone_node_to_json(entry, counts),
                    ])
                })
                .collect();
            if shared(*id) {
                return clone_tagged_value(vec![
                    (CLONE_MARKER, Value::String(CLONE_TAG_OBJECT.to_owned())),
                    ("id", clone_id_value(*id)),
                    ("entries", Value::Array(encoded)),
                ]);
            }
            let mut map = serde_json::Map::new();
            for (key, entry) in entries {
                map.insert(key.clone(), clone_node_to_json(entry, counts));
            }
            let plain = Value::Object(map);
            // Escape a plain object that exactly matches a tag shape so it
            // can never be misread as a tag on decode.
            if clone_tag_of(plain.as_object().expect("plain object")).is_some() {
                clone_tagged_value(vec![
                    (CLONE_MARKER, Value::String(CLONE_TAG_OBJECT.to_owned())),
                    ("id", clone_id_value(*id)),
                    ("entries", Value::Array(encoded)),
                ])
            } else {
                plain
            }
        }
        CloneNode::Array { id, items } => {
            let encoded: Vec<Value> = items
                .iter()
                .map(|item| clone_node_to_json(item, counts))
                .collect();
            if shared(*id) {
                clone_tagged_value(vec![
                    (CLONE_MARKER, Value::String(CLONE_TAG_ARRAY.to_owned())),
                    ("id", clone_id_value(*id)),
                    ("items", Value::Array(encoded)),
                ])
            } else {
                Value::Array(encoded)
            }
        }
        CloneNode::Date { id, time } => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_DATE.to_owned())),
            ("id", clone_id_value(*id)),
            (
                "v",
                if time.is_nan() {
                    Value::String("NaN".to_owned())
                } else {
                    clone_number_value(*time)
                },
            ),
        ]),
        CloneNode::RegExp {
            id,
            source,
            flags,
            last_index,
        } => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_REGEXP.to_owned())),
            ("id", clone_id_value(*id)),
            ("source", Value::String(source.clone())),
            ("flags", Value::String(flags.clone())),
            ("lastIndex", clone_number_value(*last_index)),
        ]),
        CloneNode::Map { id, entries } => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_MAP.to_owned())),
            ("id", clone_id_value(*id)),
            (
                "entries",
                Value::Array(
                    entries
                        .iter()
                        .map(|(key, entry)| {
                            Value::Array(vec![
                                clone_node_to_json(key, counts),
                                clone_node_to_json(entry, counts),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]),
        CloneNode::Set { id, values } => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_SET.to_owned())),
            ("id", clone_id_value(*id)),
            (
                "values",
                Value::Array(
                    values
                        .iter()
                        .map(|entry| clone_node_to_json(entry, counts))
                        .collect(),
                ),
            ),
        ]),
        CloneNode::ArrayBuffer { id, bytes } => clone_tagged_value(vec![
            (
                CLONE_MARKER,
                Value::String(CLONE_TAG_ARRAY_BUFFER.to_owned()),
            ),
            ("id", clone_id_value(*id)),
            ("data", clone_base64(bytes)),
        ]),
        CloneNode::TypedArray { id, kind, bytes } => clone_tagged_value(vec![
            (
                CLONE_MARKER,
                Value::String(CLONE_TAG_TYPED_ARRAY.to_owned()),
            ),
            ("id", clone_id_value(*id)),
            ("kind", Value::String(kind.clone())),
            ("data", clone_base64(bytes)),
        ]),
        CloneNode::DataView { id, bytes } => clone_tagged_value(vec![
            (CLONE_MARKER, Value::String(CLONE_TAG_DATA_VIEW.to_owned())),
            ("id", clone_id_value(*id)),
            ("data", clone_base64(bytes)),
        ]),
        CloneNode::Error {
            id,
            name,
            message,
            stack,
            cause,
        } => {
            let mut pairs = vec![
                (CLONE_MARKER, Value::String(CLONE_TAG_ERROR.to_owned())),
                ("id", clone_id_value(*id)),
                ("name", Value::String(name.clone())),
                ("message", Value::String(message.clone())),
                (
                    "stack",
                    stack
                        .as_ref()
                        .map(|value| Value::String(value.clone()))
                        .unwrap_or(Value::Null),
                ),
            ];
            if let Some(cause) = cause {
                pairs.push(("cause", clone_node_to_json(cause, counts)));
            }
            clone_tagged_value(pairs)
        }
        CloneNode::Blob {
            id,
            bytes,
            content_type,
            is_file,
            name,
            last_modified,
        } => {
            let mut pairs = vec![
                (CLONE_MARKER, Value::String(CLONE_TAG_BLOB.to_owned())),
                ("id", clone_id_value(*id)),
                ("data", clone_base64(bytes)),
                ("type", Value::String(content_type.clone())),
            ];
            if *is_file {
                pairs.push(("file", Value::Bool(true)));
                if let Some(name) = name {
                    pairs.push(("name", Value::String(name.clone())));
                }
                if let Some(last_modified) = last_modified {
                    pairs.push(("lastModified", clone_number_value(*last_modified)));
                }
            }
            clone_tagged_value(pairs)
        }
    }
}

/// Encode a JS value with the structured-clone codec. Used for IndexedDB
/// stored values, the `structuredClone` global, and Worker postMessage
/// payloads. `js_to_json` (plain conversion for `evaluate` results) is
/// unchanged and separate.
pub(crate) fn clone_to_json(value: &JsValue, context: &mut Context) -> JsResult<Value> {
    let mut state = CloneEncodeState {
        ids: HashMap::new(),
        counts: Vec::new(),
    };
    let node = clone_encode(value, context, &mut state, 0)?;
    Ok(clone_node_to_json(&node, &state.counts))
}

fn clone_register(
    ids: &mut HashMap<usize, JsValue>,
    map: &serde_json::Map<String, Value>,
    value: JsValue,
) {
    if let Some(id) = clone_id_of(map) {
        ids.insert(id, value);
    }
}

fn clone_construct_global(context: &mut Context, name: &str, args: &[JsValue]) -> Option<JsValue> {
    let ctor = context
        .global_object()
        .get(JsString::from(name), context)
        .ok()?;
    let ctor = ctor.as_object()?;
    ctor.construct(args, None, context).ok().map(JsValue::from)
}

fn clone_decode_base64(map: &serde_json::Map<String, Value>) -> Vec<u8> {
    map.get("data")
        .and_then(Value::as_str)
        .and_then(|raw| base64::engine::general_purpose::STANDARD.decode(raw).ok())
        .unwrap_or_default()
}

fn clone_array_buffer(bytes: Vec<u8>, context: &mut Context) -> Option<JsArrayBuffer> {
    JsArrayBuffer::from_byte_block(AlignedVec::from_iter(0, bytes), context).ok()
}

fn clone_construct_blob(
    context: &mut Context,
    bytes: &[u8],
    content_type: &str,
    is_file: bool,
    name: Option<&str>,
    last_modified: Option<f64>,
) -> Option<JsValue> {
    use boa_engine::object::builtins::JsUint8Array;
    let uint8 = JsUint8Array::from_iter(bytes.iter().copied(), context).ok()?;
    let bits = JsArray::new(context).ok()?;
    bits.push(JsValue::from(uint8), context).ok()?;
    let mut options = ObjectInitializer::new(context);
    options.property(
        JsString::from("type"),
        js_string_value(content_type),
        Attribute::all(),
    );
    if let Some(last_modified) = last_modified {
        options.property(
            JsString::from("lastModified"),
            JsValue::from(last_modified),
            Attribute::all(),
        );
    }
    let options = JsValue::from(options.build());
    if is_file {
        clone_construct_global(
            context,
            "File",
            &[
                JsValue::from(bits),
                js_string_value(name.unwrap_or_default()),
                options,
            ],
        )
    } else {
        clone_construct_global(context, "Blob", &[JsValue::from(bits), options])
    }
}

fn clone_make_error(map: &serde_json::Map<String, Value>, context: &mut Context) -> JsValue {
    let name = map.get("name").and_then(Value::as_str).unwrap_or("Error");
    let message = map
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ctor = if CLONE_ERROR_CTORS.contains(&name) {
        name
    } else {
        "Error"
    };
    clone_construct_global(context, ctor, &[js_string_value(message)]).unwrap_or_else(|| {
        let mut object = ObjectInitializer::new(context);
        object
            .property(
                JsString::from("name"),
                js_string_value(name),
                Attribute::all(),
            )
            .property(
                JsString::from("message"),
                js_string_value(message),
                Attribute::all(),
            );
        JsValue::from(object.build())
    })
}

fn clone_make_blob(map: &serde_json::Map<String, Value>, context: &mut Context) -> JsValue {
    let bytes = clone_decode_base64(map);
    let content_type = map.get("type").and_then(Value::as_str).unwrap_or_default();
    let is_file = map.get("file").and_then(Value::as_bool).unwrap_or(false);
    let name = map.get("name").and_then(Value::as_str);
    let last_modified = map.get("lastModified").and_then(Value::as_f64);
    clone_construct_blob(context, &bytes, content_type, is_file, name, last_modified)
        .unwrap_or_else(|| {
            // Fallback matching this engine's Blob shape when no Blob/File
            // constructor is installed (e.g. workers).
            let byte_array = JsArray::new(context);
            if let Ok(byte_array) = &byte_array {
                for byte in &bytes {
                    let _ = byte_array.push(JsValue::from(*byte as f64), context);
                }
            }
            let mut object = ObjectInitializer::new(context);
            if let Ok(byte_array) = byte_array {
                object.property(
                    JsString::from("__nexium_bytes"),
                    JsValue::from(byte_array),
                    Attribute::empty(),
                );
            }
            object
                .property(
                    JsString::from("size"),
                    JsValue::from(bytes.len() as f64),
                    Attribute::all(),
                )
                .property(
                    JsString::from("type"),
                    js_string_value(content_type),
                    Attribute::all(),
                );
            if is_file {
                object
                    .property(
                        JsString::from("name"),
                        js_string_value(name.unwrap_or_default()),
                        Attribute::all(),
                    )
                    .property(
                        JsString::from("lastModified"),
                        JsValue::from(last_modified.unwrap_or(0.0)),
                        Attribute::all(),
                    );
            }
            JsValue::from(object.build())
        })
}

/// Create the (possibly empty) JS shell for a tagged node, without filling
/// any children. Used both to pre-register every id in a tree before
/// decoding and as the creation fallback inside `clone_decode`.
fn clone_make_shell(
    tag: &str,
    map: &serde_json::Map<String, Value>,
    context: &mut Context,
) -> Option<JsValue> {
    match tag {
        CLONE_TAG_OBJECT => Some(JsValue::from(ObjectInitializer::new(context).build())),
        CLONE_TAG_ARRAY => JsArray::new(context)
            .ok()
            .map(|array| JsValue::from(array.clone())),
        CLONE_TAG_MAP => Some(JsValue::from(JsMap::new(context))),
        CLONE_TAG_SET => Some(JsValue::from(JsSet::new(context))),
        CLONE_TAG_DATE => {
            let time = match map.get("v") {
                Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
                _ => f64::NAN,
            };
            let date = JsDate::new(context);
            let _ = date.set_time(time, context);
            Some(JsValue::from(date))
        }
        CLONE_TAG_REGEXP => {
            let source = map
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let flags = map.get("flags").and_then(Value::as_str).unwrap_or_default();
            JsRegExp::new(js_string_value(source), js_string_value(flags), context)
                .ok()
                .map(|regexp| {
                    if let Some(last_index) = map.get("lastIndex").and_then(Value::as_f64) {
                        let _ = regexp.set(
                            JsString::from("lastIndex"),
                            JsValue::from(last_index),
                            false,
                            context,
                        );
                    }
                    JsValue::from(regexp)
                })
        }
        CLONE_TAG_ARRAY_BUFFER => {
            clone_array_buffer(clone_decode_base64(map), context).map(JsValue::from)
        }
        CLONE_TAG_TYPED_ARRAY => {
            let kind = map
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("Uint8Array");
            clone_array_buffer(clone_decode_base64(map), context)
                .and_then(|buffer| clone_construct_global(context, kind, &[JsValue::from(buffer)]))
        }
        CLONE_TAG_DATA_VIEW => clone_array_buffer(clone_decode_base64(map), context)
            .and_then(|buffer| JsDataView::from_js_array_buffer(buffer, None, None, context).ok())
            .map(JsValue::from),
        CLONE_TAG_ERROR => Some(clone_make_error(map, context)),
        CLONE_TAG_BLOB => Some(clone_make_blob(map, context)),
        _ => None,
    }
}

fn clone_shell(
    ids: &HashMap<usize, JsValue>,
    map: &serde_json::Map<String, Value>,
) -> Option<JsValue> {
    clone_id_of(map).and_then(|id| ids.get(&id).cloned())
}

/// Pre-register a shell for every id'd tag in the tree. Plain-object maps
/// are BTreeMaps, so their keys decode in alphabetical order rather than
/// encode order — a `ref` can be reached before its definition. Creating
/// shells up front (exactly one definition per id per encode root) makes
/// every ref resolve regardless of traversal order; `clone_decode` then
/// fills the shells in place.
fn clone_preregister(
    value: &Value,
    context: &mut Context,
    ids: &mut HashMap<usize, JsValue>,
    depth: usize,
) {
    if depth > CLONE_MAX_DEPTH {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                clone_preregister(item, context, ids, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some((tag, _)) = clone_tag_of(map)
                && let Some(id) = clone_id_of(map)
                && !ids.contains_key(&id)
                && let Some(shell) = clone_make_shell(tag, map, context)
            {
                ids.insert(id, shell);
            }
            for entry in map.values() {
                clone_preregister(entry, context, ids, depth + 1);
            }
        }
        _ => {}
    }
}

fn clone_decode(
    value: &Value,
    context: &mut Context,
    ids: &mut HashMap<usize, JsValue>,
    depth: usize,
) -> JsValue {
    if depth > CLONE_MAX_DEPTH {
        return JsValue::null();
    }
    match value {
        Value::Null => JsValue::null(),
        Value::Bool(value) => JsValue::from(*value),
        Value::Number(value) => JsValue::from(value.as_f64().unwrap_or(0.0)),
        Value::String(value) => js_string_value(value),
        Value::Array(values) => {
            if let Ok(array) = JsArray::new(context) {
                for entry in values {
                    let _ = array.push(clone_decode(entry, context, ids, depth + 1), context);
                }
                JsValue::from(array)
            } else {
                JsValue::null()
            }
        }
        Value::Object(map) => {
            let Some((tag, _)) = clone_tag_of(map) else {
                let entries: Vec<(String, JsValue)> = map
                    .iter()
                    .map(|(key, entry)| (key.clone(), clone_decode(entry, context, ids, depth + 1)))
                    .collect();
                let mut object = ObjectInitializer::new(context);
                for (key, entry) in entries {
                    object.property(JsString::from(key), entry, Attribute::all());
                }
                return JsValue::from(object.build());
            };
            match tag {
                CLONE_TAG_UNDEFINED => JsValue::undefined(),
                CLONE_TAG_NUMBER => match map.get("v").and_then(Value::as_str) {
                    Some("NaN") => JsValue::from(f64::NAN),
                    Some("Infinity") => JsValue::from(f64::INFINITY),
                    Some("-Infinity") => JsValue::from(f64::NEG_INFINITY),
                    Some("-0") => JsValue::from(-0.0),
                    _ => JsValue::null(),
                },
                CLONE_TAG_BIGINT => map
                    .get("v")
                    .and_then(Value::as_str)
                    .and_then(JsBigInt::from_string)
                    .map(JsValue::from)
                    .unwrap_or(JsValue::null()),
                CLONE_TAG_REF => clone_id_of(map)
                    .and_then(|id| ids.get(&id).cloned())
                    .unwrap_or(JsValue::null()),
                CLONE_TAG_DATE => {
                    if let Some(shell) = clone_shell(ids, map) {
                        return shell;
                    }
                    let time = match map.get("v") {
                        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
                        _ => f64::NAN,
                    };
                    let date = JsDate::new(context);
                    let _ = date.set_time(time, context);
                    let decoded = JsValue::from(date);
                    clone_register(ids, map, decoded.clone());
                    decoded
                }
                CLONE_TAG_REGEXP => {
                    if let Some(shell) = clone_shell(ids, map) {
                        return shell;
                    }
                    let source = map
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let flags = map.get("flags").and_then(Value::as_str).unwrap_or_default();
                    match JsRegExp::new(js_string_value(source), js_string_value(flags), context) {
                        Ok(regexp) => {
                            if let Some(last_index) = map.get("lastIndex").and_then(Value::as_f64) {
                                let _ = regexp.set(
                                    JsString::from("lastIndex"),
                                    JsValue::from(last_index),
                                    false,
                                    context,
                                );
                            }
                            let decoded = JsValue::from(regexp);
                            clone_register(ids, map, decoded.clone());
                            decoded
                        }
                        Err(_) => JsValue::null(),
                    }
                }
                CLONE_TAG_MAP => {
                    let map_object = clone_shell(ids, map)
                        .and_then(|value| value.as_object())
                        .and_then(|object| JsMap::from_object(object).ok())
                        .unwrap_or_else(|| JsMap::new(context));
                    let decoded = JsValue::from(map_object.clone());
                    clone_register(ids, map, decoded.clone());
                    if let Some(entries) = map.get("entries").and_then(Value::as_array) {
                        for entry in entries {
                            let Some(pair) = entry.as_array() else {
                                continue;
                            };
                            let (Some(key), Some(entry)) = (pair.first(), pair.get(1)) else {
                                continue;
                            };
                            let key = clone_decode(key, context, ids, depth + 1);
                            let entry = clone_decode(entry, context, ids, depth + 1);
                            let _ = map_object.set(key, entry, context);
                        }
                    }
                    decoded
                }
                CLONE_TAG_SET => {
                    let set_object = clone_shell(ids, map)
                        .and_then(|value| value.as_object())
                        .and_then(|object| JsSet::from_object(object).ok())
                        .unwrap_or_else(|| JsSet::new(context));
                    let decoded = JsValue::from(set_object.clone());
                    clone_register(ids, map, decoded.clone());
                    if let Some(values) = map.get("values").and_then(Value::as_array) {
                        for entry in values {
                            let decoded_entry = clone_decode(entry, context, ids, depth + 1);
                            let _ = set_object.add(decoded_entry, context);
                        }
                    }
                    decoded
                }
                CLONE_TAG_ARRAY_BUFFER => {
                    if let Some(shell) = clone_shell(ids, map) {
                        return shell;
                    }
                    let bytes = clone_decode_base64(map);
                    match clone_array_buffer(bytes, context) {
                        Some(buffer) => {
                            let decoded = JsValue::from(buffer);
                            clone_register(ids, map, decoded.clone());
                            decoded
                        }
                        None => JsValue::null(),
                    }
                }
                CLONE_TAG_TYPED_ARRAY => {
                    if let Some(shell) = clone_shell(ids, map) {
                        return shell;
                    }
                    let bytes = clone_decode_base64(map);
                    let kind = map
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("Uint8Array");
                    match clone_array_buffer(bytes, context).and_then(|buffer| {
                        clone_construct_global(context, kind, &[JsValue::from(buffer)])
                    }) {
                        Some(decoded) => {
                            clone_register(ids, map, decoded.clone());
                            decoded
                        }
                        None => JsValue::null(),
                    }
                }
                CLONE_TAG_DATA_VIEW => {
                    if let Some(shell) = clone_shell(ids, map) {
                        return shell;
                    }
                    let bytes = clone_decode_base64(map);
                    match clone_array_buffer(bytes, context).and_then(|buffer| {
                        JsDataView::from_js_array_buffer(buffer, None, None, context).ok()
                    }) {
                        Some(view) => {
                            let decoded = JsValue::from(view);
                            clone_register(ids, map, decoded.clone());
                            decoded
                        }
                        None => JsValue::null(),
                    }
                }
                CLONE_TAG_ERROR => {
                    let name = map.get("name").and_then(Value::as_str).unwrap_or("Error");
                    let message = map
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let decoded =
                        clone_shell(ids, map).unwrap_or_else(|| clone_make_error(map, context));
                    clone_register(ids, map, decoded.clone());
                    if let Some(object) = decoded.as_object() {
                        let _ = object.set(
                            JsString::from("name"),
                            js_string_value(name),
                            false,
                            context,
                        );
                        let _ = object.set(
                            JsString::from("message"),
                            js_string_value(message),
                            false,
                            context,
                        );
                        if let Some(Value::String(stack)) = map.get("stack") {
                            let _ = object.set(
                                JsString::from("stack"),
                                js_string_value(stack),
                                false,
                                context,
                            );
                        }
                        if let Some(cause) = map.get("cause") {
                            let cause = clone_decode(cause, context, ids, depth + 1);
                            let _ = object.set(JsString::from("cause"), cause, false, context);
                        }
                    }
                    decoded
                }
                CLONE_TAG_BLOB => {
                    if let Some(shell) = clone_shell(ids, map) {
                        return shell;
                    }
                    let decoded = clone_make_blob(map, context);
                    clone_register(ids, map, decoded.clone());
                    decoded
                }
                CLONE_TAG_OBJECT => {
                    let object = clone_shell(ids, map)
                        .and_then(|value| value.as_object())
                        .unwrap_or_else(|| ObjectInitializer::new(context).build());
                    let decoded = JsValue::from(object.clone());
                    clone_register(ids, map, decoded.clone());
                    if let Some(entries) = map.get("entries").and_then(Value::as_array) {
                        for entry in entries {
                            let Some(pair) = entry.as_array() else {
                                continue;
                            };
                            let (Some(key), Some(entry)) = (pair.first(), pair.get(1)) else {
                                continue;
                            };
                            let Some(key) = key.as_str() else {
                                continue;
                            };
                            let decoded_entry = clone_decode(entry, context, ids, depth + 1);
                            let _ = object.set(
                                JsString::from(key.to_owned()),
                                decoded_entry,
                                false,
                                context,
                            );
                        }
                    }
                    decoded
                }
                CLONE_TAG_ARRAY => {
                    let Some(array) = clone_shell(ids, map)
                        .and_then(|value| value.as_object())
                        .and_then(|object| JsArray::from_object(object).ok())
                        .or_else(|| JsArray::new(context).ok())
                    else {
                        return JsValue::null();
                    };
                    let decoded = JsValue::from(array.clone());
                    clone_register(ids, map, decoded.clone());
                    if let Some(items) = map.get("items").and_then(Value::as_array) {
                        for item in items {
                            let decoded_item = clone_decode(item, context, ids, depth + 1);
                            let _ = array.push(decoded_item, context);
                        }
                    }
                    JsValue::from(array)
                }
                _ => JsValue::null(),
            }
        }
    }
}

/// Decode a clone-encoded (or legacy plain-JSON) value back to JS.
/// Tag-shaped objects decode as their tagged type; everything else
/// decodes exactly like `json_to_js`, with children still clone-decoded
/// so mixed legacy/tagged trees (upgraded legacy databases) work. Shells
/// for every id'd tag are pre-registered first so `ref` nodes resolve
/// even when BTreeMap key ordering visits them before their definition.
/// Callers merging several independent encode roots into one tree (IDB
/// getAll) must decode each root with a separate call.
pub(crate) fn clone_from_json(value: &Value, context: &mut Context) -> JsValue {
    let mut ids: HashMap<usize, JsValue> = HashMap::new();
    clone_preregister(value, context, &mut ids, 0);
    clone_decode(value, context, &mut ids, 0)
}
