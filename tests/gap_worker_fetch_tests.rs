//! Classic worker `fetch` and `importScripts` tests against a local HTTP
//! fixture serving the worker script, helper scripts and JSON payloads.
//!
//! Pages are loaded with `Browser::open` (not `load_html`) because inline
//! offline pages run without an HTTP client, and worker requests need one.
//! Each test page keeps the main-thread event loop alive with the bounded
//! `setInterval` poll used by the existing worker tests (`tests/common`),
//! so a worker that never replies fails the attribute assertion instead of
//! hanging the suite.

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

/// Page harness shared by all worker scenarios: record the posted value on
/// `<body>`, stop polling, and give up after ~2s of polling.
const POLL: &str = r"
  var tries = 0;
  var timer = setInterval(function () { if (++tries > 200) clearInterval(timer); }, 10);
";

fn fetch_page() -> &'static str {
    r#"<!doctype html><body data-value="" data-name="" data-ok="" data-status="" data-text="" data-error=""><script>
  var worker = new Worker('/fetch-worker.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-value', String(event.data.value));
    document.body.setAttribute('data-name', String(event.data.name));
    document.body.setAttribute('data-ok', String(event.data.ok));
    document.body.setAttribute('data-status', String(event.data.status));
    document.body.setAttribute('data-text', String(event.data.text));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
  PLACEHOLDER_POLL
</script></body>"#
    .replace("PLACEHOLDER_POLL", POLL)
    .leak()
}

fn import_page() -> &'static str {
    r#"<!doctype html><body data-value="" data-greeting="" data-error=""><script>
  var worker = new Worker('/import-worker.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-value', String(event.data.value));
    document.body.setAttribute('data-greeting', String(event.data.greeting));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
  PLACEHOLDER_POLL
</script></body>"#
        .replace("PLACEHOLDER_POLL", POLL)
        .leak()
}

fn nested_page() -> &'static str {
    r#"<!doctype html><body data-value="" data-helper="" data-error=""><script>
  var worker = new Worker('/nested/worker.js');
  worker.onmessage = function (event) {
    document.body.setAttribute('data-value', String(event.data.value));
    document.body.setAttribute('data-helper', String(event.data.helper));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
  PLACEHOLDER_POLL
</script></body>"#
        .replace("PLACEHOLDER_POLL", POLL)
        .leak()
}

fn fail_page() -> &'static str {
    r#"<!doctype html><body data-import="" data-fetch="" data-error=""><script>
  var worker = new Worker('/fail-worker.js');
  worker.onmessage = function (event) {
    if (event.data.stage === 'import') {
      document.body.setAttribute('data-import', String(event.data.result));
    }
    if (event.data.stage === 'fetch') {
      document.body.setAttribute('data-fetch', String(event.data.result));
      clearInterval(timer);
    }
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  worker.postMessage({ value: 21 });
  PLACEHOLDER_POLL
</script></body>"#
        .replace("PLACEHOLDER_POLL", POLL)
        .leak()
}

const FETCH_WORKER: &str = r"
self.onmessage = function (event) {
  fetch('/data.json')
    .then(function (response) {
      var ok = response.ok;
      var status = response.status;
      return response.json().then(function (json) {
        return fetch('/data.json').then(function (again) {
          return again.text().then(function (text) {
            postMessage({ value: json.value, name: json.name, ok: ok, status: status, text: text });
          });
        });
      });
    })
    .catch(function () { postMessage({ value: 'fetch-error' }); });
};
";

const IMPORT_WORKER: &str = r"
importScripts('/helper.js');
self.onmessage = function (event) {
  postMessage({ value: helperDouble(event.data.value), greeting: helperGreeting });
};
";

const HELPER: &str = r"
function helperDouble(n) { return n * 2; }
var helperGreeting = 'from-helper';
";

const NESTED_WORKER: &str = r"
importScripts('helper.js');
self.onmessage = function (event) {
  fetch('data.json')
    .then(function (response) { return response.json(); })
    .then(function (json) { postMessage({ value: json.value, helper: helperValue }); })
    .catch(function () { postMessage({ value: 'fetch-error' }); });
};
";

const NESTED_HELPER: &str = r"
var helperValue = 'nested-helper';
";

const FAIL_WORKER: &str = r"
self.onmessage = function (event) {
  var importResult;
  try {
    importScripts('/missing.js');
    importResult = 'loaded';
  } catch (e) {
    importResult = 'threw';
  }
  postMessage({ stage: 'import', result: importResult });
  fetch('ftp://127.0.0.1/data.json')
    .then(function () { postMessage({ stage: 'fetch', result: 'resolved' }); })
    .catch(function () { postMessage({ stage: 'fetch', result: 'rejected' }); });
};
";

fn spawn_worker_server() -> SocketAddr {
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
            let (status, reason, content_type, body) = worker_response(path);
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

fn worker_response(path: &str) -> (u16, &'static str, &'static str, &'static str) {
    match path {
        "/fetch-page.html" => (200, "OK", "text/html", fetch_page()),
        "/fetch-worker.js" => (200, "OK", "text/javascript", FETCH_WORKER),
        "/data.json" => (
            200,
            "OK",
            "application/json",
            r#"{"value":42,"name":"worker-fetch"}"#,
        ),
        "/import-page.html" => (200, "OK", "text/html", import_page()),
        "/import-worker.js" => (200, "OK", "text/javascript", IMPORT_WORKER),
        "/helper.js" => (200, "OK", "text/javascript", HELPER),
        "/nested-page.html" => (200, "OK", "text/html", nested_page()),
        "/nested/worker.js" => (200, "OK", "text/javascript", NESTED_WORKER),
        "/nested/helper.js" => (200, "OK", "text/javascript", NESTED_HELPER),
        "/nested/data.json" => (
            200,
            "OK",
            "application/json",
            r#"{"value":7,"name":"nested-data"}"#,
        ),
        "/fail-page.html" => (200, "OK", "text/html", fail_page()),
        "/fail-worker.js" => (200, "OK", "text/javascript", FAIL_WORKER),
        _ => (404, "Not Found", "text/plain", "missing"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_fetch_posts_parsed_json_and_text_to_page() {
    let addr = spawn_worker_server();
    let page = browser()
        .open(&format!("http://{addr}/fetch-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    assert_eq!(attr(&page, "body", "data-value").as_deref(), Some("42"));
    assert_eq!(
        attr(&page, "body", "data-name").as_deref(),
        Some("worker-fetch")
    );
    assert_eq!(attr(&page, "body", "data-ok").as_deref(), Some("true"));
    assert_eq!(attr(&page, "body", "data-status").as_deref(), Some("200"));
    assert_eq!(
        attr(&page, "body", "data-text").as_deref(),
        Some(r#"{"value":42,"name":"worker-fetch"}"#)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_import_scripts_defines_globals_for_onmessage() {
    let addr = spawn_worker_server();
    let page = browser()
        .open(&format!("http://{addr}/import-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    assert_eq!(attr(&page, "body", "data-value").as_deref(), Some("42"));
    assert_eq!(
        attr(&page, "body", "data-greeting").as_deref(),
        Some("from-helper")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_relative_urls_resolve_against_nested_worker_path() {
    let addr = spawn_worker_server();
    let page = browser()
        .open(&format!("http://{addr}/nested-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    // `fetch('data.json')` and `importScripts('helper.js')` inside
    // `/nested/worker.js` resolve under `/nested/`, not the server root.
    assert_eq!(attr(&page, "body", "data-value").as_deref(), Some("7"));
    assert_eq!(
        attr(&page, "body", "data-helper").as_deref(),
        Some("nested-helper")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_fetch_and_import_scripts_failures_surface_instead_of_hanging() {
    let addr = spawn_worker_server();
    let page = browser()
        .open(&format!("http://{addr}/fail-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    // The 404 script makes `importScripts` throw (caught in the worker);
    // the unsupported-scheme fetch rejects its promise.
    assert_eq!(attr(&page, "body", "data-import").as_deref(), Some("threw"));
    assert_eq!(
        attr(&page, "body", "data-fetch").as_deref(),
        Some("rejected")
    );
}
