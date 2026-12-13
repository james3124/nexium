//! Web platform APIs: URL, text encoders, Blob/File/FormData, storage,
//! history, performance, screen and fetch request helpers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use base64::Engine as _;
use boa_engine::object::builtins::JsUint8Array;
use boa_engine::object::builtins::{AlignedVec, JsArray, JsArrayBuffer};
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, NativeFunction};
use url::Url;

use super::ScriptOptions;
use super::fetch::settled_promise_value;
use super::{
    HistoryEntryState, JsState, events, host_error, indexeddb, js_string_value, string_arg,
    value_to_display, with_state,
};

pub(crate) const HEADERS_KEY: &str = "__nexium_headers";
pub(crate) const REQUEST_KEY: &str = "__nexium_request";
pub(crate) const FORM_DATA_KEY: &str = "__nexium_form_data";

/// Monotonic counter used to give each multipart body a unique boundary.
static MULTIPART_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter giving each `AbortSignal` a stable host-visible id, so
/// pending network tasks can be matched to the signal that cancels them.
static SIGNAL_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn install_globals(context: &mut Context, options: &ScriptOptions) -> JsResult<()> {
    install_constructor(context, "URL", js_url_construct, 1)?;
    install_constructor(context, "URLSearchParams", js_search_params_construct, 0)?;
    install_constructor(context, "TextEncoder", js_text_encoder_construct, 0)?;
    install_constructor(context, "TextDecoder", js_text_decoder_construct, 0)?;
    install_constructor(context, "Blob", js_blob_construct, 0)?;
    install_constructor(context, "File", js_file_construct, 2)?;
    install_constructor(context, "FormData", js_form_data_construct, 0)?;
    install_constructor(context, "Headers", js_headers_construct, 0)?;
    install_constructor(context, "Request", js_request_construct, 1)?;
    install_constructor(context, "AbortController", js_abort_construct, 0)?;
    context.register_global_callable(
        JsString::from("matchMedia"),
        1,
        NativeFunction::from_fn_ptr(js_match_media),
    )?;
    context.register_global_callable(
        JsString::from("getComputedStyle"),
        1,
        NativeFunction::from_fn_ptr(js_get_computed_style),
    )?;
    context.register_global_callable(
        JsString::from("structuredClone"),
        1,
        NativeFunction::from_fn_ptr(js_structured_clone),
    )?;
    context.register_global_callable(
        JsString::from("requestIdleCallback"),
        1,
        NativeFunction::from_fn_ptr(js_request_idle_callback),
    )?;
    context.register_global_callable(
        JsString::from("cancelIdleCallback"),
        1,
        NativeFunction::from_fn_ptr(js_cancel_idle_callback),
    )?;
    context.register_global_callable(
        JsString::from("atob"),
        1,
        NativeFunction::from_fn_ptr(js_atob),
    )?;
    context.register_global_callable(
        JsString::from("btoa"),
        1,
        NativeFunction::from_fn_ptr(js_btoa),
    )?;
    install_storage(context)?;
    install_history(context)?;
    install_performance(context)?;
    install_screen(context, options)?;
    Ok(())
}

fn install_constructor(
    context: &mut Context,
    name: &str,
    function: boa_engine::native_function::NativeFunctionPointer,
    length: usize,
) -> JsResult<()> {
    let realm = context.realm().clone();
    let constructor = FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(function))
        .name(JsString::from(name))
        .length(length)
        .constructor(true)
        .build();
    context.register_global_property(
        JsString::from(name),
        JsValue::from(constructor),
        Attribute::all(),
    )
}

// ---------------------------------------------------------------------------
// URL / URLSearchParams
// ---------------------------------------------------------------------------

fn parse_absolute(input: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(input) {
        return Some(url);
    }
    let base = with_state(|state| state.base_url.clone())?;
    base.join(input).ok()
}

fn js_url_construct(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(input) = string_arg(args, 0, context) else {
        return Err(host_error("URL requires an input string"));
    };
    let parsed = if let Some(base) = string_arg(args, 1, context) {
        Url::parse(&base)
            .ok()
            .and_then(|base| base.join(&input).ok())
    } else {
        parse_absolute(&input)
    };
    let Some(url) = parsed else {
        return Err(host_error(format!("Invalid URL: {input}")));
    };
    let realm = context.realm().clone();
    let search_params = build_search_params(url.query().unwrap_or(""), context)?;
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("href"),
            js_string_value(url.as_str()),
            Attribute::all(),
        )
        .property(
            JsString::from("protocol"),
            js_string_value(&format!("{}:", url.scheme())),
            Attribute::all(),
        )
        .property(
            JsString::from("host"),
            js_string_value(&match url.port() {
                Some(port) => format!("{}:{}", url.host_str().unwrap_or(""), port),
                None => url.host_str().unwrap_or("").to_owned(),
            }),
            Attribute::all(),
        )
        .property(
            JsString::from("hostname"),
            js_string_value(url.host_str().unwrap_or("")),
            Attribute::all(),
        )
        .property(
            JsString::from("port"),
            js_string_value(&url.port().map(|port| port.to_string()).unwrap_or_default()),
            Attribute::all(),
        )
        .property(
            JsString::from("pathname"),
            js_string_value(url.path()),
            Attribute::all(),
        )
        .property(
            JsString::from("search"),
            js_string_value(
                &url.query()
                    .map(|query| format!("?{query}"))
                    .unwrap_or_default(),
            ),
            Attribute::all(),
        )
        .property(
            JsString::from("hash"),
            js_string_value(
                &url.fragment()
                    .map(|hash| format!("#{hash}"))
                    .unwrap_or_default(),
            ),
            Attribute::all(),
        )
        .property(
            JsString::from("origin"),
            js_string_value(&url.origin().ascii_serialization()),
            Attribute::all(),
        )
        .property(
            JsString::from("username"),
            js_string_value(url.username()),
            Attribute::all(),
        )
        .property(
            JsString::from("password"),
            js_string_value(url.password().unwrap_or("")),
            Attribute::all(),
        )
        .property(
            JsString::from("searchParams"),
            JsValue::from(search_params),
            Attribute::all(),
        );
    for (name, function) in [
        ("toString", NativeFunction::from_fn_ptr(js_url_to_string)),
        ("toJSON", NativeFunction::from_fn_ptr(js_url_to_string)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(JsValue::from(object.build()))
}

fn js_url_to_string(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(js_string_value(""));
    };
    object
        .get(JsString::from("href"), context)
        .or_else(|_| Ok(js_string_value("")))
}

fn build_search_params(query: &str, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let entries = JsArray::new(context)?;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let entry = JsArray::new(context)?;
        entry.push(js_string_value(&percent_decode(name)), context)?;
        entry.push(js_string_value(&percent_decode(value)), context)?;
        entries.push(JsValue::from(entry), context)?;
    }
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from("__nexium_entries"),
        JsValue::from(entries),
        Attribute::WRITABLE,
    );
    for (name, function) in [
        ("append", NativeFunction::from_fn_ptr(js_params_append)),
        ("delete", NativeFunction::from_fn_ptr(js_params_delete)),
        ("get", NativeFunction::from_fn_ptr(js_params_get)),
        ("getAll", NativeFunction::from_fn_ptr(js_params_get_all)),
        ("has", NativeFunction::from_fn_ptr(js_params_has)),
        ("set", NativeFunction::from_fn_ptr(js_params_set)),
        ("sort", NativeFunction::from_fn_ptr(js_params_sort)),
        ("toString", NativeFunction::from_fn_ptr(js_params_to_string)),
        ("entries", NativeFunction::from_fn_ptr(js_params_entries)),
        ("keys", NativeFunction::from_fn_ptr(js_params_keys)),
        ("values", NativeFunction::from_fn_ptr(js_params_values)),
        ("forEach", NativeFunction::from_fn_ptr(js_params_for_each)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(object.build())
}

fn js_search_params_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let query = args
        .first()
        .filter(|value| !value.is_null_or_undefined())
        .map(|value| {
            value_to_display(value, context)
                .trim_start_matches('?')
                .to_owned()
        })
        .unwrap_or_default();
    Ok(JsValue::from(build_search_params(&query, context)?))
}

fn params_entries(this: &JsValue, context: &mut Context) -> JsResult<Vec<(String, String)>> {
    let Some(object) = this.as_object() else {
        return Ok(Vec::new());
    };
    let entries = object.get(JsString::from("__nexium_entries"), context)?;
    let Some(entries) = entries.as_object() else {
        return Ok(Vec::new());
    };
    let array = JsArray::from_object(entries.clone())?;
    let length = array.length(context)?;
    let mut out = Vec::new();
    for index in 0..length {
        let entry = array.get(index, context)?;
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let entry = JsArray::from_object(entry.clone())?;
        let name = entry
            .get(0, context)
            .map(|value| value_to_display(&value, context))
            .unwrap_or_default();
        let value = entry
            .get(1, context)
            .map(|value| value_to_display(&value, context))
            .unwrap_or_default();
        out.push((name, value));
    }
    Ok(out)
}

fn set_params_entries(
    this: &JsValue,
    entries: &[(String, String)],
    context: &mut Context,
) -> JsResult<()> {
    let Some(object) = this.as_object() else {
        return Ok(());
    };
    let array = JsArray::new(context)?;
    for (name, value) in entries {
        let entry = JsArray::new(context)?;
        entry.push(js_string_value(name), context)?;
        entry.push(js_string_value(value), context)?;
        array.push(JsValue::from(entry), context)?;
    }
    object.set(
        JsString::from("__nexium_entries"),
        JsValue::from(array),
        false,
        context,
    )?;
    Ok(())
}

fn js_params_append(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let value = string_arg(args, 1, context).unwrap_or_default();
    let mut entries = params_entries(this, context)?;
    entries.push((name, value));
    set_params_entries(this, &entries, context)?;
    Ok(JsValue::undefined())
}

fn js_params_delete(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let mut entries = params_entries(this, context)?;
    entries.retain(|(entry, _)| entry != &name);
    set_params_entries(this, &entries, context)?;
    Ok(JsValue::undefined())
}

fn js_params_get(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let entries = params_entries(this, context)?;
    Ok(entries
        .iter()
        .find(|(entry, _)| entry == &name)
        .map(|(_, value)| js_string_value(value))
        .unwrap_or(JsValue::null()))
}

fn js_params_get_all(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let entries = params_entries(this, context)?;
    let array = JsArray::new(context)?;
    for (_, value) in entries.iter().filter(|(entry, _)| entry == &name) {
        array.push(js_string_value(value), context)?;
    }
    Ok(JsValue::from(array))
}

fn js_params_has(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let entries = params_entries(this, context)?;
    Ok(JsValue::from(
        entries.iter().any(|(entry, _)| entry == &name),
    ))
}

fn js_params_set(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let value = string_arg(args, 1, context).unwrap_or_default();
    let mut entries = params_entries(this, context)?;
    let mut inserted = false;
    entries.retain_mut(|(entry, entry_value)| {
        if entry != &name {
            return true;
        }
        if !inserted {
            *entry_value = value.clone();
            inserted = true;
            true
        } else {
            false
        }
    });
    if !inserted {
        entries.push((name, value));
    }
    set_params_entries(this, &entries, context)?;
    Ok(JsValue::undefined())
}

fn js_params_sort(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut entries = params_entries(this, context)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    set_params_entries(this, &entries, context)?;
    Ok(JsValue::undefined())
}

fn js_params_to_string(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let entries = params_entries(this, context)?;
    let encoded = entries
        .iter()
        .map(|(name, value)| format!("{}={}", percent_encode(name), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    Ok(js_string_value(&encoded))
}

fn js_params_entries(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let entries = params_entries(this, context)?;
    let array = JsArray::new(context)?;
    for (name, value) in entries {
        let pair = JsArray::new(context)?;
        pair.push(js_string_value(&name), context)?;
        pair.push(js_string_value(&value), context)?;
        array.push(JsValue::from(pair), context)?;
    }
    Ok(JsValue::from(array))
}

fn js_params_keys(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let entries = params_entries(this, context)?;
    let array = JsArray::new(context)?;
    for (name, _) in entries {
        array.push(js_string_value(&name), context)?;
    }
    Ok(JsValue::from(array))
}

fn js_params_values(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let entries = params_entries(this, context)?;
    let array = JsArray::new(context)?;
    for (_, value) in entries {
        array.push(js_string_value(&value), context)?;
    }
    Ok(JsValue::from(array))
}

fn js_params_for_each(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(callback) = args.first().and_then(JsValue::as_function) else {
        return Ok(JsValue::undefined());
    };
    let entries = params_entries(this, context)?;
    for (name, value) in entries {
        callback.call(
            &JsValue::undefined(),
            &[js_string_value(&value), js_string_value(&name)],
            context,
        )?;
    }
    Ok(JsValue::undefined())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'+' {
            out.push(b' ');
            index += 1;
        } else if bytes[index] == b'%' && index + 2 < bytes.len() {
            let value = u8::from_str_radix(&input[index + 1..index + 3], 16);
            if let Ok(value) = value {
                out.push(value);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// TextEncoder / TextDecoder
// ---------------------------------------------------------------------------

fn js_text_encoder_construct(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from("encoding"),
        js_string_value("utf-8"),
        Attribute::all(),
    );
    for (name, function) in [
        ("encode", NativeFunction::from_fn_ptr(js_text_encode)),
        (
            "encodeInto",
            NativeFunction::from_fn_ptr(js_text_encode_into),
        ),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(JsValue::from(object.build()))
}

fn js_text_encode(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let _ = this;
    let text = args
        .first()
        .map(|value| value_to_display(value, context))
        .unwrap_or_default();
    let array = JsUint8Array::from_iter(text.into_bytes(), context)?;
    Ok(JsValue::from(array))
}

fn js_text_encode_into(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let text = args
        .first()
        .map(|value| value_to_display(value, context))
        .unwrap_or_default();
    let bytes = text.len();
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("read"),
            JsValue::from(bytes as f64),
            Attribute::all(),
        )
        .property(
            JsString::from("written"),
            JsValue::from(bytes as f64),
            Attribute::all(),
        );
    Ok(JsValue::from(object.build()))
}

fn js_text_decoder_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let label = string_arg(args, 0, context).unwrap_or_else(|| "utf-8".to_owned());
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("encoding"),
            js_string_value(&label.to_ascii_lowercase()),
            Attribute::all(),
        )
        .property(
            JsString::from("__nexium_label"),
            js_string_value(&label),
            Attribute::empty(),
        );
    object.property(
        JsString::from("decode"),
        NativeFunction::from_fn_ptr(js_text_decode).to_js_function(&realm),
        Attribute::all(),
    );
    Ok(JsValue::from(object.build()))
}

fn typed_array_bytes(value: &JsValue, context: &mut Context) -> Option<Vec<u8>> {
    let object = value.as_object()?;
    if let Ok(array) = JsUint8Array::from_object(object.clone())
        && let Ok(bytes) = array.to_vec(context)
    {
        return Some(bytes);
    }
    let length = object
        .get(JsString::from("length"), context)
        .ok()
        .and_then(|value| value.as_number())
        .unwrap_or(0.0) as usize;
    let mut bytes = Vec::with_capacity(length);
    for index in 0..length {
        let value = object.get(index, context).ok()?.as_number()? as u8;
        bytes.push(value);
    }
    Some(bytes)
}

fn js_text_decode(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let label = this
        .as_object()
        .and_then(|object| object.get(JsString::from("__nexium_label"), context).ok())
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_else(|| "utf-8".to_owned());
    let bytes = args
        .first()
        .and_then(|value| typed_array_bytes(value, context))
        .unwrap_or_default();
    let encoding = encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(&bytes);
    Ok(js_string_value(&text))
}

// ---------------------------------------------------------------------------
// Blob / File / FormData
// ---------------------------------------------------------------------------

fn blob_bytes(value: &JsValue, context: &mut Context) -> Vec<u8> {
    // Blob/File objects keep their payload under `__nexium_bytes`; check that
    // first because the generic array reader would otherwise see an object
    // without a `length` and incorrectly return an empty vector.
    if let Some(object) = value.as_object()
        && let Ok(hidden) = object.get(JsString::from("__nexium_bytes"), context)
        && !hidden.is_undefined()
        && let Some(bytes) = typed_array_bytes(&hidden, context)
    {
        return bytes;
    }
    if let Some(bytes) = typed_array_bytes(value, context) {
        return bytes;
    }
    value_to_display(value, context).into_bytes()
}

pub(crate) fn build_blob(
    bytes: Vec<u8>,
    content_type: &str,
    context: &mut Context,
) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let byte_array = JsArray::new(context)?;
    for byte in &bytes {
        byte_array.push(JsValue::from(*byte as f64), context)?;
    }
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("__nexium_bytes"),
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
            js_string_value(content_type),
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

fn js_blob_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut bytes = Vec::new();
    if let Some(parts) = args.first().and_then(JsValue::as_object)
        && let Ok(array) = JsArray::from_object(parts.clone())
    {
        let length = array.length(context)?;
        for index in 0..length {
            let part = array.get(index, context)?;
            bytes.extend(blob_bytes(&part, context));
        }
    }
    let content_type = args
        .get(1)
        .and_then(JsValue::as_object)
        .and_then(|options| options.get(JsString::from("type"), context).ok())
        .map(|value| value_to_display(&value, context))
        .unwrap_or_default();
    Ok(JsValue::from(build_blob(bytes, &content_type, context)?))
}

fn js_file_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    // File(bits, name, options) — `bits` is the first argument, `name` the
    // second (the previous implementation had them swapped).
    let mut bytes = Vec::new();
    if let Some(parts) = args.first().and_then(JsValue::as_object)
        && let Ok(array) = JsArray::from_object(parts.clone())
    {
        let length = array.length(context)?;
        for index in 0..length {
            let part = array.get(index, context)?;
            bytes.extend(blob_bytes(&part, context));
        }
    }
    let name = string_arg(args, 1, context).unwrap_or_default();
    let mut content_type = String::new();
    let mut last_modified = 0.0;
    if let Some(options) = args.get(2).and_then(JsValue::as_object) {
        if let Ok(value) = options.get(JsString::from("type"), context) {
            content_type = value_to_display(&value, context);
        }
        if let Ok(value) = options.get(JsString::from("lastModified"), context) {
            last_modified = value.as_number().unwrap_or(0.0);
        }
    }
    let file = build_blob(bytes, &content_type, context)?;
    file.set(
        JsString::from("name"),
        js_string_value(&name),
        false,
        context,
    )?;
    file.set(
        JsString::from("lastModified"),
        JsValue::from(last_modified),
        false,
        context,
    )?;
    Ok(JsValue::from(file))
}

fn js_blob_text(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = this
        .as_object()
        .and_then(|object| object.get(JsString::from("__nexium_bytes"), context).ok())
        .and_then(|value| typed_array_bytes(&value, context))
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    settled_promise_value(js_string_value(&text), context)
}

fn js_blob_array_buffer(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let bytes = this
        .as_object()
        .and_then(|object| object.get(JsString::from("__nexium_bytes"), context).ok())
        .and_then(|value| typed_array_bytes(&value, context))
        .unwrap_or_default();
    let block = AlignedVec::from_iter(0, bytes);
    let buffer = JsArrayBuffer::from_byte_block(block, context)?;
    settled_promise_value(JsValue::from(buffer), context)
}

fn js_blob_slice(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = this
        .as_object()
        .and_then(|object| object.get(JsString::from("__nexium_bytes"), context).ok())
        .and_then(|value| typed_array_bytes(&value, context))
        .unwrap_or_default();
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
    Ok(JsValue::from(build_blob(slice, &content_type, context)?))
}

fn js_form_data_construct(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let entries = JsArray::new(context)?;
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(FORM_DATA_KEY),
            JsValue::from(true),
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_entries"),
            JsValue::from(entries),
            Attribute::WRITABLE,
        );
    for (name, function) in [
        ("append", NativeFunction::from_fn_ptr(js_form_append)),
        ("set", NativeFunction::from_fn_ptr(js_form_set)),
        ("get", NativeFunction::from_fn_ptr(js_form_get)),
        ("getAll", NativeFunction::from_fn_ptr(js_form_get_all)),
        ("has", NativeFunction::from_fn_ptr(js_form_has)),
        ("delete", NativeFunction::from_fn_ptr(js_form_delete)),
        ("entries", NativeFunction::from_fn_ptr(js_form_entries)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(JsValue::from(object.build()))
}

fn form_entries(this: &JsValue, context: &mut Context) -> JsResult<JsArray> {
    let object = this
        .as_object()
        .ok_or_else(|| host_error("invalid FormData receiver"))?;
    let entries = object.get(JsString::from("__nexium_entries"), context)?;
    JsArray::from_object(
        entries
            .as_object()
            .ok_or_else(|| host_error("invalid FormData entries"))?,
    )
}

fn set_form_entries(this: &JsValue, entries: JsArray, context: &mut Context) -> JsResult<()> {
    if let Some(object) = this.as_object() {
        object.set(
            JsString::from("__nexium_entries"),
            JsValue::from(entries),
            false,
            context,
        )?;
    }
    Ok(())
}

fn form_pair(name: &str, value: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let pair = JsArray::new(context)?;
    pair.push(js_string_value(name), context)?;
    pair.push(value.clone(), context)?;
    Ok(JsValue::from(pair))
}

fn js_form_append(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let value = args.get(1).cloned().unwrap_or(JsValue::null());
    let entries = form_entries(this, context)?;
    entries.push(form_pair(&name, &value, context)?, context)?;
    set_form_entries(this, entries, context)?;
    Ok(JsValue::undefined())
}

fn js_form_set(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let value = args.get(1).cloned().unwrap_or(JsValue::null());
    let entries = form_entries(this, context)?;
    let length = entries.length(context)?;
    let replacement = JsArray::new(context)?;
    let mut inserted = false;
    for index in 0..length {
        let pair = entries.get(index, context)?;
        let entry_name = pair
            .as_object()
            .and_then(|object| object.get(0, context).ok())
            .map(|value| value_to_display(&value, context))
            .unwrap_or_default();
        if entry_name == name {
            if !inserted {
                replacement.push(form_pair(&name, &value, context)?, context)?;
                inserted = true;
            }
        } else {
            replacement.push(pair, context)?;
        }
    }
    if !inserted {
        replacement.push(form_pair(&name, &value, context)?, context)?;
    }
    set_form_entries(this, replacement, context)?;
    Ok(JsValue::undefined())
}

fn js_form_get(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let entries = form_entries(this, context)?;
    let length = entries.length(context)?;
    for index in 0..length {
        let pair = entries.get(index, context)?;
        if let Some(pair) = pair.as_object() {
            let entry_name = pair
                .get(0, context)
                .map(|value| value_to_display(&value, context))
                .unwrap_or_default();
            if entry_name == name {
                return pair.get(1, context);
            }
        }
    }
    Ok(JsValue::null())
}

fn js_form_get_all(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let entries = form_entries(this, context)?;
    let length = entries.length(context)?;
    let values = JsArray::new(context)?;
    for index in 0..length {
        let pair = entries.get(index, context)?;
        if let Some(pair) = pair.as_object() {
            let entry_name = pair
                .get(0, context)
                .map(|value| value_to_display(&value, context))
                .unwrap_or_default();
            if entry_name == name {
                values.push(pair.get(1, context)?, context)?;
            }
        }
    }
    Ok(JsValue::from(values))
}

fn js_form_has(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = js_form_get(this, args, context)?;
    Ok(JsValue::from(!value.is_null()))
}

fn js_form_delete(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let entries = form_entries(this, context)?;
    let length = entries.length(context)?;
    let replacement = JsArray::new(context)?;
    for index in 0..length {
        let pair = entries.get(index, context)?;
        let entry_name = pair
            .as_object()
            .and_then(|object| object.get(0, context).ok())
            .map(|value| value_to_display(&value, context))
            .unwrap_or_default();
        if entry_name != name {
            replacement.push(pair, context)?;
        }
    }
    set_form_entries(this, replacement, context)?;
    Ok(JsValue::undefined())
}

fn js_form_entries(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let entries = form_entries(this, context)?;
    Ok(JsValue::from(entries))
}

/// Whether a JS value is one of our `FormData` objects.
pub(crate) fn is_form_data(value: &JsValue, context: &mut Context) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object
        .get(JsString::from(FORM_DATA_KEY), context)
        .ok()
        .and_then(|value| value.as_boolean())
        .unwrap_or(false)
}

fn escape_quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Serialize a `FormData` object into a `multipart/form-data` request body and
/// return it together with the matching `Content-Type` header (including the
/// generated boundary). String entries become plain fields; `Blob`/`File`
/// entries become file parts with `filename` and `Content-Type` metadata.
pub(crate) fn form_data_multipart(
    value: &JsValue,
    context: &mut Context,
) -> Option<(Vec<u8>, String)> {
    if !is_form_data(value, context) {
        return None;
    }
    let entries = form_entries(value, context).ok()?;
    let length = entries.length(context).ok()?;
    let counter = MULTIPART_COUNTER.fetch_add(1, Ordering::Relaxed);
    let boundary = format!("----NexiumFormBoundary{}-{counter}", std::process::id());
    let mut body: Vec<u8> = Vec::new();
    for index in 0..length {
        let pair = entries.get(index, context).ok()?;
        let pair = pair.as_object()?;
        let name = pair
            .get(0, context)
            .ok()
            .map(|value| value_to_display(&value, context))
            .unwrap_or_default();
        let entry = pair.get(1, context).ok()?;
        let is_blob = entry.as_object().is_some_and(|object| {
            object
                .has_own_property(JsString::from("__nexium_bytes"), context)
                .unwrap_or(false)
        });
        let mut disposition = format!(
            "Content-Disposition: form-data; name=\"{}\"",
            escape_quoted(&name)
        );
        let mut part_type: Option<String> = None;
        let bytes = if is_blob {
            let object = entry.as_object()?;
            let filename = object
                .get(JsString::from("name"), context)
                .ok()
                .filter(|value| !value.is_null_or_undefined())
                .map(|value| value_to_display(&value, context))
                .unwrap_or_else(|| "blob".to_owned());
            disposition.push_str(&format!("; filename=\"{}\"", escape_quoted(&filename)));
            part_type = object
                .get(JsString::from("type"), context)
                .ok()
                .map(|value| value_to_display(&value, context))
                .filter(|value| !value.is_empty());
            blob_bytes(&entry, context)
        } else {
            value_to_display(&entry, context).into_bytes()
        };
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(disposition.as_bytes());
        body.extend_from_slice(b"\r\n");
        if let Some(part_type) = part_type {
            body.extend_from_slice(format!("Content-Type: {part_type}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let content_type = format!("multipart/form-data; boundary={boundary}");
    Some((body, content_type))
}

// ---------------------------------------------------------------------------
// Headers / Request / AbortController
// ---------------------------------------------------------------------------

fn js_headers_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let map = ObjectInitializer::new(context).build();
    if let Some(init) = args.first().and_then(JsValue::as_object) {
        let source = init
            .get(JsString::from(HEADERS_KEY), context)
            .ok()
            .and_then(|value| value.as_object())
            .unwrap_or(init);
        if let Ok(keys) = source.own_property_keys(context) {
            for key in keys {
                if let boa_engine::property::PropertyKey::String(name) = key {
                    let name = name.to_std_string_escaped();
                    if let Ok(value) = source.get(JsString::from(name.clone()), context) {
                        let value = value_to_display(&value, context);
                        let _ = map.set(
                            JsString::from(name.to_ascii_lowercase()),
                            js_string_value(&value),
                            false,
                            context,
                        );
                    }
                }
            }
        }
    }
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from(HEADERS_KEY),
        JsValue::from(map),
        Attribute::empty(),
    );
    for (name, function) in [
        ("get", NativeFunction::from_fn_ptr(js_headers_class_get)),
        ("set", NativeFunction::from_fn_ptr(js_headers_class_set)),
        (
            "append",
            NativeFunction::from_fn_ptr(js_headers_class_append),
        ),
        ("has", NativeFunction::from_fn_ptr(js_headers_class_has)),
        (
            "delete",
            NativeFunction::from_fn_ptr(js_headers_class_delete),
        ),
        (
            "forEach",
            NativeFunction::from_fn_ptr(js_headers_class_for_each),
        ),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(JsValue::from(object.build()))
}

fn headers_map(this: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    this.as_object()
        .and_then(|object| object.get(JsString::from(HEADERS_KEY), context).ok())
        .and_then(|value| value.as_object())
        .ok_or_else(|| host_error("invalid Headers receiver"))
}

fn js_headers_class_get(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let map = headers_map(this, context)?;
    match map.get(JsString::from(name.to_ascii_lowercase()), context) {
        Ok(value) if !value.is_undefined() => Ok(value),
        _ => Ok(JsValue::null()),
    }
}

fn js_headers_class_set(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let value = string_arg(args, 1, context).unwrap_or_default();
    let map = headers_map(this, context)?;
    map.set(
        JsString::from(name.to_ascii_lowercase()),
        js_string_value(&value),
        false,
        context,
    )?;
    Ok(JsValue::undefined())
}

fn js_headers_class_append(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    js_headers_class_set(this, args, context)
}

fn js_headers_class_has(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let map = headers_map(this, context)?;
    Ok(JsValue::from(map.has_property(
        JsString::from(name.to_ascii_lowercase()),
        context,
    )?))
}

fn js_headers_class_delete(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = string_arg(args, 0, context).unwrap_or_default();
    let map = headers_map(this, context)?;
    let _ = map.delete_property_or_throw(JsString::from(name.to_ascii_lowercase()), context);
    Ok(JsValue::undefined())
}

fn js_headers_class_for_each(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(callback) = args.first().and_then(JsValue::as_function) else {
        return Ok(JsValue::undefined());
    };
    let map = headers_map(this, context)?;
    for key in map.own_property_keys(context)? {
        if let boa_engine::property::PropertyKey::String(name) = key {
            let value = map.get(name.clone(), context)?;
            callback.call(
                &JsValue::undefined(),
                &[value, JsValue::from(name)],
                context,
            )?;
        }
    }
    Ok(JsValue::undefined())
}

fn js_request_construct(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let url = string_arg(args, 0, context).unwrap_or_default();
    let mut method = "GET".to_owned();
    let mut body = js_string_value("");
    let mut headers_map: Option<JsValue> = None;
    let mut signal: Option<JsValue> = None;
    if let Some(init) = args.get(1).and_then(JsValue::as_object) {
        if let Ok(value) = init.get(JsString::from("method"), context) {
            method = value_to_display(&value, context);
        }
        if let Ok(value) = init.get(JsString::from("body"), context)
            && !value.is_null_or_undefined()
        {
            // Keep the original value so fetch can recognize FormData/Blob
            // bodies and build a multipart request from them.
            body = value;
        }
        if let Ok(headers) = init.get(JsString::from("headers"), context) {
            let built = js_headers_construct(&JsValue::undefined(), &[headers], context)?;
            if let Some(built) = built.as_object()
                && let Ok(map) = built.get(JsString::from(HEADERS_KEY), context)
            {
                headers_map = Some(map);
            }
        }
        if let Ok(value) = init.get(JsString::from("signal"), context)
            && !value.is_null_or_undefined()
        {
            signal = Some(value);
        }
    }
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from(REQUEST_KEY),
            JsValue::from(true),
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_url"),
            js_string_value(&url),
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_method"),
            js_string_value(&method),
            Attribute::empty(),
        )
        .property(JsString::from("__nexium_body"), body, Attribute::empty());
    if let Some(map) = headers_map {
        object.property(JsString::from(HEADERS_KEY), map, Attribute::empty());
    }
    if let Some(signal) = signal {
        object.property(
            JsString::from("__nexium_signal"),
            signal,
            Attribute::empty(),
        );
    }
    Ok(JsValue::from(object.build()))
}

/// Whether an `AbortSignal`-shaped object is aborted, honouring both the
/// script-visible `aborted` property and the host-written hidden flag.
pub(crate) fn signal_is_aborted(signal: &JsObject, context: &mut Context) -> bool {
    if signal
        .get(JsString::from("__nexium_aborted"), context)
        .ok()
        .and_then(|value| value.as_boolean())
        .unwrap_or(false)
    {
        return true;
    }
    signal
        .get(JsString::from("aborted"), context)
        .ok()
        .and_then(|value| value.as_boolean())
        .unwrap_or(false)
}

/// The stable host id previously assigned to this signal object, if any.
pub(crate) fn signal_id_of(signal: &JsObject, context: &mut Context) -> Option<u64> {
    signal
        .get(JsString::from("__nexium_signal_id"), context)
        .ok()
        .and_then(|value| value.as_number())
        .map(|value| value as u64)
}

/// The signal's stable host id, assigning (and stamping) one on first use so
/// signals created as plain objects can still cancel pending tasks.
pub(crate) fn signal_id_for(signal: &JsObject, context: &mut Context) -> u64 {
    if let Some(id) = signal_id_of(signal, context) {
        return id;
    }
    let id = SIGNAL_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = signal.set(
        JsString::from("__nexium_signal_id"),
        JsValue::from(id as f64),
        false,
        context,
    );
    id
}

fn js_abort_construct(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let realm = context.realm().clone();
    let signal_id = SIGNAL_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
    let listeners = JsValue::from(ObjectInitializer::new(context).build());
    let mut signal = ObjectInitializer::new(context);
    signal
        .property(
            JsString::from("aborted"),
            JsValue::from(false),
            Attribute::all(),
        )
        .property(
            JsString::from("reason"),
            JsValue::undefined(),
            Attribute::all(),
        )
        .property(JsString::from("onabort"), JsValue::null(), Attribute::all())
        .property(
            JsString::from("__nexium_aborted"),
            JsValue::from(false),
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_signal_id"),
            JsValue::from(signal_id as f64),
            Attribute::empty(),
        )
        .property(
            JsString::from("__nexium_abort_listeners"),
            listeners,
            Attribute::empty(),
        );
    for (name, function) in [
        (
            "addEventListener",
            NativeFunction::from_fn_ptr(js_signal_add_event_listener),
        ),
        (
            "removeEventListener",
            NativeFunction::from_fn_ptr(js_signal_remove_event_listener),
        ),
        (
            "throwIfAborted",
            NativeFunction::from_fn_ptr(js_signal_throw_if_aborted),
        ),
    ] {
        signal.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let signal = signal.build();
    let mut object = ObjectInitializer::new(context);
    object
        .property(
            JsString::from("signal"),
            JsValue::from(signal),
            Attribute::all(),
        )
        .property(
            JsString::from("abort"),
            NativeFunction::from_fn_ptr(js_abort).to_js_function(&realm),
            Attribute::all(),
        );
    Ok(JsValue::from(object.build()))
}

fn js_signal_add_event_listener(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let event = string_arg(args, 0, context).unwrap_or_default();
    let Some(listener) = args.get(1) else {
        return Ok(JsValue::undefined());
    };
    if event == "abort" && listener.as_function().is_some() {
        let listeners = object
            .get(JsString::from("__nexium_abort_listeners"), context)
            .ok()
            .and_then(|value| value.as_object());
        let listeners = match listeners {
            Some(listeners) => listeners,
            None => {
                let created = ObjectInitializer::new(context).build();
                let _ = object.set(
                    JsString::from("__nexium_abort_listeners"),
                    JsValue::from(created.clone()),
                    false,
                    context,
                );
                created
            }
        };
        let length = listeners
            .get(JsString::from("length"), context)
            .ok()
            .and_then(|value| value.as_number())
            .unwrap_or(0.0) as usize;
        let _ = listeners.set(
            JsString::from(length.to_string()),
            listener.clone(),
            false,
            context,
        );
        let _ = listeners.set(
            JsString::from("length"),
            JsValue::from((length + 1) as f64),
            false,
            context,
        );
    }
    Ok(JsValue::undefined())
}

fn js_signal_remove_event_listener(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}

fn js_signal_throw_if_aborted(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let Some(signal) = this.as_object()
        && signal_is_aborted(&signal, context)
    {
        return Err(host_error("AbortError: the operation was aborted"));
    }
    Ok(JsValue::undefined())
}

fn js_abort(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let Some(signal) = object
        .get(JsString::from("signal"), context)
        .ok()
        .and_then(|value| value.as_object())
    else {
        return Ok(JsValue::undefined());
    };
    if signal_is_aborted(&signal, context) {
        return Ok(JsValue::undefined());
    }
    let _ = signal.set(
        JsString::from("aborted"),
        JsValue::from(true),
        false,
        context,
    );
    let _ = signal.set(
        JsString::from("__nexium_aborted"),
        JsValue::from(true),
        false,
        context,
    );
    let reason = args
        .first()
        .filter(|value| !value.is_null_or_undefined())
        .cloned()
        .unwrap_or_else(|| js_string_value("aborted"));
    let _ = signal.set(JsString::from("reason"), reason, false, context);
    // Cancel any in-flight fetch tasks bound to this signal right away;
    // their promises reject with AbortError from here.
    if let Some(id) = signal_id_of(&signal, context) {
        super::fetch::abort_signal_tasks(context, id);
    }
    let mut event = ObjectInitializer::new(context);
    event
        .property(
            JsString::from("type"),
            js_string_value("abort"),
            Attribute::all(),
        )
        .property(
            JsString::from("target"),
            JsValue::from(signal.clone()),
            Attribute::all(),
        );
    let event = JsValue::from(event.build());
    if let Ok(handler) = signal.get(JsString::from("onabort"), context)
        && let Some(function) = handler.as_function()
    {
        let _ = function.call(&JsValue::from(signal.clone()), &[event.clone()], context);
    }
    if let Ok(listeners) = signal.get(JsString::from("__nexium_abort_listeners"), context)
        && let Some(listeners) = listeners.as_object()
    {
        let count = listeners
            .get(JsString::from("length"), context)
            .ok()
            .and_then(|value| value.as_number())
            .unwrap_or(0.0) as usize;
        for index in 0..count {
            if let Ok(listener) = listeners.get(index, context)
                && let Some(function) = listener.as_function()
            {
                let _ = function.call(&JsValue::from(signal.clone()), &[event.clone()], context);
            }
        }
    }
    Ok(JsValue::undefined())
}

// ---------------------------------------------------------------------------
// Storage / History / Performance / Screen
// ---------------------------------------------------------------------------

fn storage_get_item(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let key = string_arg(args, 0, context).unwrap_or_default();
    let session = storage_is_session(this, context);
    let value = with_state(|state| {
        if session {
            state.session_storage.get(&key).cloned()
        } else {
            state.local_storage.get(&key).cloned()
        }
    })
    .flatten();
    Ok(value
        .map(|value| js_string_value(&value))
        .unwrap_or(JsValue::null()))
}

/// Size of one storage entry for quota accounting.
///
/// Choice: UTF-16 code-unit length × 2 bytes per code unit, matching how
/// browsers meter Web Storage (JavaScript strings are UTF-16). ASCII thus
/// costs 2 bytes per character; astral characters cost 4 (a surrogate pair).
fn storage_entry_size(key: &str, value: &str) -> usize {
    (key.encode_utf16().count() + value.encode_utf16().count()) * 2
}

fn storage_set_item(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let key = string_arg(args, 0, context).unwrap_or_default();
    let value = string_arg(args, 1, context).unwrap_or_default();
    let session = storage_is_session(this, context);
    let entry_size = storage_entry_size(&key, &value);
    // Returns `false` only when the write would exceed a non-zero quota;
    // in that case the map is left unchanged. A missing runtime state
    // (`None`) preserves the historical no-op success behaviour.
    let allowed = with_state(|state| {
        let store = if session {
            &mut state.session_storage
        } else {
            &mut state.local_storage
        };
        let quota = state.storage_quota_bytes;
        if quota != 0 {
            // Projected total = current total − old entry (if replacing)
            // + new entry, so replacing a key credits its old size.
            let current = store
                .iter()
                .map(|(existing_key, existing_value)| {
                    storage_entry_size(existing_key, existing_value)
                })
                .fold(0usize, usize::saturating_add);
            let old_size = store
                .get(&key)
                .map(|existing_value| storage_entry_size(&key, existing_value))
                .unwrap_or(0);
            let projected = current.saturating_sub(old_size).saturating_add(entry_size);
            if projected > quota {
                return false;
            }
        }
        store.insert(key, value);
        true
    })
    .unwrap_or(true);
    if !allowed {
        return Err(host_error(
            "QuotaExceededError: failed to execute 'setItem' on 'Storage': \\
             the storage quota has been exceeded",
        ));
    }
    Ok(JsValue::undefined())
}

fn storage_remove_item(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let key = string_arg(args, 0, context).unwrap_or_default();
    let session = storage_is_session(this, context);
    with_state(|state| {
        if session {
            state.session_storage.remove(&key);
        } else {
            state.local_storage.remove(&key);
        }
    });
    Ok(JsValue::undefined())
}

fn storage_clear(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let session = storage_is_session(this, context);
    with_state(|state| {
        if session {
            state.session_storage.clear();
        } else {
            state.local_storage.clear();
        }
    });
    Ok(JsValue::undefined())
}

fn storage_key(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let index = args.first().and_then(JsValue::as_number).unwrap_or(0.0) as usize;
    let session = storage_is_session(this, context);
    let key = with_state(|state| {
        let mut keys: Vec<&String> = if session {
            state.session_storage.keys().collect()
        } else {
            state.local_storage.keys().collect()
        };
        keys.sort();
        keys.get(index).map(|key| (*key).clone())
    })
    .flatten();
    Ok(key
        .map(|key| js_string_value(&key))
        .unwrap_or(JsValue::null()))
}

fn storage_length(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let session = storage_is_session(this, context);
    let length = with_state(|state| {
        if session {
            state.session_storage.len()
        } else {
            state.local_storage.len()
        }
    })
    .unwrap_or(0);
    Ok(JsValue::from(length as f64))
}

fn storage_is_session(this: &JsValue, context: &mut Context) -> bool {
    this.as_object()
        .and_then(|object| object.get(JsString::from("__nexium_session"), context).ok())
        .and_then(|value| value.as_boolean())
        .unwrap_or(false)
}

fn build_storage(session: bool, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from("__nexium_session"),
        JsValue::from(session),
        Attribute::empty(),
    );
    for (name, function) in [
        ("getItem", NativeFunction::from_fn_ptr(storage_get_item)),
        ("setItem", NativeFunction::from_fn_ptr(storage_set_item)),
        (
            "removeItem",
            NativeFunction::from_fn_ptr(storage_remove_item),
        ),
        ("clear", NativeFunction::from_fn_ptr(storage_clear)),
        ("key", NativeFunction::from_fn_ptr(storage_key)),
    ] {
        object.property(
            JsString::from(name),
            function.to_js_function(&realm),
            Attribute::all(),
        );
    }
    let storage = {
        let length_getter = NativeFunction::from_fn_ptr(storage_length).to_js_function(&realm);
        object.accessor(
            JsString::from("length"),
            Some(length_getter),
            None,
            Attribute::all(),
        );
        object.build()
    };
    Ok(storage)
}

fn install_storage(context: &mut Context) -> JsResult<()> {
    let local = build_storage(false, context)?;
    let session = build_storage(true, context)?;
    context.register_global_property(JsString::from("localStorage"), local, Attribute::all())?;
    context.register_global_property(JsString::from("sessionStorage"), session, Attribute::all())
}

// ---------------------------------------------------------------------------
// History API + live Location
//
// Semantics chosen here (documented for tests/callers):
// * The per-document stack lives in `JsState` (`history_stack`/
//   `history_index`), seeded with the initial document URL and `null`
//   state. `JsState.base_url` always mirrors the current entry URL.
// * `pushState` never fires `popstate`. It (and `replaceState`) fire
//   `hashchange` synchronously iff the fragment changed *and* every other
//   URL component stayed the same (same-document fragment-only change) —
//   the behaviour Chrome exhibits for fragment-only `pushState` calls.
// * Traversal (`back`/`forward`/`go`) clamps to the stack bounds, is a
//   no-op (no event) when the index does not actually change (including
//   `go(0)`, which would otherwise reload — reloading belongs to the
//   browser layer), and otherwise dispatches `popstate` synchronously
//   during the history call, followed by `hashchange` when the traversal
//   crossed a fragment-only change. Synchronous dispatch matches the
//   runtime's other host events (`dispatch_named_event`).
// * `location.hash`/`href`/`assign`/`replace` with a same-document URL
//   (fragment-only) create/replace a history entry preserving the current
//   entry state, update `base_url`, and fire `hashchange` on a fragment
//   change — no document reload, no `popstate`. Different-path same-origin
//   URLs update the JS-visible URL/entry best-effort without reloading
//   (the browser layer owns cross-document navigation/tab sync; see the
//   follow-up note on `location_navigate`). Cross-origin targets are
//   left untouched for the same reason.
// ---------------------------------------------------------------------------

fn ensure_history_seeded(state: &mut JsState) {
    if state.history_stack.is_empty() {
        state.history_stack.push(HistoryEntryState {
            state: serde_json::Value::Null,
            url: state.base_url.as_str().to_owned(),
        });
        state.history_index = 0;
    } else if state.history_index >= state.history_stack.len() {
        state.history_index = state.history_stack.len() - 1;
    }
}

/// Origin-tuple equality (scheme/host/port) used for the History API
/// same-origin checks and same-document location navigations.
fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Every URL component except the fragment is equal: the two URLs name the
/// same document, differing only (possibly) in fragment.
fn same_except_fragment(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.username() == b.username()
        && a.password() == b.password()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
        && a.path() == b.path()
        && a.query() == b.query()
}

fn dispatch_hashchange_if_fragment_changed(old: &Url, new: &Url, context: &mut Context) {
    if old.fragment() != new.fragment() && same_except_fragment(old, new) {
        events::dispatch_hashchange(old.as_str(), new.as_str(), context);
    }
}

fn history_state_json(value: &JsValue, context: &mut Context) -> serde_json::Value {
    if value.is_null_or_undefined() {
        return serde_json::Value::Null;
    }
    indexeddb::js_to_json(value, context, 0).unwrap_or(serde_json::Value::Null)
}

fn install_history(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    let history = {
        let mut object = ObjectInitializer::new(context);
        for (name, function) in [
            ("pushState", js_history_push_state as _),
            ("replaceState", js_history_replace_state as _),
            ("back", js_history_back as _),
            ("forward", js_history_forward as _),
            ("go", js_history_go as _),
        ] {
            object.property(
                JsString::from(name),
                NativeFunction::from_fn_ptr(function).to_js_function(&realm),
                Attribute::all(),
            );
        }
        object.accessor(
            JsString::from("length"),
            Some(NativeFunction::from_fn_ptr(js_history_get_length).to_js_function(&realm)),
            None,
            Attribute::all(),
        );
        object.accessor(
            JsString::from("state"),
            Some(NativeFunction::from_fn_ptr(js_history_get_state).to_js_function(&realm)),
            None,
            Attribute::all(),
        );
        object.build()
    };
    context.register_global_property(
        JsString::from("history"),
        JsValue::from(history),
        Attribute::all(),
    )?;
    // `window.onpopstate` / `window.onhashchange` property handlers, backed
    // by the document-node listener store (window listeners resolve to the
    // document node, exactly like `window.onload` in `events`).
    for (name, get, set) in [
        (
            "onpopstate",
            js_get_window_popstate as _,
            js_set_window_popstate as _,
        ),
        (
            "onhashchange",
            js_get_window_hashchange as _,
            js_set_window_hashchange as _,
        ),
    ] {
        let descriptor = PropertyDescriptor::builder()
            .get(NativeFunction::from_fn_ptr(get).to_js_function(&realm))
            .set(NativeFunction::from_fn_ptr(set).to_js_function(&realm))
            .enumerable(true)
            .configurable(true)
            .build();
        context.global_object().define_property_or_throw(
            JsString::from(name),
            descriptor,
            context,
        )?;
    }
    Ok(())
}

fn js_get_window_popstate(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    events::get_property_listener(this, "popstate", context)
}

fn js_set_window_popstate(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    events::set_property_listener(this, "popstate", args, context)
}

fn js_get_window_hashchange(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    events::get_property_listener(this, "hashchange", context)
}

fn js_set_window_hashchange(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    events::set_property_listener(this, "hashchange", args, context)
}

fn js_history_get_length(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    let length = with_state(|state| {
        ensure_history_seeded(state);
        state.history_stack.len()
    })
    .unwrap_or(1);
    Ok(JsValue::from(length as f64))
}

fn js_history_get_state(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = with_state(|state| {
        ensure_history_seeded(state);
        state.history_stack[state.history_index].state.clone()
    })
    .unwrap_or(serde_json::Value::Null);
    Ok(indexeddb::json_to_js(&state, context))
}

/// Resolve a `pushState`/`replaceState` URL argument against the current
/// URL. Absent/`null`/`undefined` keeps the current URL.
fn resolve_history_argument(
    args: &[JsValue],
    current: &Url,
    context: &mut Context,
    method: &str,
) -> JsResult<Url> {
    match string_arg(args, 2, context) {
        Some(input) => current.join(&input).map_err(|_| {
            host_error(format!(
                "SyntaxError: Failed to execute '{method}' on 'History': '{input}' is not a valid URL"
            ))
        }),
        None => Ok(current.clone()),
    }
}

fn js_history_push_state(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let state_json = history_state_json(&args.first().cloned().unwrap_or(JsValue::null()), context);
    let current = with_state(|state| state.base_url.clone())
        .ok_or_else(|| host_error("History runtime is not active"))?;
    let new_url = resolve_history_argument(args, &current, context, "pushState")?;
    if !same_origin(&current, &new_url) {
        return Err(host_error(
            "SecurityError: Failed to execute 'pushState' on 'History': Cannot change the origin of the document",
        ));
    }
    let old_url = current.clone();
    with_state(|state| {
        ensure_history_seeded(state);
        state.history_stack.truncate(state.history_index + 1);
        state.history_stack.push(HistoryEntryState {
            state: state_json,
            url: new_url.as_str().to_owned(),
        });
        state.history_index = state.history_stack.len() - 1;
        state.base_url = new_url.clone();
    });
    dispatch_hashchange_if_fragment_changed(&old_url, &new_url, context);
    Ok(JsValue::undefined())
}

fn js_history_replace_state(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let state_json = history_state_json(&args.first().cloned().unwrap_or(JsValue::null()), context);
    let current = with_state(|state| state.base_url.clone())
        .ok_or_else(|| host_error("History runtime is not active"))?;
    let new_url = resolve_history_argument(args, &current, context, "replaceState")?;
    if !same_origin(&current, &new_url) {
        return Err(host_error(
            "SecurityError: Failed to execute 'replaceState' on 'History': Cannot change the origin of the document",
        ));
    }
    let old_url = current.clone();
    with_state(|state| {
        ensure_history_seeded(state);
        let index = state.history_index;
        state.history_stack[index] = HistoryEntryState {
            state: state_json,
            url: new_url.as_str().to_owned(),
        };
        state.base_url = new_url.clone();
    });
    dispatch_hashchange_if_fragment_changed(&old_url, &new_url, context);
    Ok(JsValue::undefined())
}

fn traverse_history(delta: i64, context: &mut Context) {
    let outcome = with_state(|state| {
        ensure_history_seeded(state);
        let last = state.history_stack.len() as i64 - 1;
        let current = state.history_index as i64;
        let target = (current + delta).clamp(0, last.max(0));
        if target == current {
            return None;
        }
        let old_url = state.base_url.clone();
        state.history_index = target as usize;
        let entry = state.history_stack[state.history_index].clone();
        let new_url = Url::parse(&entry.url).unwrap_or_else(|_| state.base_url.clone());
        state.base_url = new_url.clone();
        Some((old_url, new_url, entry.state))
    });
    let Some((old_url, new_url, state_json)) = outcome.flatten() else {
        return;
    };
    events::dispatch_popstate(indexeddb::json_to_js(&state_json, context), context);
    dispatch_hashchange_if_fragment_changed(&old_url, &new_url, context);
}

fn js_history_back(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    traverse_history(-1, context);
    Ok(JsValue::undefined())
}

fn js_history_forward(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    traverse_history(1, context);
    Ok(JsValue::undefined())
}

fn js_history_go(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    // `go()` with no (or an undefined) delta behaves as `back()`; a
    // non-numeric delta coerces to 0, i.e. a clamped no-op here.
    let delta = match args.first() {
        Some(value) if !value.is_undefined() => {
            value.as_number().map(|number| number as i64).unwrap_or(0)
        }
        _ => -1,
    };
    traverse_history(delta, context);
    Ok(JsValue::undefined())
}

// --- Location accessors (installed by `mod::install_location`) ------------
//
// Every getter reads the single live current URL (`JsState.base_url`, kept
// in sync with the current history entry), never a static snapshot.

fn current_location_url() -> Option<Url> {
    with_state(|state| state.base_url.clone())
}

pub(crate) fn js_location_get_href(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| url.as_str().to_owned())
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_protocol(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| format!("{}:", url.scheme()))
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_host(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| match (url.host_str(), url.port()) {
                (Some(host), Some(port)) => format!("{host}:{port}"),
                (Some(host), None) => host.to_owned(),
                (None, _) => String::new(),
            })
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_hostname(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_port(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .and_then(|url| url.port().map(|port| port.to_string()))
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_pathname(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| url.path().to_owned())
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_search(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| {
                url.query()
                    .map(|query| format!("?{query}"))
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_hash(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| {
                url.fragment()
                    .map(|fragment| format!("#{fragment}"))
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
    ))
}

pub(crate) fn js_location_get_origin(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(js_string_value(
        &current_location_url()
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default(),
    ))
}

/// Shared same-document navigation for the `location` setters and
/// `assign`/`replace`: creates (or, with `replace`, rewrites) the history
/// entry while preserving the current entry state, syncs `base_url`, and
/// fires `hashchange` when the fragment changed on an otherwise identical
/// URL. No reload and no `popstate` — those belong to traversal.
///
/// Follow-up for the browser layer: a different-path same-origin URL is
/// recorded in the JS-visible stack/URL above but the document is *not*
/// reloaded and the browser tab's own URL/history are not yet reconciled
/// (pending-navigation / `Tab.history` sync in `browser/mod.rs` +
/// `interaction/mod.rs` is owned elsewhere). Cross-origin targets are a
/// no-op here for the same reason.
fn location_navigate(new_url: Url, replace: bool, context: &mut Context) -> JsResult<JsValue> {
    let Some(current) = current_location_url() else {
        return Ok(JsValue::undefined());
    };
    if new_url == current || !same_origin(&current, &new_url) {
        return Ok(JsValue::undefined());
    }
    with_state(|state| {
        ensure_history_seeded(state);
        let preserved = state.history_stack[state.history_index].state.clone();
        let entry = HistoryEntryState {
            state: preserved,
            url: new_url.as_str().to_owned(),
        };
        if replace {
            state.history_stack[state.history_index] = entry;
        } else {
            state.history_stack.truncate(state.history_index + 1);
            state.history_stack.push(entry);
            state.history_index = state.history_stack.len() - 1;
        }
        state.base_url = new_url.clone();
    });
    dispatch_hashchange_if_fragment_changed(&current, &new_url, context);
    Ok(JsValue::undefined())
}

fn resolve_location_argument(args: &[JsValue], context: &mut Context) -> JsResult<Option<Url>> {
    let Some(current) = current_location_url() else {
        return Ok(None);
    };
    let input = string_arg(args, 0, context).unwrap_or_default();
    current
        .join(&input)
        .map(Some)
        .map_err(|_| host_error(format!("Invalid URL: {input}")))
}

pub(crate) fn js_location_set_href(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    match resolve_location_argument(args, context)? {
        Some(new_url) => location_navigate(new_url, false, context),
        None => Ok(JsValue::undefined()),
    }
}

pub(crate) fn js_location_set_hash(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(mut url) = current_location_url() else {
        return Ok(JsValue::undefined());
    };
    let raw = string_arg(args, 0, context).unwrap_or_default();
    let fragment = raw.strip_prefix('#').unwrap_or(&raw);
    if fragment.is_empty() {
        url.set_fragment(None);
    } else {
        url.set_fragment(Some(fragment));
    }
    location_navigate(url, false, context)
}

pub(crate) fn js_location_set_pathname(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(mut url) = current_location_url() else {
        return Ok(JsValue::undefined());
    };
    let path = string_arg(args, 0, context).unwrap_or_default();
    url.set_path(&path);
    location_navigate(url, false, context)
}

pub(crate) fn js_location_set_search(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(mut url) = current_location_url() else {
        return Ok(JsValue::undefined());
    };
    let raw = string_arg(args, 0, context).unwrap_or_default();
    let query = raw.strip_prefix('?').unwrap_or(&raw);
    if query.is_empty() {
        url.set_query(None);
    } else {
        url.set_query(Some(query));
    }
    location_navigate(url, false, context)
}

pub(crate) fn js_location_assign(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    match resolve_location_argument(args, context)? {
        Some(new_url) => location_navigate(new_url, false, context),
        None => Ok(JsValue::undefined()),
    }
}

pub(crate) fn js_location_replace(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    match resolve_location_argument(args, context)? {
        Some(new_url) => location_navigate(new_url, true, context),
        None => Ok(JsValue::undefined()),
    }
}

pub(crate) fn js_location_reload(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    // Reloading is a cross-document navigation owned by the browser layer;
    // there is no pending-navigation channel into `JsState` yet.
    Ok(JsValue::undefined())
}

pub(crate) fn js_location_to_string(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    js_location_get_href(_this, _args, context)
}

fn install_performance(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    let performance = {
        let mut object = ObjectInitializer::new(context);
        object
            .property(
                JsString::from("now"),
                NativeFunction::from_fn_ptr(js_performance_now).to_js_function(&realm),
                Attribute::all(),
            )
            .property(
                JsString::from("timeOrigin"),
                JsValue::from(0.0),
                Attribute::all(),
            );
        object.build()
    };
    context.register_global_property(
        JsString::from("performance"),
        JsValue::from(performance),
        Attribute::all(),
    )
}

fn js_performance_now(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    let elapsed =
        with_state(|state| state.start_time.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0);
    Ok(JsValue::from(elapsed))
}

fn js_get_scroll_x(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(JsValue::from(
        with_state(|state| state.scroll_x).unwrap_or(0.0),
    ))
}

fn js_get_scroll_y(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(JsValue::from(
        with_state(|state| state.scroll_y).unwrap_or(0.0),
    ))
}

fn install_screen(context: &mut Context, options: &ScriptOptions) -> JsResult<()> {
    let screen = {
        let mut screen = ObjectInitializer::new(context);
        for (name, value) in [
            ("width", options.viewport_width),
            ("height", options.viewport_height),
            ("availWidth", options.viewport_width),
            ("availHeight", options.viewport_height),
            ("colorDepth", 24.0),
            ("pixelDepth", 24.0),
        ] {
            screen.property(JsString::from(name), JsValue::from(value), Attribute::all());
        }
        screen.build()
    };
    context.register_global_property(
        JsString::from("screen"),
        JsValue::from(screen),
        Attribute::all(),
    )?;
    for (name, value) in [
        ("innerWidth", options.viewport_width),
        ("innerHeight", options.viewport_height),
        ("outerWidth", options.viewport_width),
        ("outerHeight", options.viewport_height),
        ("devicePixelRatio", 1.0),
    ] {
        context.register_global_property(
            JsString::from(name),
            JsValue::from(value),
            Attribute::all(),
        )?;
    }
    // Scroll offsets are live getter-only properties backed by the host
    // scroll state in `JsState` (published via `PageSession` scroll
    // setters): reads always reflect the current host scroll, and script
    // assignments do not stick (no setter is installed).
    let realm = context.realm().clone();
    let scroll_getters: [(&str, boa_engine::native_function::NativeFunctionPointer); 4] = [
        ("scrollX", js_get_scroll_x),
        ("pageXOffset", js_get_scroll_x),
        ("scrollY", js_get_scroll_y),
        ("pageYOffset", js_get_scroll_y),
    ];
    for (name, getter) in scroll_getters {
        let descriptor = PropertyDescriptor::builder()
            .get(NativeFunction::from_fn_ptr(getter).to_js_function(&realm))
            .enumerable(true)
            .configurable(true)
            .build();
        context.global_object().define_property_or_throw(
            JsString::from(name),
            descriptor,
            context,
        )?;
    }
    context.register_global_property(
        JsString::from("__nexium_start"),
        JsValue::from(Instant::now().elapsed().as_secs_f64()),
        Attribute::empty(),
    )
}

// ---------------------------------------------------------------------------
// matchMedia / computed style / structuredClone
// ---------------------------------------------------------------------------

fn js_match_media(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let query = string_arg(args, 0, context).unwrap_or_default();
    let matches = media_query_matches(&query, context);
    let realm = context.realm().clone();
    let mut list = ObjectInitializer::new(context);
    list.property(
        JsString::from("media"),
        js_string_value(&query),
        Attribute::all(),
    )
    .property(
        JsString::from("matches"),
        JsValue::from(matches),
        Attribute::all(),
    )
    .property(
        JsString::from("onchange"),
        JsValue::null(),
        Attribute::all(),
    );
    for name in [
        "addEventListener",
        "removeEventListener",
        "addListener",
        "removeListener",
    ] {
        list.property(
            JsString::from(name),
            NativeFunction::from_fn_ptr(js_noop).to_js_function(&realm),
            Attribute::all(),
        );
    }
    Ok(JsValue::from(list.build()))
}

fn media_query_matches(query: &str, context: &mut Context) -> bool {
    let width = context
        .global_object()
        .get(JsString::from("innerWidth"), context)
        .ok()
        .and_then(|value| value.as_number())
        .unwrap_or(1280.0);
    let height = context
        .global_object()
        .get(JsString::from("innerHeight"), context)
        .ok()
        .and_then(|value| value.as_number())
        .unwrap_or(720.0);
    let query = query.to_ascii_lowercase();
    if query.trim().is_empty() || query.trim() == "all" {
        return true;
    }
    let mut matched_any = false;
    for part in query.split(',') {
        let mut ok = true;
        for feature in part.split('(').skip(1) {
            let feature = feature.split(')').next().unwrap_or("").trim();
            let (name, value) = feature
                .split_once(':')
                .map(|(name, value)| (name.trim(), value.trim()))
                .unwrap_or((feature, ""));
            let number = || {
                value
                    .trim_end_matches("px")
                    .trim_end_matches("em")
                    .parse::<f64>()
                    .ok()
            };
            let value = match name {
                "min-width" => number().is_some_and(|min| width >= min),
                "max-width" => number().is_some_and(|max| width <= max),
                "min-height" => number().is_some_and(|min| height >= min),
                "max-height" => number().is_some_and(|max| height <= max),
                "width" => number().is_some_and(|exact| (width - exact).abs() < 0.5),
                "height" => number().is_some_and(|exact| (height - exact).abs() < 0.5),
                "orientation" => {
                    (value == "portrait" && height > width)
                        || (value == "landscape" && width >= height)
                }
                "prefers-color-scheme" => value == "light",
                "hover" => value != "none",
                "pointer" => value != "none",
                _ => false,
            };
            if !value {
                ok = false;
                break;
            }
        }
        if ok {
            matched_any = true;
            break;
        }
    }
    matched_any
}

fn js_get_computed_style(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(element) = args.first() else {
        return Err(host_error("getComputedStyle requires an element"));
    };
    super::dom::get_style(element, &[], context)
}

fn js_structured_clone(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(value) = args.first() else {
        return Ok(JsValue::undefined());
    };
    // Full structured-clone codec (shared with IndexedDB values and
    // Worker postMessage): preserves undefined, special numbers, bigint,
    // Date/RegExp/Map/Set, binary buffers, Error, and shared/cyclic
    // identity; functions, symbols, and DOM nodes raise DataCloneError.
    let encoded = indexeddb::clone_to_json(value, context)?;
    Ok(indexeddb::clone_from_json(&encoded, context))
}

fn js_request_idle_callback(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let timeout = context
        .global_object()
        .get(JsString::from("setTimeout"), context)?;
    let Some(timeout) = timeout.as_function() else {
        return Ok(JsValue::from(0.0));
    };
    timeout.call(
        &JsValue::undefined(),
        &[
            args.first().cloned().unwrap_or(JsValue::undefined()),
            JsValue::from(1.0),
        ],
        context,
    )
}

fn js_cancel_idle_callback(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let clear = context
        .global_object()
        .get(JsString::from("clearTimeout"), context)?;
    if let Some(clear) = clear.as_function() {
        clear.call(&JsValue::undefined(), args, context)?;
    }
    Ok(JsValue::undefined())
}

fn js_noop(_this: &JsValue, _args: &[JsValue], _context: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}

// ---------------------------------------------------------------------------
// atob / btoa
// ---------------------------------------------------------------------------

fn js_atob(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let input = string_arg(args, 0, context).unwrap_or_default();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(input.trim())
        .map_err(|_| host_error("InvalidCharacterError: invalid base64"))?;
    let text: String = bytes.iter().map(|byte| *byte as char).collect();
    Ok(js_string_value(&text))
}

fn js_btoa(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let input = string_arg(args, 0, context).unwrap_or_default();
    let bytes: Vec<u8> = input
        .chars()
        .map(|character| u8::try_from(character as u32).unwrap_or(b'?'))
        .collect();
    Ok(js_string_value(
        &base64::engine::general_purpose::STANDARD.encode(bytes),
    ))
}
