//! Minimal Web Worker support: background Boa runtimes with postMessage.
//!
//! Classic workers also expose `fetch` and `importScripts`. Worker threads
//! have no main-thread `JsState` (`with_state` is `None` there), so the HTTP
//! client and the worker script URL are kept in thread-locals populated by
//! [`run_worker`]. Given that, worker `fetch` performs its request
//! synchronously (blocking the worker thread) behind the returned promise,
//! mirroring the main-thread fetch implementation. Relative URLs resolve
//! against the worker script URL.
//!
//! Nesting: a worker can construct its own workers (classic, and module via
//! the shared spawn path). The spawning worker provides the spawn context
//! (HTTP client, script-URL base, an event channel back to itself, a
//! next-id counter and its depth) through thread-locals, instead of the
//! main-thread `JsState`. The parent worker multiplexes its own inbox and
//! its children's events by polling both channels (see [`run_worker`]).
//! Nesting is capped at [`MAX_WORKER_DEPTH`] worker levels: the page is
//! depth 0, a first-level worker depth 1, and attempts beyond the cap throw
//! in the constructing worker.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc;

use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::JsPromise;
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, NativeFunction};
use serde_json::Value;
use url::Url;

use super::{
    host_error, indexeddb, js_string_value, modules, string_arg, value_to_display, webapi,
    with_state,
};
use crate::networking::{HttpClient, Request, parse_url};

const WORKER_ID_KEY: &str = "__nexium_worker_id";

/// Maximum worker depth: page = 0, first-level worker = 1, so a worker at
/// depth 3 that tries to construct another worker (depth 4) throws.
const MAX_WORKER_DEPTH: u32 = 3;

/// Where a freshly constructed `Worker` object is registered: the
/// main-thread worker store, or the owning worker thread's child store.
#[derive(Clone, Copy)]
enum WorkerParent {
    Main,
    WorkerThread,
}

pub(crate) struct WorkerHandle {
    pub sender: mpsc::Sender<WorkerCommand>,
}

pub(crate) enum WorkerCommand {
    Message(Value),
    Close,
}

#[derive(Debug)]
pub(crate) enum WorkerEvent {
    Message(u64, Value),
    Error(u64, String),
}

thread_local! {
    static WORKER_OUTBOX: std::cell::RefCell<Option<mpsc::Sender<WorkerEvent>>> =
        const { std::cell::RefCell::new(None) };
    static WORKER_ID: std::cell::RefCell<u64> = const { std::cell::RefCell::new(0) };
    static WORKER_HANDLER: std::cell::RefCell<Option<JsValue>> =
        const { std::cell::RefCell::new(None) };
    /// HTTP client for worker `fetch`/`importScripts`; `with_state` is not
    /// available on worker threads, so this mirrors `JsState.client`.
    static WORKER_CLIENT: std::cell::RefCell<Option<Arc<HttpClient>>> =
        const { std::cell::RefCell::new(None) };
    /// Worker script URL: base for resolving relative fetch/import URLs.
    static WORKER_SCRIPT_URL: std::cell::RefCell<Option<Url>> =
        const { std::cell::RefCell::new(None) };
    static WORKER_IS_MODULE: std::cell::RefCell<bool> = const { std::cell::RefCell::new(false) };
    /// Depth of this worker (page = 0, first-level worker = 1). Only set on
    /// worker threads; the main thread has no such thread-local value.
    static WORKER_DEPTH: std::cell::RefCell<u32> = const { std::cell::RefCell::new(0) };
    /// Event channel from this worker's own children back to this worker,
    /// created lazily by the first nested `new Worker(...)`. The receiver
    /// half is polled by this worker's message loop.
    static WORKER_CHILD_EVENT_TX: std::cell::RefCell<Option<mpsc::Sender<WorkerEvent>>> =
        const { std::cell::RefCell::new(None) };
    static WORKER_CHILD_EVENT_RX: std::cell::RefCell<Option<mpsc::Receiver<WorkerEvent>>> =
        const { std::cell::RefCell::new(None) };
    /// Next child-worker id in this worker's id namespace (scoped per
    /// parent, so sibling parents may reuse the same ids).
    static WORKER_NEXT_CHILD_ID: std::cell::RefCell<u64> = const { std::cell::RefCell::new(1) };
    /// Command senders for this worker's children, by child id.
    static WORKER_CHILDREN: std::cell::RefCell<HashMap<u64, WorkerHandle>> =
        std::cell::RefCell::new(HashMap::new());
    /// JS `Worker` objects for this worker's children, by child id; child
    /// events are dispatched to these objects' handlers.
    static WORKER_CHILD_STORE: std::cell::RefCell<HashMap<u64, JsObject>> =
        std::cell::RefCell::new(HashMap::new());
}

pub(crate) fn install_globals(context: &mut Context) -> JsResult<()> {
    let (sender, receiver) = mpsc::channel();
    let store = ObjectInitializer::new(context).build();
    context.register_global_property(
        JsString::from("__nexium_workers"),
        JsValue::from(store.clone()),
        Attribute::empty(),
    )?;
    with_state(|state| {
        state.worker_event_tx = Some(sender);
        state.worker_event_rx = Some(receiver);
        state.worker_store = Some(store);
    });
    let constructor = make_worker_constructor(context)?;
    context.register_global_property(JsString::from("Worker"), constructor, Attribute::all())
}

/// The `Worker` constructor, shared by the page and by worker globals so a
/// worker can construct its own workers.
fn make_worker_constructor(context: &mut Context) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let constructor = boa_engine::object::FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(js_worker_construct),
    )
    .name(JsString::from("Worker"))
    .length(1)
    .constructor(true)
    .build();
    Ok(JsValue::from(constructor))
}

/// Spawn a worker thread and return the command sender for it. Shared by
/// the main thread and by parent workers; `events` is the channel back to
/// the parent context (page or parent worker), tagged with `id`.
fn spawn_worker_thread(
    id: u64,
    url: Url,
    client: Option<Arc<HttpClient>>,
    is_module: bool,
    depth: u32,
    events: mpsc::Sender<WorkerEvent>,
) -> JsResult<mpsc::Sender<WorkerCommand>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name(format!("nexium-worker-{depth}"))
        .spawn(move || run_worker(id, url, client, is_module, depth, receiver, events))
        .map_err(|error| host_error(format!("failed to start worker: {error}")))?;
    Ok(sender)
}

/// Lazily create and return this (parent) worker's child-event sender. The
/// matching receiver is kept in a thread-local for the parent loop to poll.
fn worker_child_event_sender() -> mpsc::Sender<WorkerEvent> {
    if let Some(sender) = WORKER_CHILD_EVENT_TX.with(|slot| slot.borrow().clone()) {
        return sender;
    }
    let (sender, receiver) = mpsc::channel();
    WORKER_CHILD_EVENT_RX.with(|slot| *slot.borrow_mut() = Some(receiver));
    WORKER_CHILD_EVENT_TX.with(|slot| *slot.borrow_mut() = Some(sender.clone()));
    sender
}

fn try_recv_child_event() -> Option<WorkerEvent> {
    WORKER_CHILD_EVENT_RX.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
    })
}

fn js_worker_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(input) = string_arg(args, 0, context) else {
        return Err(host_error("Worker requires a script URL"));
    };
    let is_module = args
        .get(1)
        .and_then(JsValue::as_object)
        .and_then(|options| options.get(JsString::from("type"), context).ok())
        .and_then(|value| value.to_string(context).ok())
        .is_some_and(|value| value.to_std_string_escaped() == "module");
    // Two spawn contexts: the page (main-thread `JsState`) and a parent
    // worker thread (thread-local spawn context, no `JsState` there).
    if with_state(|_state| ()).is_some() {
        let url = resolve_worker_url(&input)
            .ok_or_else(|| host_error(format!("Invalid URL: {input}")))?;
        let client = with_state(|state| state.client.clone()).flatten();
        let id = with_state(|state| {
            let id = state.worker_next_id;
            state.worker_next_id += 1;
            id
        })
        .ok_or_else(|| host_error("runtime is not active"))?;
        let event_sender = with_state(|state| state.worker_event_tx.clone())
            .flatten()
            .ok_or_else(|| host_error("runtime is not active"))?;
        let sender = spawn_worker_thread(id, url.clone(), client, is_module, 1, event_sender)?;
        with_state(|state| {
            state.workers.insert(id, WorkerHandle { sender });
        });
        return build_worker(id, &url, context, WorkerParent::Main).map(JsValue::from);
    }
    // Inside a worker: inherit the HTTP client and resolve the script URL
    // against this worker's script URL, exactly like `fetch`/`importScripts`.
    if worker_script_url().is_none() {
        return Err(host_error("runtime is not active"));
    }
    let depth = WORKER_DEPTH.with(|slot| *slot.borrow()) + 1;
    if depth > MAX_WORKER_DEPTH {
        return Err(host_error(format!(
            "maximum Worker nesting depth ({MAX_WORKER_DEPTH}) exceeded"
        )));
    }
    let url = resolve_against_worker(&input)
        .ok_or_else(|| host_error(format!("Invalid URL: {input}")))?;
    let client = worker_client();
    let id = WORKER_NEXT_CHILD_ID.with(|slot| {
        let mut next = slot.borrow_mut();
        let id = *next;
        *next += 1;
        id
    });
    let event_sender = worker_child_event_sender();
    let sender = spawn_worker_thread(id, url.clone(), client, is_module, depth, event_sender)?;
    WORKER_CHILDREN.with(|slot| {
        slot.borrow_mut().insert(id, WorkerHandle { sender });
    });
    build_worker(id, &url, context, WorkerParent::WorkerThread).map(JsValue::from)
}

fn resolve_worker_url(input: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(input)
        && matches!(url.scheme(), "http" | "https" | "data")
    {
        return Some(url);
    }
    let base = with_state(|state| state.base_url.clone())?;
    base.join(input).ok().or_else(|| parse_url(input).ok())
}

fn run_worker(
    id: u64,
    url: Url,
    client: Option<std::sync::Arc<crate::networking::HttpClient>>,
    is_module: bool,
    depth: u32,
    receiver: mpsc::Receiver<WorkerCommand>,
    events: mpsc::Sender<WorkerEvent>,
) {
    WORKER_ID.with(|slot| *slot.borrow_mut() = id);
    WORKER_OUTBOX.with(|slot| *slot.borrow_mut() = Some(events.clone()));
    WORKER_CLIENT.with(|slot| *slot.borrow_mut() = client.clone());
    WORKER_SCRIPT_URL.with(|slot| *slot.borrow_mut() = Some(url.clone()));
    WORKER_IS_MODULE.with(|slot| *slot.borrow_mut() = is_module);
    WORKER_DEPTH.with(|slot| *slot.borrow_mut() = depth);
    let mut context = if is_module {
        Context::builder()
            .module_loader(modules::ModuleRegistry::new(
                url.clone(),
                client.clone(),
                modules::ImportMap::default(),
            ))
            .build()
            .unwrap_or_default()
    } else {
        Context::default()
    };
    context
        .runtime_limits_mut()
        .set_loop_iteration_limit(10_000_000);
    if let Err(error) = install_worker_globals(&mut context) {
        let _ = events.send(WorkerEvent::Error(id, error.to_string()));
        return;
    }
    if is_module {
        if let Some(error) = modules::evaluate_module_url(&url, &mut context) {
            terminate_all_children();
            let _ = events.send(WorkerEvent::Error(id, error));
            return;
        }
    } else {
        let code = match super::fetch::fetch_text_sync(url, client) {
            Ok(code) => code,
            Err(error) => {
                let _ = events.send(WorkerEvent::Error(id, error));
                return;
            }
        };
        if let Err(error) = context.eval(boa_engine::Source::from_bytes(&code)) {
            terminate_all_children();
            let _ = events.send(WorkerEvent::Error(id, error.to_string()));
            return;
        }
    }
    let _ = context.run_jobs();
    // Multiplex loop: poll this worker's inbox (commands from its parent)
    // and its children's events, dispatching whichever is ready. A short
    // sleep when idle bounds termination/message latency to a few ms.
    // Child events received during script evaluation/handlers are queued
    // in the channel and dispatched here.
    'poll: loop {
        let mut did_work = false;
        match receiver.try_recv() {
            Ok(WorkerCommand::Message(value)) => {
                did_work = true;
                dispatch_worker_message(&mut context, id, &events, value);
            }
            Ok(WorkerCommand::Close) => break 'poll,
            Err(mpsc::TryRecvError::Disconnected) => break 'poll,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        while let Some(event) = try_recv_child_event() {
            did_work = true;
            dispatch_child_worker_event(&mut context, event);
            let _ = context.run_jobs();
        }
        if !did_work {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    terminate_all_children();
}

/// Dispatch a message from this worker's parent to its `onmessage` handler
/// (set via `self.onmessage` or `addEventListener('message', ...)`).
fn dispatch_worker_message(
    context: &mut Context,
    id: u64,
    events: &mpsc::Sender<WorkerEvent>,
    value: Value,
) {
    let Some(handler) = WORKER_HANDLER.with(|slot| slot.borrow().clone()) else {
        return;
    };
    let Some(handler) = handler.as_function() else {
        return;
    };
    let data = indexeddb::clone_from_json(&value, context);
    let mut event = ObjectInitializer::new(context);
    event
        .property(
            JsString::from("type"),
            js_string_value("message"),
            Attribute::all(),
        )
        .property(JsString::from("data"), data, Attribute::all());
    let event = event.build();
    if let Err(error) = handler.call(&JsValue::undefined(), &[JsValue::from(event)], context) {
        let _ = events.send(WorkerEvent::Error(id, error.to_string()));
    }
    let _ = context.run_jobs();
}

/// Dispatch an event from one of this worker's children to that child's
/// `Worker` object handlers (`onmessage`/`onerror`, also settable via
/// `addEventListener`) in this worker's context. A throwing handler is
/// reported to this worker's own parent, mirroring [`dispatch_worker_message`].
fn dispatch_child_worker_event(context: &mut Context, event: WorkerEvent) {
    let (child_id, name, data, message) = match event {
        WorkerEvent::Message(child_id, value) => (child_id, "message", Some(value), String::new()),
        WorkerEvent::Error(child_id, error) => (child_id, "error", None, error),
    };
    let Some(worker) = WORKER_CHILD_STORE.with(|slot| slot.borrow().get(&child_id).cloned()) else {
        return;
    };
    let data = data
        .as_ref()
        .map(|data| indexeddb::clone_from_json(data, context));
    let mut event_object = ObjectInitializer::new(context);
    event_object.property(
        JsString::from("type"),
        js_string_value(name),
        Attribute::all(),
    );
    if let Some(data) = data {
        event_object.property(JsString::from("data"), data, Attribute::all());
    }
    if !message.is_empty() {
        event_object.property(
            JsString::from("message"),
            js_string_value(&message),
            Attribute::all(),
        );
    }
    let event_object = event_object.build();
    if let Ok(handler) = worker.get(JsString::from(format!("on{name}")), context)
        && let Some(handler) = handler.as_function()
        && let Err(error) = handler.call(
            &JsValue::from(worker.clone()),
            &[JsValue::from(event_object)],
            context,
        )
    {
        let own_id = WORKER_ID.with(|slot| *slot.borrow());
        if let Some(sender) = WORKER_OUTBOX.with(|slot| slot.borrow().clone()) {
            let _ = sender.send(WorkerEvent::Error(own_id, error.to_string()));
        }
    }
}

/// Send `Close` to every child worker this worker owns, dropping the
/// handles. Called when this worker exits (terminated, parent gone, or its
/// script failed) so nested threads do not outlive their parent.
fn terminate_all_children() {
    let children: Vec<WorkerHandle> = WORKER_CHILDREN.with(|slot| {
        std::mem::take(&mut *slot.borrow_mut())
            .into_values()
            .collect()
    });
    for child in children {
        let _ = child.sender.send(WorkerCommand::Close);
    }
}

fn install_worker_globals(context: &mut Context) -> JsResult<()> {
    context.register_global_callable(
        JsString::from("postMessage"),
        1,
        NativeFunction::from_fn_ptr(js_worker_post),
    )?;
    context.register_global_callable(
        JsString::from("addEventListener"),
        2,
        NativeFunction::from_fn_ptr(js_worker_add_listener),
    )?;
    context.register_global_callable(
        JsString::from("fetch"),
        1,
        NativeFunction::from_fn_ptr(js_worker_fetch),
    )?;
    context.register_global_callable(
        JsString::from("importScripts"),
        1,
        NativeFunction::from_fn_ptr(js_worker_import_scripts),
    )?;
    // Nested workers: same constructor as the page; inside a worker it
    // spawns from the thread-local spawn context instead of `JsState`.
    let worker_constructor = make_worker_constructor(context)?;
    context.register_global_property(
        JsString::from("Worker"),
        worker_constructor,
        Attribute::all(),
    )?;
    let realm = context.realm().clone();
    let descriptor = PropertyDescriptor::builder()
        .get(NativeFunction::from_fn_ptr(js_worker_get_onmessage).to_js_function(&realm))
        .set(NativeFunction::from_fn_ptr(js_worker_set_onmessage).to_js_function(&realm))
        .enumerable(true)
        .configurable(true)
        .build();
    context.global_object().define_property_or_throw(
        JsString::from("onmessage"),
        descriptor,
        context,
    )?;
    let global = context.global_object();
    context.register_global_property(
        JsString::from("self"),
        JsValue::from(global),
        Attribute::all(),
    )
}

fn js_worker_post(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    // Structured-clone codec (shared with IndexedDB/`structuredClone`):
    // uncloneable values (functions, symbols, DOM nodes) throw
    // DataCloneError instead of degrading to null.
    let value = match args.first() {
        Some(value) => indexeddb::clone_to_json(value, context)?,
        None => Value::Null,
    };
    WORKER_OUTBOX.with(|slot| {
        if let Some(sender) = slot.borrow().as_ref() {
            let id = WORKER_ID.with(|id| *id.borrow());
            let _ = sender.send(WorkerEvent::Message(id, value.clone()));
        }
    });
    Ok(JsValue::undefined())
}

fn js_worker_add_listener(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let event = string_arg(args, 0, context).unwrap_or_default();
    if event == "message" {
        let callback = args.get(1).cloned().unwrap_or(JsValue::null());
        WORKER_HANDLER.with(|slot| *slot.borrow_mut() = Some(callback));
    }
    Ok(JsValue::undefined())
}

fn js_worker_get_onmessage(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(WORKER_HANDLER
        .with(|slot| slot.borrow().clone())
        .unwrap_or(JsValue::null()))
}

fn js_worker_set_onmessage(
    _this: &JsValue,
    args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    WORKER_HANDLER.with(|slot| *slot.borrow_mut() = args.first().cloned());
    Ok(JsValue::undefined())
}

fn worker_client() -> Option<Arc<HttpClient>> {
    WORKER_CLIENT.with(|slot| slot.borrow().clone())
}

fn worker_script_url() -> Option<Url> {
    WORKER_SCRIPT_URL.with(|slot| slot.borrow().clone())
}

/// Resolve `input` against the worker script URL. Absolute `http:`,
/// `https:` and `data:` URLs pass through unchanged.
fn resolve_against_worker(input: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(input)
        && matches!(url.scheme(), "http" | "https" | "data")
    {
        return Some(url);
    }
    let base = worker_script_url()?;
    base.join(input).ok()
}

/// Blocking HTTP fetch on a worker thread. Mirrors `fetch::blocking_fetch`
/// (private to that module): reuse a current runtime handle when present,
/// otherwise run the request on a throwaway runtime thread. Worker threads
/// are plain OS threads, so the spawned-runtime path is the usual one.
fn blocking_worker_fetch(
    client: Option<Arc<HttpClient>>,
    request: Request,
) -> std::result::Result<crate::networking::Response, String> {
    let Some(client) = client else {
        return Err("fetch is unavailable without a network client".to_owned());
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return handle.block_on(async move {
            client
                .fetch(request)
                .await
                .map_err(|error| error.to_string())
        });
    }
    let handle = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("network runtime: {error}"))?;
        runtime.block_on(async move {
            client
                .fetch(request)
                .await
                .map_err(|error| error.to_string())
        })
    });
    handle
        .join()
        .map_err(|_| "network thread panicked".to_owned())?
}

/// Buffered response data shared by the `http(s):` and `data:` paths.
struct WorkerResponseData {
    status: u16,
    ok: bool,
    status_text: String,
    url: String,
    redirected: bool,
    headers: Vec<(String, String)>,
    body: String,
}

/// Opaque (`no-cors`) worker response: same shape the main-thread
/// `fetch::build_response` produces for opaque responses (status 0, empty
/// status text/URL/body, no headers) — built locally because that builder
/// is private to `fetch.rs` and tied to the main-thread response object.
fn opaque_worker_response() -> WorkerResponseData {
    WorkerResponseData {
        status: 0,
        ok: false,
        status_text: String::new(),
        url: String::new(),
        redirected: false,
        headers: Vec::new(),
        body: String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_http_fetch_sync(
    method: String,
    url: Url,
    header_pairs: Vec<(String, String)>,
    body: Vec<u8>,
    client: Option<Arc<HttpClient>>,
    page_url: Option<Url>,
    mode: super::fetch::FetchMode,
    credentials_include: bool,
) -> std::result::Result<WorkerResponseData, String> {
    use super::fetch::FetchMode;
    if url.scheme() == "data" {
        // Method and body are ignored for `data:` URLs (GET semantics).
        // Non-http(s) targets skip CORS entirely, as on the main thread
        // (`is_cross_origin` is false for them); `no-cors` still hides
        // the result behind an opaque response.
        let text = modules::fetch_module_source(&url, None).map_err(|error| error.to_string())?;
        if mode == FetchMode::NoCors {
            return Ok(opaque_worker_response());
        }
        return Ok(WorkerResponseData {
            status: 200,
            ok: true,
            status_text: "OK".to_owned(),
            url: url.as_str().to_owned(),
            redirected: false,
            headers: Vec::new(),
            body: text,
        });
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported fetch scheme `{}` for `{url}`",
            url.scheme()
        ));
    }
    let cross_origin = page_url
        .as_ref()
        .is_some_and(|page| super::fetch::is_cross_origin(page, &url));
    let origin = page_url
        .as_ref()
        .and_then(super::fetch::origin_header_value);
    // CORS preflight for non-simple cross-origin `cors` requests, mirroring
    // the main-thread gate in `fetch::js_fetch` (helpers reused from
    // `fetch.rs`, no duplicated preflight logic here).
    if mode == FetchMode::Cors && cross_origin {
        let requested_headers = super::fetch::non_safelisted_headers(&header_pairs);
        if !super::fetch::is_simple_method(&method) || !requested_headers.is_empty() {
            let mut preflight = Request::new(hyper::Method::OPTIONS, url.clone());
            if let Some(origin_value) = &origin
                && let Ok(value) = hyper::header::HeaderValue::from_str(origin_value)
            {
                preflight
                    .headers
                    .insert(hyper::header::HeaderName::from_static("origin"), value);
            }
            if let Ok(value) = hyper::header::HeaderValue::from_str(&method.to_ascii_uppercase()) {
                preflight.headers.insert(
                    hyper::header::HeaderName::from_static("access-control-request-method"),
                    value,
                );
            }
            if !requested_headers.is_empty()
                && let Ok(value) =
                    hyper::header::HeaderValue::from_str(&requested_headers.join(", "))
            {
                preflight.headers.insert(
                    hyper::header::HeaderName::from_static("access-control-request-headers"),
                    value,
                );
            }
            let preflight_response =
                blocking_worker_fetch(client.clone(), preflight).map_err(|error| {
                    format!("TypeError: CORS preflight request to `{url}` failed: {error}")
                })?;
            if let Some(page) = &page_url {
                super::fetch::check_preflight_response(
                    page,
                    &url,
                    credentials_include,
                    &method,
                    &requested_headers,
                    &preflight_response,
                )?;
            }
        }
    }
    let mut request = Request::new(
        hyper::Method::from_bytes(method.as_bytes()).unwrap_or(hyper::Method::GET),
        url.clone(),
    )
    .body(body);
    for (name, value) in &header_pairs {
        if let (Ok(header), Ok(header_value)) = (
            hyper::header::HeaderName::from_bytes(name.as_bytes()),
            hyper::header::HeaderValue::from_str(value),
        ) {
            request.headers.insert(header, header_value);
        }
    }
    // `Origin` is only sent for http(s) worker scripts (see
    // `origin_header_value`) and never overrides a caller-supplied one.
    if let Some(origin_value) = &origin
        && !request.headers.contains_key(hyper::header::ORIGIN)
        && let Ok(value) = hyper::header::HeaderValue::from_str(origin_value)
    {
        request
            .headers
            .insert(hyper::header::HeaderName::from_static("origin"), value);
    }
    let response = blocking_worker_fetch(client, request)?;
    match mode {
        // `no-cors`: hide the actual response behind an opaque one (no
        // status/URL/headers/body leak), exactly as the main thread does.
        FetchMode::NoCors => return Ok(opaque_worker_response()),
        FetchMode::Cors => {
            if let Some(page) = &page_url {
                super::fetch::check_cors_response(
                    page,
                    &response.url,
                    credentials_include,
                    &response,
                )?;
            }
        }
        FetchMode::SameOrigin => {
            if page_url
                .as_ref()
                .is_some_and(|page| super::fetch::is_cross_origin(page, &response.url))
            {
                return Err(format!(
                    "TypeError: Failed to fetch `{url}`: fetch mode \
                     \"same-origin\" requires a same-origin URL"
                ));
            }
        }
    }
    Ok(WorkerResponseData {
        status: response.status.as_u16(),
        ok: response.status.is_success(),
        status_text: response.status.canonical_reason().unwrap_or("").to_owned(),
        url: response.url.as_str().to_owned(),
        redirected: !response.redirects.is_empty(),
        headers: response
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
            })
            .collect(),
        body: String::from_utf8_lossy(&response.body).into_owned(),
    })
}

/// Fetch a classic script for `importScripts`, requiring a successful HTTP
/// status (unlike `fetch::fetch_text_sync`, which ignores the status).
///
/// CORS choice (documented divergence from a bare "classic scripts are
/// exempt" reading): a cross-origin `importScripts` fetch into a worker
/// must pass the same non-credentialed ACAO check as a cross-origin
/// `fetch()` — classic `importScripts` requires same-origin or CORS-enabled
/// scripts (module workers already reject `importScripts` outright, see
/// [`js_worker_import_scripts`]). Same-origin and `data:` scripts are
/// unchanged. The worker origin is the script origin (`WORKER_SCRIPT_URL`),
/// sent as `Origin` unless the caller supplied one.
fn fetch_worker_script_sync(url: &Url) -> std::result::Result<String, String> {
    match url.scheme() {
        "data" => modules::fetch_module_source(url, None).map_err(|error| error.to_string()),
        "http" | "https" => {
            let page_url = worker_script_url();
            let mut request = Request::get(url.clone());
            if let Some(origin_value) = page_url
                .as_ref()
                .and_then(super::fetch::origin_header_value)
                && !request.headers.contains_key(hyper::header::ORIGIN)
                && let Ok(value) = hyper::header::HeaderValue::from_str(&origin_value)
            {
                request
                    .headers
                    .insert(hyper::header::HeaderName::from_static("origin"), value);
            }
            let response = blocking_worker_fetch(worker_client(), request)?;
            if let Some(page) = &page_url {
                super::fetch::check_cors_response(page, &response.url, false, &response)?;
            }
            if !response.status.is_success() {
                return Err(format!(
                    "failed to load script `{url}`: HTTP {}",
                    response.status.as_u16()
                ));
            }
            Ok(String::from_utf8_lossy(&response.body).into_owned())
        }
        scheme => Err(format!("unsupported script scheme `{scheme}` for `{url}`")),
    }
}

fn worker_extract_header_pairs(value: &JsValue, context: &mut Context) -> Vec<(String, String)> {
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let headers_object = object
        .get(JsString::from(webapi::HEADERS_KEY), context)
        .ok()
        .and_then(|value| value.as_object())
        .unwrap_or(object);
    let mut pairs = Vec::new();
    if let Ok(keys) = headers_object.own_property_keys(context) {
        for key in keys {
            if let boa_engine::property::PropertyKey::String(name) = key {
                let name = name.to_std_string_escaped();
                if let Ok(value) = headers_object.get(JsString::from(name.clone()), context) {
                    pairs.push((name, value_to_display(&value, context)));
                }
            }
        }
    }
    pairs
}

fn worker_body_bytes(
    value: &JsValue,
    header_pairs: &mut Vec<(String, String)>,
    context: &mut Context,
) -> Vec<u8> {
    if let Some((bytes, content_type)) = webapi::form_data_multipart(value, context) {
        if !header_pairs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        {
            header_pairs.push(("Content-Type".to_owned(), content_type));
        }
        bytes
    } else {
        value_to_display(value, context).into_bytes()
    }
}

fn worker_rejected_promise(message: &str, context: &mut Context) -> JsResult<JsValue> {
    let message = message.to_owned();
    let promise = JsPromise::new(
        move |resolvers, context| {
            let _ =
                resolvers
                    .reject
                    .call(&JsValue::undefined(), &[js_string_value(&message)], context);
            Ok(JsValue::undefined())
        },
        context,
    )?;
    Ok(promise.into())
}

/// Worker-global `fetch(url, init?)`. The request runs synchronously
/// (blocking the worker thread inside the promise executor, like the
/// main-thread implementation) and the promise resolves with a
/// Response-shaped object (`ok`/`status`/`statusText`/`url`/`redirected`/
/// `headers.get`/`text()`/`json()`). Network failures reject the promise;
/// HTTP error statuses resolve with `ok == false`. The main-thread CORS/
/// mode/credentials gate applies with the worker script origin as the
/// request origin (see the origin note in the body); `no-cors` yields an
/// opaque response.
fn js_worker_fetch(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut input = string_arg(args, 0, context);
    let mut method = "GET".to_owned();
    let mut body: Vec<u8> = Vec::new();
    let mut header_pairs: Vec<(String, String)> = Vec::new();
    let mut aborted = false;
    // `fetch` init members, mirroring the main thread (`fetch::js_fetch`):
    // a `Request` object's own values are the fallback, init-object values
    // override them, defaults are `cors` / `same-origin`.
    let mut mode_text = "cors".to_owned();
    let mut credentials_text = "same-origin".to_owned();

    if let Some(object) = args.first().and_then(JsValue::as_object) {
        let is_request = object
            .get(JsString::from(webapi::REQUEST_KEY), context)
            .ok()
            .and_then(|value| value.as_boolean())
            .unwrap_or(false);
        if is_request {
            input = object
                .get(JsString::from("__nexium_url"), context)
                .ok()
                .and_then(|value| value.as_string())
                .map(|value| value.to_std_string_escaped());
            if let Ok(value) = object.get(JsString::from("__nexium_method"), context) {
                method = value_to_display(&value, context);
            }
            if let Ok(value) = object.get(JsString::from(webapi::HEADERS_KEY), context) {
                header_pairs = worker_extract_header_pairs(&value, context);
            }
            if let Ok(value) = object.get(JsString::from("__nexium_body"), context)
                && !value.is_null_or_undefined()
            {
                body = worker_body_bytes(&value, &mut header_pairs, context);
            }
            if let Ok(value) = object.get(JsString::from("__nexium_signal"), context)
                && let Some(signal) = value.as_object()
            {
                aborted = signal
                    .get(JsString::from("aborted"), context)
                    .ok()
                    .and_then(|value| value.as_boolean())
                    .unwrap_or(false);
            }
            if let Ok(value) = object.get(JsString::from("mode"), context)
                && let Some(value) = value.as_string()
            {
                mode_text = value.to_std_string_escaped();
            }
            if let Ok(value) = object.get(JsString::from("credentials"), context)
                && let Some(value) = value.as_string()
            {
                credentials_text = value.to_std_string_escaped();
            }
        }
    }

    if let Some(options) = args.get(1).and_then(JsValue::as_object) {
        if let Ok(value) = options.get(JsString::from("method"), context)
            && let Some(value) = value.as_string()
        {
            method = value.to_std_string_escaped();
        }
        if let Ok(headers) = options.get(JsString::from("headers"), context) {
            let pairs = worker_extract_header_pairs(&headers, context);
            if !pairs.is_empty() {
                header_pairs = pairs;
            }
        }
        if let Ok(value) = options.get(JsString::from("body"), context)
            && !value.is_null_or_undefined()
        {
            body = worker_body_bytes(&value, &mut header_pairs, context);
        }
        if let Ok(signal) = options.get(JsString::from("signal"), context)
            && let Some(signal) = signal.as_object()
        {
            aborted = signal
                .get(JsString::from("aborted"), context)
                .ok()
                .and_then(|value| value.as_boolean())
                .unwrap_or(false);
        }
        if let Ok(value) = options.get(JsString::from("mode"), context)
            && let Some(value) = value.as_string()
        {
            mode_text = value.to_std_string_escaped();
        }
        if let Ok(value) = options.get(JsString::from("credentials"), context)
            && let Some(value) = value.as_string()
        {
            credentials_text = value.to_std_string_escaped();
        }
    }

    if aborted {
        return worker_rejected_promise("AbortError: the operation was aborted", context);
    }
    let Some(input) = input else {
        return worker_rejected_promise("fetch requires a URL", context);
    };
    let Some(url) = resolve_against_worker(&input) else {
        return worker_rejected_promise(&format!("invalid fetch URL: {input}"), context);
    };
    // Worker origin choice: a dedicated worker's origin is the origin of
    // its script URL (the worker settings object's origin; workers here are
    // same-origin with the page by construction of the spawn paths). Using
    // `WORKER_SCRIPT_URL` as the "page URL" for the `fetch.rs` CORS helpers
    // therefore mirrors the main-thread gate: `Origin: <worker origin>` is
    // sent for http(s) scripts and cross-origin is judged against it. A
    // `data:` worker script has an opaque origin — the helpers return
    // `None`/not-cross-origin there, so gates are skipped like offline
    // main-thread pages.
    let page_url = worker_script_url();
    let mode = match mode_text.trim().to_ascii_lowercase().as_str() {
        "cors" => super::fetch::FetchMode::Cors,
        "same-origin" => super::fetch::FetchMode::SameOrigin,
        "no-cors" => super::fetch::FetchMode::NoCors,
        other => {
            return worker_rejected_promise(
                &format!(
                    "TypeError: fetch mode `{other}` is not supported \
                     (expected \"cors\", \"same-origin\" or \"no-cors\")"
                ),
                context,
            );
        }
    };
    // Only `credentials: "include"` changes the CORS check, as on the
    // main thread; `omit`/`same-origin`/unknown use the plain check.
    let credentials_include = credentials_text.trim().eq_ignore_ascii_case("include");
    let cross_origin = page_url
        .as_ref()
        .is_some_and(|page| super::fetch::is_cross_origin(page, &url));
    // `same-origin` mode is a purely local gate: reject without dispatching.
    if mode == super::fetch::FetchMode::SameOrigin && cross_origin {
        return worker_rejected_promise(
            &format!(
                "TypeError: Failed to fetch `{url}`: fetch mode \
                 \"same-origin\" requires a same-origin URL"
            ),
            context,
        );
    }
    let client = worker_client();
    let promise = JsPromise::new(
        move |resolvers, context| {
            match worker_http_fetch_sync(
                method,
                url,
                header_pairs,
                body,
                client,
                page_url,
                mode,
                credentials_include,
            ) {
                Ok(data) => match build_worker_response(&data, context) {
                    Ok(response_object) => {
                        let _ = resolvers.resolve.call(
                            &JsValue::undefined(),
                            &[JsValue::from(response_object)],
                            context,
                        );
                    }
                    Err(error) => {
                        let _ = resolvers.reject.call(
                            &JsValue::undefined(),
                            &[js_string_value(&error.to_string())],
                            context,
                        );
                    }
                },
                Err(error) => {
                    let _ = resolvers.reject.call(
                        &JsValue::undefined(),
                        &[js_string_value(&error)],
                        context,
                    );
                }
            }
            Ok(JsValue::undefined())
        },
        context,
    )?;
    Ok(promise.into())
}

fn build_worker_response(data: &WorkerResponseData, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let headers_object = {
        let mut get_headers = ObjectInitializer::new(context);
        get_headers.property(
            JsString::from("get"),
            NativeFunction::from_fn_ptr(js_worker_headers_get).to_js_function(&realm),
            Attribute::all(),
        );
        get_headers.build()
    };
    for (name, value) in &data.headers {
        let _ = headers_object.set(
            JsString::from(name.clone()),
            js_string_value(value),
            false,
            context,
        );
    }
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("ok"),
            JsValue::from(data.ok),
            Attribute::all(),
        )
        .property(
            JsString::from("status"),
            JsValue::from(data.status as f64),
            Attribute::all(),
        )
        .property(
            JsString::from("statusText"),
            js_string_value(&data.status_text),
            Attribute::all(),
        )
        .property(
            JsString::from("url"),
            js_string_value(&data.url),
            Attribute::all(),
        )
        .property(
            JsString::from("redirected"),
            JsValue::from(data.redirected),
            Attribute::all(),
        )
        .property(
            JsString::from("headers"),
            JsValue::from(headers_object),
            Attribute::all(),
        )
        .property(
            JsString::from("__nexium_body"),
            js_string_value(&data.body),
            Attribute::empty(),
        );
    for (name, function) in [
        ("text", NativeFunction::from_fn_ptr(js_worker_response_text)),
        ("json", NativeFunction::from_fn_ptr(js_worker_response_json)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(object.build())
}

fn js_worker_headers_get(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(name) = string_arg(args, 0, context) else {
        return Ok(JsValue::null());
    };
    let Some(object) = this.as_object() else {
        return Ok(JsValue::null());
    };
    match object.get(JsString::from(name.to_ascii_lowercase()), context) {
        Ok(value) if !value.is_undefined() => Ok(value),
        _ => Ok(JsValue::null()),
    }
}

fn worker_response_body(this: &JsValue, context: &mut Context) -> Option<String> {
    let object = this.as_object()?;
    object
        .get(JsString::from("__nexium_body"), context)
        .ok()
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
}

fn js_worker_response_text(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let body = worker_response_body(this, context).unwrap_or_default();
    super::fetch::settled_promise_value(js_string_value(&body), context)
}

fn js_worker_response_json(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let body = worker_response_body(this, context).unwrap_or_default();
    match serde_json::from_str::<Value>(&body) {
        Ok(value) => {
            super::fetch::settled_promise_value(indexeddb::json_to_js(&value, context), context)
        }
        Err(error) => worker_rejected_promise(&format!("invalid JSON: {error}"), context),
    }
}

/// Worker-global `importScripts(...urls)` for classic workers: each URL is
/// resolved against the worker script URL, fetched synchronously in order
/// and evaluated in the worker context in order. Load failures (including
/// non-2xx HTTP statuses) and script errors throw. Module workers reject
/// `importScripts` rather than mixing classic evaluation into a module graph.
fn js_worker_import_scripts(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if args.is_empty() {
        return Ok(JsValue::undefined());
    }
    if WORKER_IS_MODULE.with(|slot| *slot.borrow()) {
        return Err(host_error(
            "importScripts is not supported in module workers",
        ));
    }
    for arg in args {
        let input = arg
            .to_string(context)
            .map(|value| value.to_std_string_escaped())?;
        let Some(url) = resolve_against_worker(&input) else {
            return Err(host_error(format!("importScripts: invalid URL: {input}")));
        };
        let code = fetch_worker_script_sync(&url)
            .map_err(|error| host_error(format!("importScripts failed to load {url}: {error}")))?;
        // Parse with the script URL as path, like external classic scripts on
        // the main thread, so relative resolution inside the script works.
        let path = std::path::Path::new(url.as_str());
        let script = boa_engine::Script::parse(
            boa_engine::Source::from_bytes(&code).with_path(path),
            None,
            context,
        )?;
        script.evaluate(context)?;
    }
    Ok(JsValue::undefined())
}

fn build_worker(
    id: u64,
    url: &Url,
    context: &mut Context,
    parent: WorkerParent,
) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(WORKER_ID_KEY),
            JsValue::from(id as f64),
            Attribute::empty(),
        )
        .property(
            JsString::from("url"),
            js_string_value(url.as_str()),
            Attribute::all(),
        )
        .property(
            JsString::from("onmessage"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(JsString::from("onerror"), JsValue::null(), Attribute::all());
    for (name, function) in [
        (
            "postMessage",
            js_main_post as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
        ("terminate", js_main_terminate),
        ("addEventListener", js_main_add_listener),
        ("removeEventListener", js_main_remove_listener),
    ] {
        object.property(
            JsString::from(name),
            NativeFunction::from_fn_ptr(function).to_js_function(&realm),
            Attribute::all(),
        );
    }
    let worker = object.build();
    match parent {
        WorkerParent::Main => {
            if let Some(store) = with_state(|state| state.worker_store.clone()).flatten() {
                store.set(
                    JsString::from(id.to_string()),
                    JsValue::from(worker.clone()),
                    false,
                    context,
                )?;
            }
        }
        WorkerParent::WorkerThread => {
            WORKER_CHILD_STORE.with(|slot| {
                slot.borrow_mut().insert(id, worker.clone());
            });
        }
    }
    Ok(worker)
}

/// Clone the command sender for a worker object: from the main-thread
/// registry on the page, or from this worker thread's child registry
/// inside a worker. `None` after `terminate()` removed the handle.
fn worker_sender_for(id: u64) -> Option<mpsc::Sender<WorkerCommand>> {
    if let Some(sender) =
        with_state(|state| state.workers.get(&id).map(|worker| worker.sender.clone())).flatten()
    {
        return Some(sender);
    }
    WORKER_CHILDREN.with(|slot| slot.borrow().get(&id).map(|worker| worker.sender.clone()))
}

/// Remove a worker's handle (as `terminate()` does) and return its sender.
fn take_worker_sender(id: u64) -> Option<mpsc::Sender<WorkerCommand>> {
    if let Some(sender) =
        with_state(|state| state.workers.remove(&id).map(|worker| worker.sender)).flatten()
    {
        return Some(sender);
    }
    WORKER_CHILDREN.with(|slot| slot.borrow_mut().remove(&id).map(|worker| worker.sender))
}

fn worker_id(this: &JsValue, context: &mut Context) -> Option<u64> {
    this.as_object()?
        .get(JsString::from(WORKER_ID_KEY), context)
        .ok()?
        .as_number()
        .map(|value| value as u64)
}

fn js_main_post(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = worker_id(this, context).ok_or_else(|| host_error("invalid Worker"))?;
    let value = match args.first() {
        Some(value) => indexeddb::clone_to_json(value, context)?,
        None => Value::Null,
    };
    if let Some(sender) = worker_sender_for(id) {
        let _ = sender.send(WorkerCommand::Message(value));
    }
    Ok(JsValue::undefined())
}

fn js_main_terminate(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = worker_id(this, context).ok_or_else(|| host_error("invalid Worker"))?;
    if let Some(sender) = take_worker_sender(id) {
        let _ = sender.send(WorkerCommand::Close);
    }
    Ok(JsValue::undefined())
}

fn js_main_add_listener(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let event = string_arg(args, 0, context).unwrap_or_default();
    let callback = args.get(1).cloned().unwrap_or(JsValue::null());
    if let Some(object) = this.as_object() {
        let _ = object.set(
            JsString::from(format!("on{event}")),
            callback,
            false,
            context,
        );
    }
    Ok(JsValue::undefined())
}

fn js_main_remove_listener(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let event = string_arg(args, 0, context).unwrap_or_default();
    if let Some(object) = this.as_object() {
        let _ = object.set(
            JsString::from(format!("on{event}")),
            JsValue::null(),
            false,
            context,
        );
    }
    Ok(JsValue::undefined())
}

pub(crate) fn process_events(context: &mut Context) -> bool {
    let event = with_state(|state| {
        state
            .worker_event_rx
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
    })
    .flatten();
    let Some(event) = event else {
        return false;
    };
    let (id, name, data, message) = match event {
        WorkerEvent::Message(id, value) => (id, "message", Some(value), String::new()),
        WorkerEvent::Error(id, error) => (id, "error", None, error),
    };
    if let Some(store) = with_state(|state| state.worker_store.clone()).flatten()
        && let Ok(value) = store.get(JsString::from(id.to_string()), context)
        && let Some(worker) = value.as_object()
    {
        let data = data
            .as_ref()
            .map(|data| indexeddb::clone_from_json(data, context));
        let mut event = ObjectInitializer::new(context);
        event.property(
            JsString::from("type"),
            js_string_value(name),
            Attribute::all(),
        );
        if let Some(data) = data {
            event.property(JsString::from("data"), data, Attribute::all());
        }
        if !message.is_empty() {
            event.property(
                JsString::from("message"),
                js_string_value(&message),
                Attribute::all(),
            );
        }
        let event = event.build();
        if let Ok(handler) = worker.get(JsString::from(format!("on{name}")), context)
            && let Some(handler) = handler.as_function()
            && let Err(error) = handler.call(
                &JsValue::from(worker.clone()),
                &[JsValue::from(event)],
                context,
            )
        {
            with_state(|state| state.errors.push(error.to_string()));
        }
    }
    true
}
