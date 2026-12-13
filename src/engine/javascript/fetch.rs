//! `fetch`, `Response` and a minimal synchronous `XMLHttpRequest` host API.
//!
//! `fetch()` enforces CORS for cross-origin http(s) requests (default
//! `cors` mode, including a preflight for non-simple requests; see
//! [`check_cors_response`]). The `Origin` header is sent only for http(s)
//! pages. `no-cors` returns an opaque response (status 0, empty body).
//! XMLHttpRequest keeps its previous (ungated) behaviour.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::object::builtins::{AlignedVec, JsArray, JsArrayBuffer, JsPromise, JsUint8Array};
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, NativeFunction};
use url::Url;

use super::{host_error, js_string_value, string_arg, value_to_display, with_state};
use crate::networking::{HttpClient, Request};

pub(crate) fn install_globals(context: &mut Context) -> JsResult<()> {
    context.register_global_callable(
        JsString::from("fetch"),
        1,
        NativeFunction::from_fn_ptr(js_fetch),
    )?;
    let realm = context.realm().clone();
    let constructor =
        FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(js_xhr_construct))
            .name(JsString::from("XMLHttpRequest"))
            .length(0)
            .constructor(true)
            .build();
    context.register_global_property(
        JsString::from("XMLHttpRequest"),
        JsValue::from(constructor),
        Attribute::all(),
    )?;
    Ok(())
}

fn absolute_url(input: &str) -> Option<Url> {
    let base = with_state(|state| state.base_url.clone())?;
    base.join(input).ok()
}

/// JavaScript MIME type essences from the HTML spec. Module scripts fetched
/// over http(s) must carry one of these; `data:` modules are exempt because
/// they are decoded locally.
const JAVASCRIPT_MIME_TYPES: &[&str] = &[
    "application/ecmascript",
    "application/javascript",
    "application/x-ecmascript",
    "application/x-javascript",
    "text/ecmascript",
    "text/javascript",
    "text/javascript1.0",
    "text/javascript1.1",
    "text/javascript1.2",
    "text/javascript1.3",
    "text/javascript1.4",
    "text/javascript1.5",
    "text/jscript",
    "text/livescript",
    "text/x-ecmascript",
    "text/x-javascript",
];

/// Whether `mime` (already reduced to its essence by
/// [`crate::networking::Response::mime_type`], parameters stripped) names a
/// JavaScript MIME type. A missing/`None` type is not JavaScript.
pub(crate) fn is_javascript_mime(mime: Option<&str>) -> bool {
    mime.is_some_and(|mime| {
        JAVASCRIPT_MIME_TYPES.contains(&mime.trim().to_ascii_lowercase().as_str())
    })
}

/// Serialized origin of an http(s) URL, for `Origin` headers and
/// `Access-Control-Allow-Origin` comparison. `None` for non-http(s) URLs
/// (opaque origins are not serialized here).
pub(crate) fn origin_header_value(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    if origin == "null" { None } else { Some(origin) }
}

/// Local copy of the (private) `same_origin` helper in
/// `networking/client.rs`: scheme, host and effective port must all match.
pub(crate) fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether `target` is cross-origin to an http(s) `page_url`. Non-http(s)
/// pages and targets are never treated as cross-origin here, which keeps
/// offline/`data:` behaviour unchanged.
pub(crate) fn is_cross_origin(page_url: &Url, target: &Url) -> bool {
    matches!(page_url.scheme(), "http" | "https")
        && matches!(target.scheme(), "http" | "https")
        && !same_origin(page_url, target)
}

fn acao_allows(acao: &str, origin: &str, credentials_include: bool) -> bool {
    // A (non-spec) comma list is tolerated by accepting any matching token.
    acao.split(',').any(|token| {
        let token = token.trim();
        token == "*" && !credentials_include || token.eq_ignore_ascii_case(origin)
    })
}

/// Enforce the CORS response check for a cross-origin http(s) response:
/// `Access-Control-Allow-Origin` must be present and equal the page origin
/// or `*` (`*` is invalid for credentialed requests, which additionally
/// require `Access-Control-Allow-Credentials: true`). Same-origin responses
/// always pass. Returns a `TypeError`-style message on failure.
pub(crate) fn check_cors_response(
    page_url: &Url,
    response_url: &Url,
    credentials_include: bool,
    response: &crate::networking::Response,
) -> std::result::Result<(), String> {
    if !is_cross_origin(page_url, response_url) {
        return Ok(());
    }
    let Some(origin) = origin_header_value(page_url) else {
        return Ok(());
    };
    let Some(acao) = response.header("access-control-allow-origin") else {
        return Err(format!(
            "TypeError: Failed to fetch: CORS policy blocked the response from \
             `{response_url}` because the cross-origin fetch from `{origin}` has no \
             Access-Control-Allow-Origin header"
        ));
    };
    if !acao_allows(acao, &origin, credentials_include) {
        return Err(format!(
            "TypeError: Failed to fetch: CORS policy blocked the response from \
             `{response_url}` because Access-Control-Allow-Origin `{acao}` does not \
             allow origin `{origin}`"
        ));
    }
    if credentials_include
        && !response
            .header("access-control-allow-credentials")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
    {
        return Err(format!(
            "TypeError: Failed to fetch: CORS policy blocked the credentialed \
             response from `{response_url}` for origin `{origin}` because \
             Access-Control-Allow-Credentials is not `true`"
        ));
    }
    Ok(())
}

const CORS_SAFELISTED_HEADERS: &[&str] =
    &["accept", "accept-language", "content-language", "range"];

pub(crate) fn is_simple_method(method: &str) -> bool {
    matches!(
        method.trim().to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "POST"
    )
}

/// Request header names (lower-cased, de-duplicated) that are not
/// CORS-safelisted and therefore need to be listed in a preflight via
/// `Access-Control-Request-Headers`. Our own `Origin` header is excluded.
pub(crate) fn non_safelisted_headers(header_pairs: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (name, value) in header_pairs {
        let lower = name.trim().to_ascii_lowercase();
        if lower == "origin" {
            continue;
        }
        let safelisted = if CORS_SAFELISTED_HEADERS.contains(&lower.as_str()) {
            true
        } else if lower == "content-type" {
            let essence = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            matches!(
                essence.as_str(),
                "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
            )
        } else {
            false
        };
        if !safelisted && !out.contains(&lower) {
            out.push(lower);
        }
    }
    out
}

fn header_list_contains(header: Option<&str>, needle: &str, credentials_include: bool) -> bool {
    let Some(header) = header else {
        return false;
    };
    header.split(',').any(|token| {
        let token = token.trim();
        token == "*" && !credentials_include || token.eq_ignore_ascii_case(needle)
    })
}

/// Validate a CORS preflight (`OPTIONS`) response: successful status, the
/// usual origin check, `Access-Control-Allow-Methods` covering the actual
/// method and `Access-Control-Allow-Headers` covering every non-safelisted
/// request header.
pub(crate) fn check_preflight_response(
    page_url: &Url,
    request_url: &Url,
    credentials_include: bool,
    method: &str,
    requested_headers: &[String],
    response: &crate::networking::Response,
) -> std::result::Result<(), String> {
    if !response.status.is_success() {
        return Err(format!(
            "TypeError: CORS preflight request to `{request_url}` failed with \
             HTTP {}",
            response.status.as_u16()
        ));
    }
    check_cors_response(page_url, &response.url, credentials_include, response)?;
    let method = method.trim().to_ascii_uppercase();
    if !header_list_contains(
        response.header("access-control-allow-methods"),
        &method,
        credentials_include,
    ) {
        return Err(format!(
            "TypeError: CORS preflight to `{request_url}` does not allow \
             method `{method}` (Access-Control-Allow-Methods)"
        ));
    }
    for name in requested_headers {
        if !header_list_contains(
            response.header("access-control-allow-headers"),
            name,
            credentials_include,
        ) {
            return Err(format!(
                "TypeError: CORS preflight to `{request_url}` does not allow \
                 header `{name}` (Access-Control-Allow-Headers)"
            ));
        }
    }
    Ok(())
}

fn blocking_fetch(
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

pub(crate) fn fetch_text_sync(
    url: Url,
    client: Option<Arc<HttpClient>>,
) -> std::result::Result<String, String> {
    let request = Request::get(url);
    match blocking_fetch(client, request) {
        Ok(response) => Ok(String::from_utf8_lossy(&response.body).into_owned()),
        Err(error) => Err(error),
    }
}

pub(crate) fn fetch_bytes_sync(
    url: Url,
    client: Option<Arc<HttpClient>>,
) -> std::result::Result<Vec<u8>, String> {
    let request = Request::get(url);
    blocking_fetch(client, request).map(|response| response.body.to_vec())
}

/// Blocking fetch that returns the full response (status/headers/body), for
/// callers that need to apply CORS/MIME checks themselves (module loading).
/// Unlike [`fetch_text_sync`] it does not drop response metadata.
pub(crate) fn fetch_response_blocking(
    client: Option<Arc<HttpClient>>,
    request: Request,
) -> std::result::Result<crate::networking::Response, String> {
    blocking_fetch(client, request)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchMode {
    Cors,
    SameOrigin,
    NoCors,
}

// ---------------------------------------------------------------------------
// Asynchronous network tasks (fetch + async XMLHttpRequest)
//
// `fetch()` and async `XMLHttpRequest.send()` no longer block the JS thread:
// the HTTP work runs on a dedicated `nexium-network` thread (its own
// current-thread Tokio runtime) and reports back over an `mpsc` channel.
// The JS thread delivers outcomes from `process_network_tasks`, pumped from
// both `drive_event_loop` and `drain_ready` in `super` (mirroring
// `indexeddb::process_one`). Cancellation flips a `tokio::sync::watch`
// flag; the worker `select!`s on it against the fetch future, so aborting
// drops the in-flight request instead of merely ignoring its result.
// ---------------------------------------------------------------------------

pub(crate) enum NetworkOutcome {
    Response(crate::networking::Response),
    Error(String),
    Aborted,
    Timeout,
}

pub(crate) enum NetworkTaskKind {
    Fetch {
        resolvers: ResolvingFunctions,
        opaque: bool,
    },
    Xhr {
        object: JsObject,
        response_type: String,
        deadline: Option<Instant>,
    },
}

pub(crate) struct NetworkTask {
    pub id: u64,
    pub kind: NetworkTaskKind,
    pub receiver: mpsc::Receiver<NetworkOutcome>,
    pub cancel_tx: tokio::sync::watch::Sender<bool>,
    pub cancelled: bool,
    pub signal_id: Option<u64>,
    pub signal: Option<JsObject>,
}

impl NetworkTask {
    fn cancel(&mut self) {
        self.cancelled = true;
        let _ = self.cancel_tx.send(true);
    }
}

/// Spawn `work` on a fresh thread/runtime; returns the completion receiver
/// and the cancellation sender. A failed thread spawn surfaces as a channel
/// disconnect, which the pump reports as an error outcome.
fn spawn_network_work<F>(
    work: F,
) -> (
    mpsc::Receiver<NetworkOutcome>,
    tokio::sync::watch::Sender<bool>,
)
where
    F: std::future::Future<Output = std::result::Result<crate::networking::Response, String>>
        + Send
        + 'static,
{
    let (tx, rx) = mpsc::channel();
    let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
    let spawned = std::thread::Builder::new()
        .name("nexium-network".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let runtime = match runtime {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = tx.send(NetworkOutcome::Error(format!("network runtime: {error}")));
                    return;
                }
            };
            runtime.block_on(async move {
                tokio::select! {
                    biased;
                    _ = cancel_rx.wait_for(|value| *value) => {
                        let _ = tx.send(NetworkOutcome::Aborted);
                    }
                    result = work => {
                        let _ = tx.send(match result {
                            Ok(response) => NetworkOutcome::Response(response),
                            Err(error) => NetworkOutcome::Error(error),
                        });
                    }
                }
            });
        });
    if spawned.is_err() {
        // `tx` was dropped with the failed closure: the receiver observes a
        // disconnect and the pump fails the task.
    }
    (rx, cancel_tx)
}

/// A completion channel preloaded with `outcome` (no worker thread), used
/// for async XHR sends without a network client.
fn immediate_network_outcome(
    outcome: NetworkOutcome,
) -> (
    mpsc::Receiver<NetworkOutcome>,
    tokio::sync::watch::Sender<bool>,
) {
    let (tx, rx) = mpsc::channel();
    let _ = tx.send(outcome);
    let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(false);
    (rx, cancel_tx)
}

fn register_network_task(
    kind: NetworkTaskKind,
    receiver: mpsc::Receiver<NetworkOutcome>,
    cancel_tx: tokio::sync::watch::Sender<bool>,
    signal_id: Option<u64>,
    signal: Option<JsObject>,
) -> u64 {
    with_state(|state| {
        let id = state.next_network_id;
        state.next_network_id += 1;
        state.network_tasks.push(NetworkTask {
            id,
            kind,
            receiver,
            cancel_tx,
            cancelled: false,
            signal_id,
            signal,
        });
        id
    })
    .unwrap_or(0)
}

fn extract_network_task(id: u64) -> Option<NetworkTask> {
    with_state(|state| {
        state
            .network_tasks
            .iter()
            .position(|task| task.id == id)
            .map(|index| state.network_tasks.remove(index))
    })
    .flatten()
}

pub(crate) fn has_pending_network_tasks() -> bool {
    with_state(|state| !state.network_tasks.is_empty()).unwrap_or(false)
}

/// Cancel every pending task bound to `signal_id` (called from
/// `AbortController.abort()`), rejecting fetch promises with `AbortError`.
pub(crate) fn abort_signal_tasks(context: &mut Context, signal_id: u64) {
    let ids: Vec<u64> = with_state(|state| {
        state
            .network_tasks
            .iter()
            .filter(|task| task.signal_id == Some(signal_id))
            .map(|task| task.id)
            .collect()
    })
    .unwrap_or_default();
    for id in ids {
        if let Some(mut task) = extract_network_task(id) {
            task.cancel();
            deliver_aborted_task(task, context);
        }
    }
}

fn deliver_aborted_task(task: NetworkTask, context: &mut Context) {
    match task.kind {
        NetworkTaskKind::Fetch { resolvers, .. } => {
            let _ = resolvers.reject.call(
                &JsValue::undefined(),
                &[js_string_value("AbortError: the operation was aborted")],
                context,
            );
        }
        NetworkTaskKind::Xhr { object, .. } => xhr_aborted_finish(&object, context),
    }
}

/// Take the next task with a ready outcome (or an expired XHR deadline).
fn extract_ready_task() -> Option<(NetworkTask, NetworkOutcome)> {
    with_state(|state| {
        let mut index = 0;
        while index < state.network_tasks.len() {
            let timed_out = match &state.network_tasks[index].kind {
                NetworkTaskKind::Xhr {
                    deadline: Some(deadline),
                    ..
                } => Instant::now() >= *deadline,
                _ => false,
            };
            match state.network_tasks[index].receiver.try_recv() {
                Ok(outcome) => {
                    let task = state.network_tasks.remove(index);
                    return Some((task, outcome));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let task = state.network_tasks.remove(index);
                    return Some((
                        task,
                        NetworkOutcome::Error("network thread panicked".to_owned()),
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if timed_out {
                        let mut task = state.network_tasks.remove(index);
                        task.cancel();
                        return Some((task, NetworkOutcome::Timeout));
                    }
                    index += 1;
                }
            }
        }
        None
    })
    .flatten()
}

/// Pump completion of pending fetch/XHR tasks. Returns `true` when at least
/// one task settled, so callers keep looping (microtasks/observers run on
/// the next iteration). Also polls each task's `AbortSignal`: a signal
/// flipped to aborted by plain property assignment cancels its task even
/// though the controller path cancels eagerly in `abort_signal_tasks`.
pub(crate) fn process_network_tasks(context: &mut Context) -> bool {
    let mut progressed = false;
    let signals: Vec<(u64, JsObject)> = with_state(|state| {
        state
            .network_tasks
            .iter()
            .filter_map(|task| task.signal.clone().map(|signal| (task.id, signal)))
            .collect()
    })
    .unwrap_or_default();
    for (id, signal) in signals {
        if super::webapi::signal_is_aborted(&signal, context)
            && let Some(mut task) = extract_network_task(id)
        {
            task.cancel();
            deliver_aborted_task(task, context);
            progressed = true;
        }
    }
    while let Some((mut task, outcome)) = extract_ready_task() {
        progressed = true;
        if matches!(outcome, NetworkOutcome::Aborted) {
            task.cancel();
        }
        deliver_network_task(task, outcome, context);
    }
    progressed
}

fn deliver_network_task(task: NetworkTask, outcome: NetworkOutcome, context: &mut Context) {
    let cancelled = task.cancelled;
    let signal_aborted = task
        .signal
        .as_ref()
        .is_some_and(|signal| super::webapi::signal_is_aborted(signal, context));
    match task.kind {
        NetworkTaskKind::Fetch { resolvers, opaque } => {
            if cancelled || signal_aborted || matches!(outcome, NetworkOutcome::Aborted) {
                let _ = resolvers.reject.call(
                    &JsValue::undefined(),
                    &[js_string_value("AbortError: the operation was aborted")],
                    context,
                );
                return;
            }
            match outcome {
                NetworkOutcome::Response(response) => {
                    match build_response(&response, context, opaque) {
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
                    }
                }
                NetworkOutcome::Error(error) => {
                    let _ = resolvers.reject.call(
                        &JsValue::undefined(),
                        &[js_string_value(&error)],
                        context,
                    );
                }
                NetworkOutcome::Timeout => {
                    let _ = resolvers.reject.call(
                        &JsValue::undefined(),
                        &[js_string_value("AbortError: the operation was aborted")],
                        context,
                    );
                }
                NetworkOutcome::Aborted => {}
            }
        }
        NetworkTaskKind::Xhr {
            object,
            response_type,
            ..
        } => deliver_xhr_outcome(&object, &response_type, outcome, cancelled, context),
    }
}

fn xhr_set(object: &JsObject, key: &str, value: JsValue, context: &mut Context) {
    let _ = object.set(JsString::from(key), value, false, context);
}

fn xhr_fire(object: &JsObject, handler: &str, context: &mut Context) {
    if let Ok(value) = object.get(JsString::from(handler), context)
        && let Some(function) = value.as_function()
    {
        let _ = function.call(&JsValue::from(object.clone()), &[], context);
    }
}

fn xhr_change_state(object: &JsObject, state: f64, context: &mut Context) {
    xhr_set(object, "readyState", JsValue::from(state), context);
    xhr_fire(object, "onreadystatechange", context);
}

fn xhr_aborted_finish(object: &JsObject, context: &mut Context) {
    xhr_set(object, "readyState", JsValue::from(0.0), context);
    xhr_set(object, "status", JsValue::from(0.0), context);
    xhr_set(object, "responseText", js_string_value(""), context);
    xhr_set(object, "response", js_string_value(""), context);
    xhr_fire(object, "onabort", context);
}

/// Cancel the pending async XHR task `id` (if any) and run its abort
/// finish. Returns whether a task was cancelled.
fn cancel_xhr_task(context: &mut Context, object: &JsObject, id: u64) -> bool {
    let Some(mut task) = extract_network_task(id) else {
        return false;
    };
    task.cancel();
    xhr_aborted_finish(object, context);
    true
}

fn deliver_xhr_outcome(
    object: &JsObject,
    response_type: &str,
    outcome: NetworkOutcome,
    cancelled: bool,
    context: &mut Context,
) {
    if cancelled || matches!(outcome, NetworkOutcome::Aborted) {
        xhr_aborted_finish(object, context);
        return;
    }
    match outcome {
        NetworkOutcome::Response(response) => {
            let text = String::from_utf8_lossy(&response.body).into_owned();
            let content_type = response.mime_type().unwrap_or_default();
            // Headers are available once the (buffered) response lands.
            xhr_change_state(object, 2.0, context);
            xhr_set(
                object,
                "status",
                JsValue::from(response.status.as_u16() as f64),
                context,
            );
            xhr_set(object, "responseText", js_string_value(&text), context);
            let response_value =
                xhr_response_value(response_type, &response.body, &text, &content_type, context);
            xhr_set(object, "response", response_value, context);
            xhr_change_state(object, 4.0, context);
            xhr_fire(object, "onload", context);
        }
        NetworkOutcome::Error(_error) => {
            xhr_set(object, "status", JsValue::from(0.0), context);
            xhr_set(object, "responseText", js_string_value(""), context);
            xhr_set(object, "response", js_string_value(""), context);
            xhr_change_state(object, 4.0, context);
            xhr_fire(object, "onerror", context);
        }
        NetworkOutcome::Timeout => {
            xhr_set(object, "status", JsValue::from(0.0), context);
            xhr_set(object, "responseText", js_string_value(""), context);
            xhr_set(object, "response", js_string_value(""), context);
            xhr_change_state(object, 4.0, context);
            xhr_fire(object, "ontimeout", context);
        }
        NetworkOutcome::Aborted => xhr_aborted_finish(object, context),
    }
}

fn xhr_response_value(
    response_type: &str,
    body: &[u8],
    text: &str,
    content_type: &str,
    context: &mut Context,
) -> JsValue {
    match response_type {
        "json" => match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(value) => json_to_js(&value, context),
            Err(_) => JsValue::null(),
        },
        "arraybuffer" => {
            let block = AlignedVec::from_iter(0, body.iter().copied());
            JsArrayBuffer::from_byte_block(block, context)
                .map(JsValue::from)
                .unwrap_or_else(|_| js_string_value(text))
        }
        "blob" => super::webapi::build_blob(body.to_vec(), content_type, context)
            .map(JsValue::from)
            .unwrap_or_else(|_| js_string_value(text)),
        _ => js_string_value(text),
    }
}

fn extract_header_pairs(value: &JsValue, context: &mut Context) -> Vec<(String, String)> {
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let headers_object = object
        .get(JsString::from(super::webapi::HEADERS_KEY), context)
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

/// Convert a fetch/XHR body value into bytes. `FormData` bodies are encoded as
/// `multipart/form-data` and contribute a matching `Content-Type` header
/// (unless the caller explicitly supplied one).
fn body_bytes(
    value: &JsValue,
    header_pairs: &mut Vec<(String, String)>,
    context: &mut Context,
) -> Vec<u8> {
    if let Some((bytes, content_type)) = super::webapi::form_data_multipart(value, context) {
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

fn rejected_promise(message: &str, context: &mut Context) -> JsResult<JsValue> {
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

fn js_fetch(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut input = string_arg(args, 0, context);
    let mut method = "GET".to_owned();
    let mut body: Vec<u8> = Vec::new();
    let mut header_pairs: Vec<(String, String)> = Vec::new();
    let mut signal_object: Option<JsObject> = None;
    // `fetch` init members. The `Request` constructor in webapi.rs does not
    // store mode/credentials, so init-object values are the primary source;
    // a `Request` object's own `mode`/`credentials` properties (if set) are
    // honoured as a fallback.
    let mut mode_text = "cors".to_owned();
    let mut credentials_text = "same-origin".to_owned();

    if let Some(object) = args.first().and_then(JsValue::as_object) {
        let is_request = object
            .get(JsString::from(super::webapi::REQUEST_KEY), context)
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
            if let Ok(value) = object.get(JsString::from(super::webapi::HEADERS_KEY), context) {
                header_pairs = extract_header_pairs(&value, context);
            }
            // The body is processed last: a FormData body adds its generated
            // Content-Type to `header_pairs` without clobbering supplied
            // headers.
            if let Ok(value) = object.get(JsString::from("__nexium_body"), context)
                && !value.is_null_or_undefined()
            {
                body = body_bytes(&value, &mut header_pairs, context);
            }
            if let Ok(value) = object.get(JsString::from("__nexium_signal"), context)
                && let Some(signal) = value.as_object()
            {
                signal_object = Some(signal.clone());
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
            let pairs = extract_header_pairs(&headers, context);
            if !pairs.is_empty() {
                header_pairs = pairs;
            }
        }
        if let Ok(value) = options.get(JsString::from("body"), context)
            && !value.is_null_or_undefined()
        {
            body = body_bytes(&value, &mut header_pairs, context);
        }
        if let Ok(signal) = options.get(JsString::from("signal"), context)
            && let Some(signal) = signal.as_object()
        {
            signal_object = Some(signal.clone());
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

    // Stamp the signal with a stable host id (unless already aborted) so a
    // later `abort()` can find and cancel this task; an already-aborted
    // signal rejects before any dispatch, as before.
    let (signal_id, aborted) = match &signal_object {
        Some(signal) => {
            let aborted = super::webapi::signal_is_aborted(signal, context);
            let id = if aborted {
                super::webapi::signal_id_of(signal, context)
            } else {
                Some(super::webapi::signal_id_for(signal, context))
            };
            (id, aborted)
        }
        None => (None, false),
    };
    if aborted {
        return rejected_promise("AbortError: the operation was aborted", context);
    }

    let Some(input) = input else {
        return rejected_promise("fetch requires a URL", context);
    };
    let Some(url) = absolute_url(&input) else {
        return Err(host_error(format!("invalid fetch URL: {input}")));
    };
    let client = with_state(|state| state.client.clone()).flatten();
    let page_url = with_state(|state| state.base_url.clone());
    let origin = page_url.as_ref().and_then(origin_header_value);
    let mode = match mode_text.trim().to_ascii_lowercase().as_str() {
        "cors" => FetchMode::Cors,
        "same-origin" => FetchMode::SameOrigin,
        "no-cors" => FetchMode::NoCors,
        other => {
            return rejected_promise(
                &format!(
                    "TypeError: fetch mode `{other}` is not supported \
                     (expected \"cors\", \"same-origin\" or \"no-cors\")"
                ),
                context,
            );
        }
    };
    // Only `credentials: "include"` changes the CORS check (`*` becomes
    // invalid and `Access-Control-Allow-Credentials: true` is required);
    // `omit`/`same-origin` (and unrecognised values) use the plain check.
    let credentials_include = credentials_text.trim().eq_ignore_ascii_case("include");

    let cross_origin = page_url
        .as_ref()
        .is_some_and(|page| is_cross_origin(page, &url));
    // `same-origin` mode is a purely local gate: reject without dispatching.
    if mode == FetchMode::SameOrigin && cross_origin {
        return rejected_promise(
            &format!(
                "TypeError: Failed to fetch `{url}`: fetch mode \
                 \"same-origin\" requires a same-origin URL"
            ),
            context,
        );
    }
    let Some(client) = client else {
        return rejected_promise("fetch is unavailable without a network client", context);
    };

    // CORS preflight for non-simple cross-origin `cors` requests:
    // non-simple method or non-safelisted headers. Simple requests
    // (the common case) skip this. The preflight request itself is built
    // here; it is sent (and validated) by the worker thread.
    let preflight = if mode == FetchMode::Cors && cross_origin {
        let requested_headers = non_safelisted_headers(&header_pairs);
        if !is_simple_method(&method) || !requested_headers.is_empty() {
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
            Some((preflight, requested_headers))
        } else {
            None
        }
    } else {
        None
    };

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
    // `Origin` is only sent for http(s) pages (see
    // `origin_header_value`) and never overrides a caller-supplied one.
    if let Some(origin_value) = &origin
        && !request.headers.contains_key(hyper::header::ORIGIN)
        && let Ok(value) = hyper::header::HeaderValue::from_str(origin_value)
    {
        request
            .headers
            .insert(hyper::header::HeaderName::from_static("origin"), value);
    }

    // Dispatch off the JS thread: preflight (when required), the actual
    // request, then the CORS/mode response gate — all on the worker, so
    // the JS thread returns the pending promise immediately. Aborting the
    // signal flips the watch flag and drops this future mid-flight.
    let opaque = mode == FetchMode::NoCors;
    let work_client = client.clone();
    let work_page_url = page_url.clone();
    let work_url = url.clone();
    let work_method = method.clone();
    let work = async move {
        if let Some((preflight_request, requested_headers)) = preflight {
            match work_client.fetch(preflight_request).await {
                Ok(preflight_response) => {
                    if let Some(page) = &work_page_url {
                        check_preflight_response(
                            page,
                            &work_url,
                            credentials_include,
                            &work_method,
                            &requested_headers,
                            &preflight_response,
                        )?;
                    }
                }
                Err(error) => {
                    return Err(format!(
                        "TypeError: CORS preflight request to `{work_url}` failed: {error}"
                    ));
                }
            }
        }
        let response = work_client
            .fetch(request)
            .await
            .map_err(|error| error.to_string())?;
        match mode {
            // `no-cors` is supported trivially: the actual response is
            // hidden behind an opaque response (status 0, empty
            // body/headers) at delivery time.
            FetchMode::NoCors => Ok(response),
            FetchMode::Cors => {
                if let Some(page) = &work_page_url {
                    check_cors_response(page, &response.url, credentials_include, &response)?;
                }
                Ok(response)
            }
            FetchMode::SameOrigin => {
                if work_page_url
                    .as_ref()
                    .is_some_and(|page| is_cross_origin(page, &response.url))
                {
                    Err(format!(
                        "TypeError: Failed to fetch `{work_url}`: fetch mode \
                         \"same-origin\" requires a same-origin URL"
                    ))
                } else {
                    Ok(response)
                }
            }
        }
    };
    let (receiver, cancel_tx) = spawn_network_work(work);
    let (promise, resolvers) = JsPromise::new_pending(context);
    register_network_task(
        NetworkTaskKind::Fetch { resolvers, opaque },
        receiver,
        cancel_tx,
        signal_id,
        signal_object,
    );
    Ok(promise.into())
}

fn build_response(
    response: &crate::networking::Response,
    context: &mut Context,
    opaque: bool,
) -> JsResult<JsObject> {
    // The body is buffered exactly once: exact bytes are kept for
    // `arrayBuffer()`/`blob()`/`body`, and a lossy UTF-8 view derived for
    // the historical `__nexium_body` string used by `text()`/`json()`.
    let bytes: Vec<u8> = if opaque {
        Vec::new()
    } else {
        response.body.to_vec()
    };
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let content_type = if opaque {
        String::new()
    } else {
        response.mime_type().unwrap_or_default()
    };
    let realm = context.realm().clone();
    let headers_object = {
        let mut get_headers = ObjectInitializer::new(context);
        get_headers.property(
            JsString::from("get"),
            NativeFunction::from_fn_ptr(js_headers_get).to_js_function(&realm),
            Attribute::all(),
        );
        get_headers.build()
    };
    if !opaque {
        for (name, value) in response.headers.iter() {
            if let Ok(value) = value.to_str() {
                let _ = headers_object.set(
                    JsString::from(name.as_str().to_ascii_lowercase()),
                    js_string_value(value),
                    false,
                    context,
                );
            }
        }
    }

    let bytes_value = bytes_to_js_array(&bytes, context)?;
    let body_stream = build_body_stream(&bytes, context)?;

    // Opaque (`no-cors`) responses expose no status, URL, headers or body.
    let status = if opaque { 0 } else { response.status.as_u16() };
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("ok"),
            JsValue::from(!opaque && response.status.is_success()),
            Attribute::all(),
        )
        .property(
            JsString::from("status"),
            JsValue::from(status as f64),
            Attribute::all(),
        )
        .property(
            JsString::from("statusText"),
            js_string_value(if opaque {
                ""
            } else {
                response.status.canonical_reason().unwrap_or("")
            }),
            Attribute::all(),
        )
        .property(
            JsString::from("url"),
            js_string_value(if opaque { "" } else { response.url.as_str() }),
            Attribute::all(),
        )
        .property(
            JsString::from("redirected"),
            JsValue::from(!opaque && !response.redirects.is_empty()),
            Attribute::all(),
        )
        .property(
            JsString::from("headers"),
            JsValue::from(headers_object),
            Attribute::all(),
        )
        .property(
            JsString::from("__nexium_body"),
            js_string_value(&body),
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_body_bytes"),
            bytes_value,
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_content_type"),
            js_string_value(&content_type),
            Attribute::empty(),
        )
        .property(
            JsString::from("body"),
            JsValue::from(body_stream),
            Attribute::all(),
        );
    for (name, function) in [
        ("text", NativeFunction::from_fn_ptr(js_response_text)),
        ("json", NativeFunction::from_fn_ptr(js_response_json)),
        (
            "arrayBuffer",
            NativeFunction::from_fn_ptr(js_response_array_buffer),
        ),
        ("blob", NativeFunction::from_fn_ptr(js_response_blob)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(object.build())
}

fn js_headers_get(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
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

fn response_body(this: &JsValue, context: &mut Context) -> Option<String> {
    let object = this.as_object()?;
    object
        .get(JsString::from("__nexium_body"), context)
        .ok()
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
}

pub(crate) fn settled_promise_value(value: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let promise = JsPromise::new(
        move |resolvers, context| {
            let _ = resolvers.resolve.call(
                &JsValue::undefined(),
                std::slice::from_ref(&value),
                context,
            );
            Ok(JsValue::undefined())
        },
        context,
    )?;
    Ok(promise.into())
}

fn js_response_text(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let body = response_body(this, context).unwrap_or_default();
    settled_promise_value(js_string_value(&body), context)
}

fn js_response_json(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let body = response_body(this, context).unwrap_or_default();
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(value) => settled_promise_value(json_to_js(&value, context), context),
        Err(error) => {
            let promise = JsPromise::new(
                move |resolvers, context| {
                    let _ = resolvers.reject.call(
                        &JsValue::undefined(),
                        &[js_string_value(&format!("invalid JSON: {error}"))],
                        context,
                    );
                    Ok(JsValue::undefined())
                },
                context,
            )?;
            Ok(promise.into())
        }
    }
}

/// Bytes stored as a plain JS array of numbers (the same representation
/// `Blob` uses for `__nexium_bytes`).
fn bytes_to_js_array(bytes: &[u8], context: &mut Context) -> JsResult<JsValue> {
    let array = JsArray::new(context)?;
    for byte in bytes {
        array.push(JsValue::from(*byte as f64), context)?;
    }
    Ok(JsValue::from(array))
}

fn js_value_to_bytes(value: &JsValue, context: &mut Context) -> Vec<u8> {
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    if let Ok(array) = JsUint8Array::from_object(object.clone())
        && let Ok(bytes) = array.to_vec(context)
        && !bytes.is_empty()
    {
        return bytes;
    }
    let length = object
        .get(JsString::from("length"), context)
        .ok()
        .and_then(|value| value.as_number())
        .unwrap_or(0.0) as usize;
    let mut bytes = Vec::with_capacity(length);
    for index in 0..length {
        match object
            .get(index, context)
            .ok()
            .and_then(|value| value.as_number())
        {
            Some(byte) => bytes.push(byte as u8),
            None => return Vec::new(),
        }
    }
    bytes
}

/// Exact buffered body bytes of a `Response` object (empty for opaque
/// responses and for foreign receivers).
fn response_bytes(this: &JsValue, context: &mut Context) -> Vec<u8> {
    let Some(object) = this.as_object() else {
        return Vec::new();
    };
    let Ok(value) = object.get(JsString::from("__nexium_body_bytes"), context) else {
        return Vec::new();
    };
    js_value_to_bytes(&value, context)
}

fn js_response_array_buffer(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let bytes = response_bytes(this, context);
    let block = AlignedVec::from_iter(0, bytes);
    let buffer = JsArrayBuffer::from_byte_block(block, context)?;
    settled_promise_value(JsValue::from(buffer), context)
}

fn js_response_blob(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = response_bytes(this, context);
    let content_type = this
        .as_object()
        .and_then(|object| {
            object
                .get(JsString::from("__nexium_content_type"), context)
                .ok()
        })
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    let blob = super::webapi::build_blob(bytes, &content_type, context)?;
    settled_promise_value(JsValue::from(blob), context)
}

/// `Response.body`: a buffered-body stream. `getReader()` returns a reader
/// whose first `read()` resolves with the full buffer as a `Uint8Array`
/// (`done: false`) and later reads resolve `done: true`. There is no
/// incremental network streaming: the response is already fully buffered.
fn build_body_stream(bytes: &[u8], context: &mut Context) -> JsResult<JsObject> {
    let bytes_value = bytes_to_js_array(bytes, context)?;
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    // `getReader` runs with the stream as `this`, so the bytes live here
    // under the same hidden key `response_bytes` reads.
    object
        .property(
            JsString::from("__nexium_body_bytes"),
            bytes_value,
            Attribute::empty(),
        )
        .property(
            JsString::from("getReader"),
            NativeFunction::from_fn_ptr(js_body_get_reader).to_js_function(&realm),
            Attribute::all(),
        );
    Ok(object.build())
}

fn js_body_get_reader(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let bytes = response_bytes(this, context);
    let bytes_value = bytes_to_js_array(&bytes, context)?;
    let realm = context.realm().clone();
    let mut reader = ObjectInitializer::new(context);
    reader
        .property(
            JsString::from("__nexium_reader_bytes"),
            bytes_value,
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_reader_done"),
            JsValue::from(false),
            Attribute::empty(),
        );
    for (name, function) in [
        ("read", NativeFunction::from_fn_ptr(js_reader_read)),
        ("cancel", NativeFunction::from_fn_ptr(js_reader_cancel)),
    ] {
        reader.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(JsValue::from(reader.build()))
}

fn reader_bytes(this: &JsValue, context: &mut Context) -> Vec<u8> {
    let Some(object) = this.as_object() else {
        return Vec::new();
    };
    let Ok(value) = object.get(JsString::from("__nexium_reader_bytes"), context) else {
        return Vec::new();
    };
    js_value_to_bytes(&value, context)
}

fn reader_result(done: bool, value: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("done"),
            JsValue::from(done),
            Attribute::all(),
        )
        .property(JsString::from("value"), value, Attribute::all());
    settled_promise_value(JsValue::from(object.build()), context)
}

fn js_reader_read(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return reader_result(true, JsValue::undefined(), context);
    };
    let done = object
        .get(JsString::from("__nexium_reader_done"), context)
        .ok()
        .and_then(|value| value.as_boolean())
        .unwrap_or(true);
    if done {
        return reader_result(true, JsValue::undefined(), context);
    }
    let _ = object.set(
        JsString::from("__nexium_reader_done"),
        JsValue::from(true),
        false,
        context,
    );
    let bytes = reader_bytes(this, context);
    let value = JsValue::from(JsUint8Array::from_iter(bytes, context)?);
    reader_result(false, value, context)
}

fn js_reader_cancel(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(object) = this.as_object() {
        let _ = object.set(
            JsString::from("__nexium_reader_done"),
            JsValue::from(true),
            false,
            context,
        );
    }
    settled_promise_value(JsValue::undefined(), context)
}

fn json_to_js(value: &serde_json::Value, context: &mut Context) -> JsValue {
    match value {
        serde_json::Value::Null => JsValue::null(),
        serde_json::Value::Bool(value) => JsValue::from(*value),
        serde_json::Value::Number(value) => JsValue::from(value.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(value) => js_string_value(value),
        serde_json::Value::Array(values) => {
            let array = JsArray::new(context).ok();
            if let Some(array) = array {
                for value in values {
                    let _ = array.push(json_to_js(value, context), context);
                }
                JsValue::from(array)
            } else {
                JsValue::null()
            }
        }
        serde_json::Value::Object(map) => {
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

fn js_xhr_construct(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("readyState"),
            JsValue::from(0.0),
            Attribute::all(),
        )
        .property(
            JsString::from("status"),
            JsValue::from(0.0),
            Attribute::all(),
        )
        .property(
            JsString::from("responseText"),
            js_string_value(""),
            Attribute::all(),
        )
        .property(JsString::from("onload"), JsValue::null(), Attribute::all())
        .property(JsString::from("onerror"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("onreadystatechange"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(JsString::from("onabort"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("ontimeout"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(
            JsString::from("responseType"),
            js_string_value(""),
            Attribute::all(),
        )
        .property(
            JsString::from("response"),
            js_string_value(""),
            Attribute::all(),
        )
        .property(
            JsString::from("timeout"),
            JsValue::from(0.0),
            Attribute::all(),
        )
        .property(
            JsString::from("UNSENT"),
            JsValue::from(0.0),
            Attribute::all(),
        )
        .property(
            JsString::from("OPENED"),
            JsValue::from(1.0),
            Attribute::all(),
        )
        .property(
            JsString::from("HEADERS_RECEIVED"),
            JsValue::from(2.0),
            Attribute::all(),
        )
        .property(
            JsString::from("LOADING"),
            JsValue::from(3.0),
            Attribute::all(),
        )
        .property(JsString::from("DONE"), JsValue::from(4.0), Attribute::all())
        .property(
            JsString::from("__nexium_async"),
            JsValue::from(true),
            Attribute::WRITABLE,
        )
        .property(
            JsString::from("__nexium_method"),
            js_string_value("GET"),
            Attribute::WRITABLE,
        )
        .property(
            JsString::from("__nexium_url"),
            js_string_value(""),
            Attribute::WRITABLE,
        );
    for (name, function) in [
        ("open", NativeFunction::from_fn_ptr(js_xhr_open)),
        (
            "setRequestHeader",
            NativeFunction::from_fn_ptr(js_xhr_set_request_header),
        ),
        ("send", NativeFunction::from_fn_ptr(js_xhr_send)),
        ("abort", NativeFunction::from_fn_ptr(js_xhr_abort)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let xhr = object.build();
    xhr.set(
        JsString::from("__nexium_headers"),
        JsValue::from(ObjectInitializer::new(context).build()),
        false,
        context,
    )?;
    Ok(JsValue::from(xhr))
}

fn js_xhr_open(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let Some(method) = string_arg(args, 0, context) else {
        return Ok(JsValue::undefined());
    };
    let Some(url) = string_arg(args, 1, context) else {
        return Ok(JsValue::undefined());
    };
    // Third argument: async flag, defaulting to true per spec.
    let asynchronous = args.get(2).and_then(JsValue::as_boolean).unwrap_or(true);
    let _ = object.set(
        JsString::from("__nexium_method"),
        js_string_value(&method),
        false,
        context,
    );
    let _ = object.set(
        JsString::from("__nexium_url"),
        js_string_value(&url),
        false,
        context,
    );
    let _ = object.set(
        JsString::from("__nexium_async"),
        JsValue::from(asynchronous),
        false,
        context,
    );
    let _ = object.set(
        JsString::from("readyState"),
        JsValue::from(1.0),
        false,
        context,
    );
    // Async opens announce OPENED; the synchronous path keeps its legacy
    // silent open (readystatechange first fires from send()).
    if asynchronous {
        xhr_fire(&object, "onreadystatechange", context);
    }
    Ok(JsValue::undefined())
}

fn js_xhr_set_request_header(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let (Some(name), Some(value)) = (string_arg(args, 0, context), string_arg(args, 1, context))
    else {
        return Ok(JsValue::undefined());
    };
    if let Ok(headers_value) = object.get(JsString::from("__nexium_headers"), context)
        && let Some(headers) = headers_value.as_object()
    {
        let _ = headers.set(
            JsString::from(name.to_ascii_lowercase()),
            js_string_value(&value),
            false,
            context,
        );
    }
    Ok(JsValue::undefined())
}

fn js_xhr_send(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let method = object
        .get(JsString::from("__nexium_method"), context)
        .ok()
        .map(|value| value_to_display(&value, context))
        .unwrap_or_else(|| "GET".to_owned());
    let url_text = object
        .get(JsString::from("__nexium_url"), context)
        .ok()
        .map(|value| value_to_display(&value, context))
        .unwrap_or_default();
    let Some(url) = absolute_url(&url_text) else {
        return Ok(JsValue::undefined());
    };
    let mut generated_headers: Vec<(String, String)> = Vec::new();
    let body = args
        .first()
        .filter(|value| !value.is_null_or_undefined())
        .map(|value| body_bytes(value, &mut generated_headers, context))
        .unwrap_or_default();
    let mut request = Request::new(
        hyper::Method::from_bytes(method.as_bytes()).unwrap_or(hyper::Method::GET),
        url,
    )
    .body(body);
    if let Ok(headers_value) = object.get(JsString::from("__nexium_headers"), context)
        && let Some(headers) = headers_value.as_object()
        && let Ok(keys) = headers.own_property_keys(context)
    {
        for key in keys {
            if let boa_engine::property::PropertyKey::String(name) = key {
                let name = name.to_std_string_escaped();
                if let Ok(value) = headers.get(JsString::from(name.clone()), context) {
                    let value = value_to_display(&value, context);
                    if let (Ok(header), Ok(header_value)) = (
                        hyper::header::HeaderName::from_bytes(name.as_bytes()),
                        hyper::header::HeaderValue::from_str(&value),
                    ) {
                        request.headers.insert(header, header_value);
                    }
                }
            }
        }
    }
    for (name, value) in generated_headers {
        if !request.headers.contains_key(name.as_str()) {
            if let (Ok(header), Ok(header_value)) = (
                hyper::header::HeaderName::from_bytes(name.as_bytes()),
                hyper::header::HeaderValue::from_str(&value),
            ) {
                request.headers.insert(header, header_value);
            }
        }
    }
    // Legacy synchronous mode (`async === false` in `open`): block exactly
    // as before, except that a network failure now fires `onerror` instead
    // of `onload` with status 0.
    let asynchronous = object
        .get(JsString::from("__nexium_async"), context)
        .ok()
        .and_then(|value| value.as_boolean())
        .unwrap_or(true);
    let client = with_state(|state| state.client.clone()).flatten();
    if !asynchronous {
        let result = blocking_fetch(client, request);
        let (status, text, succeeded) = match result {
            Ok(response) => (
                response.status.as_u16() as f64,
                String::from_utf8_lossy(&response.body).into_owned(),
                true,
            ),
            Err(_) => (0.0, String::new(), false),
        };
        let _ = object.set(
            JsString::from("readyState"),
            JsValue::from(4.0),
            false,
            context,
        );
        let _ = object.set(
            JsString::from("status"),
            JsValue::from(status),
            false,
            context,
        );
        let _ = object.set(
            JsString::from("responseText"),
            js_string_value(&text),
            false,
            context,
        );
        let _ = object.set(
            JsString::from("response"),
            js_string_value(&text),
            false,
            context,
        );
        xhr_fire(&object, "onreadystatechange", context);
        xhr_fire(
            &object,
            if succeeded { "onload" } else { "onerror" },
            context,
        );
        return Ok(JsValue::undefined());
    }

    // Async mode: dispatch on the network worker and return immediately;
    // `process_network_tasks` drives readyState 2 → 4 and the load/error/
    // timeout/abort handlers when the buffered response lands.
    let response_type = object
        .get(JsString::from("responseType"), context)
        .ok()
        .map(|value| value_to_display(&value, context))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let timeout_ms = object
        .get(JsString::from("timeout"), context)
        .ok()
        .and_then(|value| value.as_number())
        .unwrap_or(0.0);
    let deadline = if timeout_ms > 0.0 {
        Some(Instant::now() + std::time::Duration::from_millis(timeout_ms as u64))
    } else {
        None
    };
    let (receiver, cancel_tx) = match client {
        Some(client) => {
            let work = async move {
                client
                    .fetch(request)
                    .await
                    .map_err(|error| error.to_string())
            };
            spawn_network_work(work)
        }
        None => immediate_network_outcome(NetworkOutcome::Error(
            "fetch is unavailable without a network client".to_owned(),
        )),
    };
    let task_id = register_network_task(
        NetworkTaskKind::Xhr {
            object: object.clone(),
            response_type,
            deadline,
        },
        receiver,
        cancel_tx,
        None,
        None,
    );
    let _ = object.set(
        JsString::from("__nexium_task_id"),
        JsValue::from(task_id as f64),
        false,
        context,
    );
    Ok(JsValue::undefined())
}

fn js_xhr_abort(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let task_id = object
        .get(JsString::from("__nexium_task_id"), context)
        .ok()
        .and_then(|value| value.as_number())
        .map(|value| value as u64);
    if let Some(task_id) = task_id {
        // Cancels the in-flight worker future, sets readyState 0 and fires
        // `onabort`; late completions are dropped with the extracted task.
        cancel_xhr_task(context, &object, task_id);
    }
    Ok(JsValue::undefined())
}
