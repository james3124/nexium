//! Minimal WebSocket client exposed to page JavaScript.
//!
//! Text and binary frames are both supported. Inbound binary frames are
//! delivered as a `Blob` by default, or as an `ArrayBuffer` when the page
//! sets `socket.binaryType = "arraybuffer"`; outbound `Blob`, `ArrayBuffer`
//! and typed-array (`ArrayBufferView`) values are sent as binary frames.
//! Subprotocols offered through the constructor's second argument are sent
//! via `Sec-WebSocket-Protocol` and the negotiated protocol is exposed as
//! the read-only `socket.protocol`.

use std::sync::mpsc;
use std::time::Duration;

use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::{
    AlignedVec, JsArray, JsArrayBuffer, JsTypedArray, JsUint8Array,
};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, NativeFunction};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::ClientRequestBuilder;
use tokio_tungstenite::tungstenite::http::Uri;
use url::Url;

use super::fetch::settled_promise_value;
use super::{host_error, js_string_value, string_arg, value_to_display, with_state};

const WS_ID_KEY: &str = "__nexium_ws_id";
const PROTOCOL_KEY: &str = "__nexium_protocol";
const BLOB_BYTES_KEY: &str = "__nexium_bytes";

/// Bound on queued outbound frames. `send()` from script is synchronous, so
/// a full queue drops further frames instead of blocking the page thread.
const OUTBOUND_CAPACITY: usize = 256;

pub(crate) struct WebSocketHandle {
    pub sender: tokio::sync::mpsc::Sender<WsCommand>,
}

pub(crate) enum WsCommand {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

#[derive(Debug)]
pub(crate) enum WsPayload {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug)]
pub(crate) enum WsEvent {
    /// Socket id and the negotiated subprotocol (empty when none was selected).
    Opened(u64, String),
    Message(u64, WsPayload),
    /// Socket id, close code, reason, and whether the close handshake completed.
    Closed(u64, Option<u16>, String, bool),
    Error(u64, String),
}

pub(crate) fn install_globals(context: &mut Context) -> JsResult<()> {
    let (sender, receiver) = mpsc::channel();
    let store = ObjectInitializer::new(context).build();
    context.register_global_property(
        JsString::from("__nexium_websockets"),
        JsValue::from(store.clone()),
        Attribute::empty(),
    )?;
    with_state(|state| {
        state.ws_event_tx = Some(sender);
        state.ws_event_rx = Some(receiver);
        state.ws_store = Some(store);
    });
    let realm = context.realm().clone();
    let constructor = boa_engine::object::FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(js_websocket_construct),
    )
    .name(JsString::from("WebSocket"))
    .length(1)
    .constructor(true)
    .build();
    context.register_global_property(
        JsString::from("WebSocket"),
        JsValue::from(constructor),
        Attribute::all(),
    )
}

fn js_websocket_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(input) = string_arg(args, 0, context) else {
        return Err(host_error("WebSocket requires a URL"));
    };
    let url = resolve_url(&input).ok_or_else(|| host_error(format!("Invalid URL: {input}")))?;
    let subprotocols = parse_subprotocols(args.get(1), context);
    let id = with_state(|state| {
        let id = state.ws_next_id;
        state.ws_next_id += 1;
        id
    })
    .ok_or_else(|| host_error("runtime is not active"))?;
    let (sender, receiver) = tokio::sync::mpsc::channel(OUTBOUND_CAPACITY);
    let event_sender = with_state(|state| state.ws_event_tx.clone())
        .flatten()
        .ok_or_else(|| host_error("runtime is not active"))?;
    let event_target = event_sender.clone();
    let socket_url = url.clone();
    std::thread::Builder::new()
        .name("nexium-websocket".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                let _ = event_target.send(WsEvent::Error(id, "websocket runtime".to_owned()));
                return;
            };
            runtime.block_on(async move {
                let uri = match socket_url.as_str().parse::<Uri>() {
                    Ok(uri) => uri,
                    Err(error) => {
                        let _ = event_target.send(WsEvent::Error(id, error.to_string()));
                        let _ = event_target
                            .send(WsEvent::Closed(id, None, String::new(), false));
                        return;
                    }
                };
                let mut builder = ClientRequestBuilder::new(uri);
                for protocol in &subprotocols {
                    builder = builder.with_sub_protocol(protocol.clone());
                }
                let socket = tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio_tungstenite::connect_async(builder),
                )
                .await;
                let (socket, negotiated) = match socket {
                    Ok(Ok((socket, response))) => {
                        let negotiated = response
                            .headers()
                            .get("Sec-WebSocket-Protocol")
                            .and_then(|value| value.to_str().ok())
                            .map(|value| value.to_owned())
                            .unwrap_or_default();
                        (socket, negotiated)
                    }
                    Ok(Err(error)) => {
                        let _ = event_target.send(WsEvent::Error(id, error.to_string()));
                        let _ = event_target
                            .send(WsEvent::Closed(id, None, String::new(), false));
                        return;
                    }
                    Err(_) => {
                        let _ = event_target.send(WsEvent::Error(id, "connect timeout".to_owned()));
                        let _ = event_target
                            .send(WsEvent::Closed(id, None, String::new(), false));
                        return;
                    }
                };
                let _ = event_target.send(WsEvent::Opened(id, negotiated));
                let (mut write, mut read) = socket.split();
                let mut receiver = receiver;
                loop {
                    tokio::select! {
                        incoming = read.next() => {
                            match incoming {
                                Some(Ok(Message::Text(text))) => {
                                    let _ = event_target.send(WsEvent::Message(
                                        id,
                                        WsPayload::Text(text.to_string()),
                                    ));
                                }
                                Some(Ok(Message::Binary(bytes))) => {
                                    let _ = event_target.send(WsEvent::Message(
                                        id,
                                        WsPayload::Binary(bytes.to_vec()),
                                    ));
                                }
                                Some(Ok(Message::Close(frame))) => {
                                    let code = frame.as_ref().map(|frame| frame.code.into());
                                    let reason = frame.map(|frame| frame.reason.to_string()).unwrap_or_default();
                                    let _ = event_target.send(WsEvent::Closed(id, code, reason, true));
                                    break;
                                }
                                Some(Ok(_)) => {}
                                Some(Err(error)) => {
                                    let _ = event_target.send(WsEvent::Error(id, error.to_string()));
                                    let _ = event_target.send(WsEvent::Closed(id, None, String::new(), false));
                                    break;
                                }
                                None => {
                                    let _ = event_target.send(WsEvent::Closed(id, None, String::new(), false));
                                    break;
                                }
                            }
                        }
                        command = receiver.recv() => {
                            match command {
                                Some(WsCommand::Text(text)) => {
                                    if let Err(error) = write.send(Message::Text(text.into())).await {
                                        let _ = event_target.send(WsEvent::Error(id, error.to_string()));
                                        break;
                                    }
                                }
                                Some(WsCommand::Binary(bytes)) => {
                                    if let Err(error) = write.send(Message::Binary(bytes.into())).await {
                                        let _ = event_target.send(WsEvent::Error(id, error.to_string()));
                                        break;
                                    }
                                }
                                Some(WsCommand::Close) => {
                                    let _ = write.close().await;
                                    let _ = event_target.send(WsEvent::Closed(id, Some(1000), String::new(), true));
                                    break;
                                }
                                None => {
                                    let _ = write.close().await;
                                    break;
                                }
                            }
                        }
                    }
                }
            });
        })
        .map_err(|error| host_error(format!("failed to start websocket: {error}")))?;
    if let Some(store) = with_state(|state| state.ws_store.clone()).flatten() {
        with_state(|state| {
            state.websockets.insert(id, WebSocketHandle { sender });
        });
        let _ = store.set(
            JsString::from(id.to_string()),
            JsValue::null(),
            false,
            context,
        );
    }
    build_socket(id, &url, context).map(JsValue::from)
}

/// Parse the constructor's `protocols` argument: a single string, or a
/// sequence (array/array-like) of strings. Empty entries are dropped.
fn parse_subprotocols(value: Option<&JsValue>, context: &mut Context) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    if value.is_undefined() || value.is_null() {
        return Vec::new();
    }
    if let Some(text) = value.as_string() {
        let text = text.to_std_string_escaped();
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![text]
        };
    }
    if let Some(object) = value.as_object() {
        let length = JsArray::from_object(object.clone())
            .and_then(|array| array.length(context))
            .ok()
            .or_else(|| {
                object
                    .get(JsString::from("length"), context)
                    .ok()
                    .and_then(|value| value.as_number())
                    .map(|number| number as u64)
            })
            .unwrap_or(0) as usize;
        let mut protocols = Vec::new();
        for index in 0..length {
            if let Ok(item) = object.get(index, context) {
                let protocol = item
                    .as_string()
                    .map(|text| text.to_std_string_escaped())
                    .unwrap_or_else(|| value_to_display(&item, context));
                if !protocol.is_empty() {
                    protocols.push(protocol);
                }
            }
        }
        return protocols;
    }
    let text = value_to_display(value, context);
    if text.is_empty() {
        Vec::new()
    } else {
        vec![text]
    }
}

fn resolve_url(input: &str) -> Option<Url> {
    let base = with_state(|state| state.base_url.clone());
    let mut url = Url::parse(input)
        .ok()
        .or_else(|| base.as_ref()?.join(input).ok())?;
    match url.scheme() {
        "http" => {
            let _ = url.set_scheme("ws");
        }
        "https" => {
            let _ = url.set_scheme("wss");
        }
        "ws" | "wss" => {}
        _ => return None,
    }
    Some(url)
}

fn js_protocol_get(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let protocol = this
        .as_object()
        .and_then(|object| object.get(JsString::from(PROTOCOL_KEY), context).ok())
        .and_then(|value| value.as_string())
        .map(|text| text.to_std_string_escaped())
        .unwrap_or_default();
    Ok(js_string_value(&protocol))
}

fn build_socket(id: u64, url: &Url, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(WS_ID_KEY),
            JsValue::from(id as f64),
            Attribute::empty(),
        )
        .property(
            JsString::from(PROTOCOL_KEY),
            js_string_value(""),
            Attribute::all(),
        )
        .property(
            JsString::from("url"),
            js_string_value(url.as_str()),
            Attribute::all(),
        )
        .property(
            JsString::from("readyState"),
            JsValue::from(0.0),
            Attribute::all(),
        )
        .property(JsString::from("onopen"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("onmessage"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(JsString::from("onerror"), JsValue::null(), Attribute::all())
        .property(JsString::from("onclose"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("binaryType"),
            js_string_value("blob"),
            Attribute::all(),
        );
    // `protocol` is read-only from script: getter-only accessor backed by
    // the host-writable `__nexium_protocol` slot updated on open.
    let protocol_getter = NativeFunction::from_fn_ptr(js_protocol_get).to_js_function(&realm);
    object.accessor(
        JsString::from("protocol"),
        Some(protocol_getter),
        None,
        Attribute::all(),
    );
    for (name, function) in [
        (
            "send",
            js_send as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
        ("close", js_close),
        ("addEventListener", js_add_listener),
        ("removeEventListener", js_remove_listener),
    ] {
        object.property(
            JsString::from(name),
            NativeFunction::from_fn_ptr(function).to_js_function(&realm),
            Attribute::all(),
        );
    }
    let socket = object.build();
    if let Some(store) = with_state(|state| state.ws_store.clone()).flatten() {
        store.set(
            JsString::from(id.to_string()),
            JsValue::from(socket.clone()),
            false,
            context,
        )?;
    }
    Ok(socket)
}

fn socket_id(this: &JsValue, context: &mut Context) -> Option<u64> {
    this.as_object()?
        .get(JsString::from(WS_ID_KEY), context)
        .ok()?
        .as_number()
        .map(|value| value as u64)
}

/// Extract the exact bytes for a binary `send()` argument: a Blob/File
/// (payload kept under `__nexium_bytes`, mirroring `webapi.rs`), an
/// `ArrayBuffer`, or any typed array / `DataView` view (respecting its
/// byte offset and length). Returns `None` for non-binary values, which
/// keep the previous stringified text behaviour.
fn binary_bytes(value: &JsValue, context: &mut Context) -> Option<Vec<u8>> {
    let object = value.as_object()?;
    if let Ok(hidden) = object.get(JsString::from(BLOB_BYTES_KEY), context)
        && !hidden.is_undefined()
        && let Some(bytes) = array_like_bytes(&hidden, context)
    {
        return Some(bytes);
    }
    if let Ok(buffer) = JsArrayBuffer::from_object(object.clone()) {
        return buffer.to_vec();
    }
    if let Ok(array) = JsTypedArray::from_object(object.clone()) {
        if let Ok(bytes_array) = JsUint8Array::from_object(object.clone())
            && let Ok(bytes) = bytes_array.to_vec(context)
        {
            return Some(bytes);
        }
        if let Ok(buffer_value) = array.buffer(context)
            && let Some(bytes) = buffer_value
                .as_object()
                .and_then(|object| JsArrayBuffer::from_object(object.clone()).ok())
                .and_then(|buffer| buffer.to_vec())
        {
            let offset = array.byte_offset(context).unwrap_or(0);
            let length = array.byte_length(context).unwrap_or(0);
            return slice_bytes(&bytes, offset, length);
        }
    }
    // DataView (and any other view exposing buffer/byteOffset/byteLength).
    let buffer_value = object.get(JsString::from("buffer"), context).ok()?;
    let buffer = JsArrayBuffer::from_object(buffer_value.as_object()?.clone()).ok()?;
    let all = buffer.to_vec()?;
    let length = object
        .get(JsString::from("byteLength"), context)
        .ok()?
        .as_number()? as usize;
    let offset = object
        .get(JsString::from("byteOffset"), context)
        .ok()
        .and_then(|value| value.as_number())
        .unwrap_or(0.0) as usize;
    slice_bytes(&all, offset, length)
}

fn slice_bytes(bytes: &[u8], offset: usize, length: usize) -> Option<Vec<u8>> {
    let end = offset.checked_add(length)?;
    bytes.get(offset..end).map(|slice| slice.to_vec())
}

fn array_like_bytes(value: &JsValue, context: &mut Context) -> Option<Vec<u8>> {
    let object = value.as_object()?;
    if let Ok(array) = JsUint8Array::from_object(object.clone())
        && let Ok(bytes) = array.to_vec(context)
    {
        return Some(bytes);
    }
    let length = object
        .get(JsString::from("length"), context)
        .ok()?
        .as_number()? as usize;
    let mut bytes = Vec::with_capacity(length);
    for index in 0..length {
        let item = object.get(index, context).ok()?;
        bytes.push(item.as_number()? as u8);
    }
    Some(bytes)
}

fn js_send(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = socket_id(this, context).ok_or_else(|| host_error("invalid WebSocket"))?;
    let undefined = JsValue::undefined();
    let value = args.first().unwrap_or(&undefined);
    let command = match binary_bytes(value, context) {
        Some(bytes) => WsCommand::Binary(bytes),
        None => WsCommand::Text(value_to_display(value, context)),
    };
    with_state(|state| {
        if let Some(socket) = state.websockets.get(&id) {
            let _ = socket.sender.try_send(command);
        }
    });
    Ok(JsValue::undefined())
}

fn js_close(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = socket_id(this, context).ok_or_else(|| host_error("invalid WebSocket"))?;
    with_state(|state| {
        if let Some(socket) = state.websockets.get(&id) {
            let _ = socket.sender.try_send(WsCommand::Close);
        }
    });
    Ok(JsValue::undefined())
}

fn js_add_listener(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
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

fn js_remove_listener(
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

// ---------------------------------------------------------------------------
// Blob construction for inbound binary frames. Mirrors the representation
// used by `webapi.rs` (`__nexium_bytes` plain array, `size`/`type`, and
// `text`/`slice`/`arrayBuffer` methods) so received blobs behave like
// `new Blob()` results, including when passed back to `send()`.
// ---------------------------------------------------------------------------

fn build_ws_blob(bytes: Vec<u8>, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let byte_array = JsArray::new(context)?;
    for byte in &bytes {
        byte_array.push(JsValue::from(*byte as f64), context)?;
    }
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(BLOB_BYTES_KEY),
            JsValue::from(byte_array),
            Attribute::empty(),
        )
        .property(
            JsString::from("size"),
            JsValue::from(bytes.len() as f64),
            Attribute::all(),
        )
        .property(
            JsString::from("type"),
            js_string_value(""),
            Attribute::all(),
        );
    for (name, function) in [
        ("text", NativeFunction::from_fn_ptr(js_blob_text)),
        ("slice", NativeFunction::from_fn_ptr(js_blob_slice)),
        (
            "arrayBuffer",
            NativeFunction::from_fn_ptr(js_blob_array_buffer),
        ),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(object.build())
}

fn blob_this_bytes(this: &JsValue, context: &mut Context) -> Vec<u8> {
    this.as_object()
        .and_then(|object| object.get(JsString::from(BLOB_BYTES_KEY), context).ok())
        .and_then(|value| array_like_bytes(&value, context))
        .unwrap_or_default()
}

fn js_blob_text(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = blob_this_bytes(this, context);
    let text = String::from_utf8_lossy(&bytes).into_owned();
    settled_promise_value(js_string_value(&text), context)
}

fn js_blob_array_buffer(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let bytes = blob_this_bytes(this, context);
    let block = AlignedVec::from_iter(0, bytes);
    let buffer = JsArrayBuffer::from_byte_block(block, context)?;
    settled_promise_value(JsValue::from(buffer), context)
}

fn js_blob_slice(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = blob_this_bytes(this, context);
    let length = bytes.len() as i64;
    let start = args
        .first()
        .and_then(JsValue::as_number)
        .map(|value| value as i64)
        .unwrap_or(0);
    let end = args
        .get(1)
        .and_then(JsValue::as_number)
        .map(|value| value as i64)
        .unwrap_or(length);
    let start = start.clamp(0, length) as usize;
    let end = end.clamp(0, length) as usize;
    let content_type = args
        .get(2)
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    let slice = if start <= end {
        bytes[start..end].to_vec()
    } else {
        Vec::new()
    };
    // Recreate the blob with the requested type.
    let blob = build_ws_blob(slice, context)?;
    if !content_type.is_empty() {
        let _ = blob.set(
            JsString::from("type"),
            js_string_value(&content_type),
            false,
            context,
        );
    }
    Ok(JsValue::from(blob))
}

pub(crate) fn process_events(context: &mut Context) -> bool {
    let event = with_state(|state| {
        state
            .ws_event_rx
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
    })
    .flatten();
    let Some(event) = event else {
        return false;
    };
    let id = match &event {
        WsEvent::Opened(id, _)
        | WsEvent::Message(id, _)
        | WsEvent::Closed(id, _, _, _)
        | WsEvent::Error(id, _) => *id,
    };
    let name = match &event {
        WsEvent::Opened(..) => "open",
        WsEvent::Message(..) => "message",
        WsEvent::Closed(..) => "close",
        WsEvent::Error(..) => "error",
    };
    if let Some(store) = with_state(|state| state.ws_store.clone()).flatten()
        && let Ok(value) = store.get(JsString::from(id.to_string()), context)
        && let Some(socket) = value.as_object()
    {
        let ready_state = if name == "open" {
            1.0
        } else if name == "close" || name == "error" {
            3.0
        } else {
            1.0
        };
        let _ = socket.set(
            JsString::from("readyState"),
            JsValue::from(ready_state),
            false,
            context,
        );
        // Compute event fields before building the event object:
        // `ObjectInitializer` borrows the context mutably, so values that
        // need the context (binaryType lookup, Blob/ArrayBuffer creation)
        // must be produced first.
        let mut fields: Vec<(String, JsValue)> = Vec::new();
        match event {
            WsEvent::Opened(_, negotiated) => {
                let _ = socket.set(
                    JsString::from(PROTOCOL_KEY),
                    js_string_value(&negotiated),
                    false,
                    context,
                );
            }
            WsEvent::Message(_, WsPayload::Text(text)) => {
                fields.push(("data".to_owned(), js_string_value(&text)));
            }
            WsEvent::Message(_, WsPayload::Binary(bytes)) => {
                let binary_type = socket
                    .get(JsString::from("binaryType"), context)
                    .ok()
                    .and_then(|value| value.as_string())
                    .map(|value| value.to_std_string_escaped())
                    .unwrap_or_default();
                let data = if binary_type == "arraybuffer" {
                    match JsArrayBuffer::from_byte_block(AlignedVec::from_iter(0, bytes), context) {
                        Ok(buffer) => JsValue::from(buffer),
                        Err(_) => JsValue::null(),
                    }
                } else {
                    match build_ws_blob(bytes, context) {
                        Ok(blob) => JsValue::from(blob),
                        Err(_) => JsValue::null(),
                    }
                };
                fields.push(("data".to_owned(), data));
            }
            WsEvent::Closed(_, code, reason, was_clean) => {
                fields.push((
                    "code".to_owned(),
                    match code {
                        Some(code) => JsValue::from(f64::from(code)),
                        None => JsValue::null(),
                    },
                ));
                fields.push(("reason".to_owned(), js_string_value(&reason)));
                fields.push(("wasClean".to_owned(), JsValue::from(was_clean)));
            }
            WsEvent::Error(_, message) => {
                fields.push(("message".to_owned(), js_string_value(&message)));
            }
        }
        let mut event_object = ObjectInitializer::new(context);
        event_object
            .property(
                JsString::from("type"),
                js_string_value(name),
                Attribute::all(),
            )
            .property(
                JsString::from("target"),
                JsValue::from(socket.clone()),
                Attribute::all(),
            );
        for (key, value) in fields {
            event_object.property(JsString::from(key.as_str()), value, Attribute::all());
        }
        let event = event_object.build();
        if let Ok(handler) = socket.get(JsString::from(format!("on{name}")), context)
            && let Some(handler) = handler.as_function()
            && let Err(error) = handler.call(
                &JsValue::from(socket.clone()),
                &[JsValue::from(event)],
                context,
            )
        {
            with_state(|state| state.errors.push(error.to_string()));
        }
    }
    if name == "close" || name == "error" {
        with_state(|state| state.websockets.remove(&id));
    }
    true
}
