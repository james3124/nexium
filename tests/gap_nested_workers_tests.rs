//! Nested Web Worker tests against a local HTTP fixture.
//!
//! A worker constructs its own worker, exchanges messages with it, relays
//! results to the page, and can terminate it. Pages are loaded with
//! `Browser::open` (like `gap_worker_fetch_tests`) because worker requests
//! need an HTTP client. Each page keeps the main-thread event loop alive
//! with a bounded `setInterval` poll, so a worker that never replies fails
//! the attribute assertion instead of hanging the suite.
//!
//! Depth semantics under test: page = depth 0, the first-level worker is
//! depth 1, and nesting is capped at depth 3 (see `MAX_WORKER_DEPTH` in
//! `workers.rs`). A depth-3 worker attempting another `new Worker` throws.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::thread;

use nexium::{Browser, Config, Page};

fn browser() -> Browser {
    Browser::new(Config::default())
}

fn attr(page: &Page, selector: &str, name: &str) -> Option<String> {
    let node = page.select(selector).expect("selector").expect("node");
    page.document.get_attribute(node, name).map(str::to_owned)
}

/// Bounded poll keeping the page's event loop alive for ~2s.
const POLL: &str = r"
  var tries = 0;
  var timer = setInterval(function () { if (++tries > 200) clearInterval(timer); }, 10);
";

fn relay_page() -> &'static str {
    r#"<!doctype html><body data-value="" data-error=""><script>
  POLL_PLACEHOLDER
  var worker = new Worker('/relay-outer.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-value', String(event.data.value));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
</script></body>"#
        .replace("POLL_PLACEHOLDER", POLL)
        .leak()
}

fn deep_page() -> &'static str {
    r#"<!doctype html><body data-value="" data-note="" data-error=""><script>
  POLL_PLACEHOLDER
  var worker = new Worker('/deep/outer.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-value', String(event.data.value));
    document.body.setAttribute('data-note', String(event.data.note));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
</script></body>"#
        .replace("POLL_PLACEHOLDER", POLL)
        .leak()
}

fn terminate_page() -> &'static str {
    r#"<!doctype html><body data-first="" data-terminated="" data-second="" data-error=""><script>
  POLL_PLACEHOLDER
  var worker = new Worker('/term-outer.js');
  worker.onmessage = function (event) {
    if (event.data.stage === 'inner' && document.body.getAttribute('data-first') === '') {
      document.body.setAttribute('data-first', String(event.data.value));
      worker.postMessage({ action: 'terminate' });
    } else if (event.data.stage === 'terminated') {
      document.body.setAttribute('data-terminated', String(event.data.value));
      worker.postMessage({ value: 100 });
    } else if (event.data.stage === 'inner') {
      document.body.setAttribute('data-second', String(event.data.value));
      clearInterval(timer);
    }
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
</script></body>"#
        .replace("POLL_PLACEHOLDER", POLL)
        .leak()
}

fn depth_page() -> &'static str {
    r#"<!doctype html><body data-stage="" data-value="" data-error=""><script>
  POLL_PLACEHOLDER
  var worker = new Worker('/depth1.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-stage', String(event.data.stage));
    document.body.setAttribute('data-value', String(event.data.value));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
</script></body>"#
        .replace("POLL_PLACEHOLDER", POLL)
        .leak()
}

fn error_page() -> &'static str {
    r#"<!doctype html><body data-stage="" data-value="" data-error=""><script>
  POLL_PLACEHOLDER
  var worker = new Worker('/err-outer.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-stage', String(event.data.stage));
    document.body.setAttribute('data-value', String(event.data.value));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
</script></body>"#
        .replace("POLL_PLACEHOLDER", POLL)
        .leak()
}

const RELAY_OUTER: &str = r"
var inner = new Worker('/relay-inner.js');
inner.onmessage = function (event) {
  postMessage({ value: event.data.value });
};
inner.onerror = function (event) {
  postMessage({ stage: 'inner-error', value: String(event.message || 'error') });
};
self.onmessage = function (event) {
  inner.postMessage({ value: event.data.value });
};
";

const RELAY_INNER: &str = r"
self.onmessage = function (event) {
  postMessage({ value: event.data.value * 2 });
};
";

const DEEP_OUTER: &str = r"
var inner = new Worker('inner.js');
inner.onmessage = function (event) {
  postMessage({ value: event.data.value, note: event.data.note });
};
inner.onerror = function (event) {
  postMessage({ value: 'inner-error', note: String(event.message || 'error') });
};
self.onmessage = function (event) {
  inner.postMessage({ value: event.data.value });
};
";

const DEEP_INNER: &str = r"
importScripts('helper.js');
self.onmessage = function (event) {
  fetch('data.json')
    .then(function (response) { return response.json(); })
    .then(function (json) {
      postMessage({ value: deepDouble(event.data.value), note: json.name + ':' + deepNote });
    })
    .catch(function () { postMessage({ value: 'fetch-error', note: 'fetch-error' }); });
};
";

const DEEP_HELPER: &str = r"
function deepDouble(n) { return n * 2; }
var deepNote = 'deep-helper';
";

const TERMINATE_OUTER: &str = r"
var inner = new Worker('/term-inner.js');
inner.onmessage = function (event) {
  postMessage({ stage: 'inner', value: event.data.value });
};
inner.onerror = function (event) {
  postMessage({ stage: 'inner-error', value: String(event.message || 'error') });
};
self.onmessage = function (event) {
  if (event.data.action === 'terminate') {
    inner.terminate();
    postMessage({ stage: 'terminated', value: 'yes' });
    return;
  }
  inner.postMessage({ value: event.data.value });
};
";

const TERMINATE_INNER: &str = r"
self.onmessage = function (event) {
  postMessage({ value: event.data.value * 2 });
};
";

const DEPTH1: &str = r"
var inner = new Worker('/depth2.js');
inner.onmessage = function (event) {
  postMessage({ stage: event.data.stage, value: event.data.value });
};
inner.onerror = function (event) {
  postMessage({ stage: 'error', value: String(event.message || 'error') });
};
self.onmessage = function (event) {
  inner.postMessage({ value: event.data.value });
};
";

const DEPTH2: &str = r"
var inner = new Worker('/depth3.js');
inner.onmessage = function (event) {
  postMessage({ stage: event.data.stage, value: event.data.value });
};
inner.onerror = function (event) {
  postMessage({ stage: 'error', value: String(event.message || 'error') });
};
self.onmessage = function (event) {
  inner.postMessage({ value: event.data.value });
};
";

const DEPTH3: &str = r"
try {
  var inner = new Worker('/depth4.js');
  postMessage({ stage: 'created-depth4', value: 'unexpected' });
} catch (e) {
  postMessage({ stage: 'depth-cap', value: String((e && e.message) || e) });
}
";

const DEPTH4: &str = r"
self.onmessage = function (event) { postMessage({ value: event.data.value }); };
";

const ERROR_OUTER: &str = r"
var inner = new Worker('/err-inner.js');
inner.onmessage = function (event) {
  postMessage({ stage: 'inner-message', value: String(event.data.value) });
};
inner.onerror = function (event) {
  postMessage({ stage: 'inner-error', value: String(event.message || 'error') });
};
self.onmessage = function (event) {
  inner.postMessage({ value: event.data.value });
};
";

const ERROR_INNER: &str = r"
throw new Error('boom-inner');
";

fn spawn_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        request.extend_from_slice(&chunk[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let text = String::from_utf8_lossy(&request);
            let raw_path = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let path = raw_path.split(['?', '#']).next().unwrap_or("/");
            let (status, reason, content_type, body) = response(path);
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    addr
}

fn response(path: &str) -> (u16, &'static str, &'static str, &'static str) {
    match path {
        "/relay-page.html" => (200, "OK", "text/html", relay_page()),
        "/relay-outer.js" => (200, "OK", "text/javascript", RELAY_OUTER),
        "/relay-inner.js" => (200, "OK", "text/javascript", RELAY_INNER),
        "/deep-page.html" => (200, "OK", "text/html", deep_page()),
        "/deep/outer.js" => (200, "OK", "text/javascript", DEEP_OUTER),
        "/deep/inner.js" => (200, "OK", "text/javascript", DEEP_INNER),
        "/deep/helper.js" => (200, "OK", "text/javascript", DEEP_HELPER),
        "/deep/data.json" => (200, "OK", "application/json", r#"{"name":"deep-data"}"#),
        "/terminate-page.html" => (200, "OK", "text/html", terminate_page()),
        "/term-outer.js" => (200, "OK", "text/javascript", TERMINATE_OUTER),
        "/term-inner.js" => (200, "OK", "text/javascript", TERMINATE_INNER),
        "/depth-page.html" => (200, "OK", "text/html", depth_page()),
        "/depth1.js" => (200, "OK", "text/javascript", DEPTH1),
        "/depth2.js" => (200, "OK", "text/javascript", DEPTH2),
        "/depth3.js" => (200, "OK", "text/javascript", DEPTH3),
        "/depth4.js" => (200, "OK", "text/javascript", DEPTH4),
        "/error-page.html" => (200, "OK", "text/html", error_page()),
        "/err-outer.js" => (200, "OK", "text/javascript", ERROR_OUTER),
        "/err-inner.js" => (200, "OK", "text/javascript", ERROR_INNER),
        _ => (404, "Not Found", "text/plain", "missing"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_worker_relays_doubled_value_from_inner_to_page() {
    let addr = spawn_server();
    let page = browser()
        .open(&format!("http://{addr}/relay-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    assert_eq!(attr(&page, "body", "data-value").as_deref(), Some("42"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_inner_worker_fetch_and_import_scripts_inherit_client_and_script_url() {
    let addr = spawn_server();
    let page = browser()
        .open(&format!("http://{addr}/deep-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    // The inner worker doubles via its `importScripts('helper.js')` helper
    // and reads the note from its relative `fetch('data.json')`; both prove
    // the HTTP client and the `/deep/` script URL were inherited. The
    // outer worker also resolved `new Worker('inner.js')` relatively.
    assert_eq!(attr(&page, "body", "data-value").as_deref(), Some("42"));
    assert_eq!(
        attr(&page, "body", "data-note").as_deref(),
        Some("deep-data:deep-helper")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_inner_worker_terminate_stops_responses() {
    let addr = spawn_server();
    let page = browser()
        .open(&format!("http://{addr}/terminate-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    // First exchange succeeded, the outer worker then terminated the inner
    // worker, and its second request got no reply before the bounded poll
    // expired (`data-second` stays at its initial empty value).
    assert_eq!(attr(&page, "body", "data-first").as_deref(), Some("42"));
    assert_eq!(
        attr(&page, "body", "data-terminated").as_deref(),
        Some("yes")
    );
    assert_eq!(attr(&page, "body", "data-second").as_deref(), Some(""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_worker_depth_cap_surfaces_error_without_hanging() {
    let addr = spawn_server();
    let page = browser()
        .open(&format!("http://{addr}/depth-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    assert_eq!(
        attr(&page, "body", "data-stage").as_deref(),
        Some("depth-cap")
    );
    let value = attr(&page, "body", "data-value").unwrap_or_default();
    assert!(
        value.contains("nesting depth"),
        "expected depth-cap message, got {value:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_inner_worker_error_propagates_to_outer_onerror() {
    let addr = spawn_server();
    let page = browser()
        .open(&format!("http://{addr}/error-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    assert_eq!(
        attr(&page, "body", "data-stage").as_deref(),
        Some("inner-error")
    );
    let value = attr(&page, "body", "data-value").unwrap_or_default();
    assert!(
        value.contains("boom-inner"),
        "expected inner error message, got {value:?}"
    );
}
