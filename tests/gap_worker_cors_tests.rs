//! Worker `fetch()` / `importScripts` CORS gate tests.
//!
//! Two local HTTP servers on different ports act as two origins: the
//! "page" server (`page_addr`) serves the HTML and the worker scripts, the
//! "cross" server (`cross_addr`, a different port origin) serves the
//! CORS-gated resources. Worker scripts embed the cross-origin base.
//! The worker origin is its script origin (`page_addr`), so fetches to
//! the cross server are cross-origin from the worker's point of view.
//! Pages are loaded with `Browser::open` (inline pages have no HTTP
//! client) and keep the event loop alive with the bounded `setInterval`
//! poll from `gap_worker_fetch_tests.rs`.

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

const POLL: &str = r"
  var tries = 0;
  var timer = setInterval(function () { if (++tries > 200) clearInterval(timer); }, 10);
";

fn result_page(worker_path: &str) -> String {
    format!(
        r#"<!doctype html><body data-result="" data-error="" data-greeting="" data-import-error=""><script>
  var worker = new Worker('{worker_path}');
  worker.onmessage = function (event) {{
    document.body.setAttribute('data-result', String(event.data.result));
    document.body.setAttribute('data-greeting', String(event.data.greeting));
    document.body.setAttribute('data-import-error', String(event.data.error));
    clearInterval(timer);
  }};
  worker.onerror = function (event) {{
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  }};
  worker.postMessage({{ value: 21 }});
  {POLL}
</script></body>"#
    )
}

/// Sequential worker fetch chain covering: no-ACAO rejection, ACAO:*
/// success, credentialed `*` rejection, same-origin unaffected, `Origin`
/// header carrying the worker origin, `same-origin` mode pre-dispatch
/// rejection, `no-cors` opaque response, non-simple preflight, and an
/// unknown mode.
fn fetch_worker(cross_base: &str) -> String {
    format!(
        r"
self.onmessage = function (event) {{
  var results = [];
  function step(label, promise) {{
    return promise.then(
      function (r) {{ return r.text().then(function (t) {{ results.push(label + '=' + t); }}); }},
      function () {{ results.push(label + '=rejected'); }}
    );
  }}
  var chain = Promise.resolve();
  chain = chain.then(function () {{ return step('noacao', fetch('{cross_base}/data.txt')); }});
  chain = chain.then(function () {{ return step('acao', fetch('{cross_base}/data-acao')); }});
  chain = chain.then(function () {{
    return step('cred', fetch('{cross_base}/data-acao', {{ credentials: 'include' }}));
  }});
  chain = chain.then(function () {{ return step('same', fetch('/data.txt')); }});
  chain = chain.then(function () {{ return step('origin', fetch('{cross_base}/echo-origin')); }});
  chain = chain.then(function () {{
    return step('samemode', fetch('{cross_base}/data-acao', {{ mode: 'same-origin' }}));
  }});
  chain = chain.then(function () {{
    return fetch('{cross_base}/data.txt', {{ mode: 'no-cors' }}).then(
      function (r) {{
        return r.text().then(function (t) {{
          results.push('nocors=' + r.status + ':' + JSON.stringify(t) + ':' + r.url);
        }});
      }},
      function () {{ results.push('nocors=rejected'); }}
    );
  }});
  chain = chain.then(function () {{
    return step('preflight', fetch('{cross_base}/preflight-data', {{
      method: 'PUT', headers: {{ 'X-Custom': '1' }}
    }}));
  }});
  chain = chain.then(function () {{
    return step('badmode', fetch('{cross_base}/data-acao', {{ mode: 'banana' }}));
  }});
  chain.then(function () {{ postMessage({{ result: results.join('|') }}); }});
}};
"
    )
}

/// Classic worker that `importScripts` a cross-origin helper at top level
/// and reports whether it threw (caught in the worker, so the page sees
/// the relayed result), the error text, and the helper greeting.
fn import_worker(cross_base: &str, helper_path: &str) -> String {
    format!(
        r"
var importResult;
var importError = '';
try {{
  importScripts('{cross_base}{helper_path}');
  importResult = 'loaded';
}} catch (e) {{
  importResult = 'threw';
  importError = String(e);
}}
self.onmessage = function (event) {{
  postMessage({{
    result: importResult,
    greeting: (typeof helperGreeting !== 'undefined' ? helperGreeting : 'missing'),
    error: importError
  }});
}};
"
    )
}

const HELPER: &str = "var helperGreeting = 'cross-helper';\n";

fn spawn_pair() -> (SocketAddr, SocketAddr) {
    let cross = spawn_server(true, String::new());
    let page = spawn_server(false, format!("http://{cross}"));
    (page, cross)
}

fn spawn_server(is_cross: bool, cross_base: String) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = Vec::new();
            let mut chunk = [0u8; 8192];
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
            let text = String::from_utf8_lossy(&request).into_owned();
            let mut first_line = text.lines().next().unwrap_or_default().split_whitespace();
            let method = first_line.next().unwrap_or("GET").to_owned();
            let path = first_line
                .next()
                .unwrap_or("/")
                .split(['?', '#'])
                .next()
                .unwrap_or("/")
                .to_owned();
            let origin = text
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.trim()
                        .eq_ignore_ascii_case("origin")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_default();
            let (status, content_type, extra_headers, body) = if is_cross {
                cross_response(&method, &path, &origin)
            } else {
                page_response(&path, &cross_base)
            };
            let mut head = format!("HTTP/1.1 {status} OK\r\n");
            if let Some(content_type) = content_type {
                head.push_str(&format!("Content-Type: {content_type}\r\n"));
            }
            for (name, value) in &extra_headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ));
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            let _ = stream.flush();
        }
    });
    addr
}

type ServerResponse = (u16, Option<&'static str>, Vec<(String, String)>, String);

/// `(status, content_type, extra_headers, body)` for the page-origin server.
fn page_response(path: &str, cross_base: &str) -> ServerResponse {
    let none: Vec<(String, String)> = Vec::new();
    match path {
        "/fetch-page.html" => (
            200,
            Some("text/html"),
            none,
            result_page("/worker-fetch.js"),
        ),
        "/worker-fetch.js" => (200, Some("text/javascript"), none, fetch_worker(cross_base)),
        "/import-noacao-page.html" => (
            200,
            Some("text/html"),
            none,
            result_page("/worker-import-noacao.js"),
        ),
        "/worker-import-noacao.js" => (
            200,
            Some("text/javascript"),
            none,
            import_worker(cross_base, "/helper.js"),
        ),
        "/import-acao-page.html" => (
            200,
            Some("text/html"),
            none,
            result_page("/worker-import-acao.js"),
        ),
        "/worker-import-acao.js" => (
            200,
            Some("text/javascript"),
            none,
            import_worker(cross_base, "/helper-acao.js"),
        ),
        "/data.txt" => (200, Some("text/plain"), none, "same-payload".to_owned()),
        _ => (404, Some("text/plain"), none, "missing".to_owned()),
    }
}

/// `(status, content_type, extra_headers, body)` for the cross-origin server.
fn cross_response(method: &str, path: &str, origin: &str) -> ServerResponse {
    let acao_star = || vec![("Access-Control-Allow-Origin".to_owned(), "*".to_owned())];
    match (method, path) {
        ("OPTIONS", "/preflight-data") => (
            200,
            None,
            vec![
                ("Access-Control-Allow-Origin".to_owned(), "*".to_owned()),
                ("Access-Control-Allow-Methods".to_owned(), "*".to_owned()),
                ("Access-Control-Allow-Headers".to_owned(), "*".to_owned()),
            ],
            String::new(),
        ),
        (_, "/data.txt") => (
            200,
            Some("text/plain"),
            Vec::new(),
            "cross-secret".to_owned(),
        ),
        (_, "/data-acao") => (
            200,
            Some("text/plain"),
            acao_star(),
            "cross-payload".to_owned(),
        ),
        (_, "/echo-origin") => (200, Some("text/plain"), acao_star(), origin.to_owned()),
        (_, "/preflight-data") => (
            200,
            Some("text/plain"),
            acao_star(),
            "preflight-payload".to_owned(),
        ),
        (_, "/helper.js") => (200, Some("text/javascript"), Vec::new(), HELPER.to_owned()),
        (_, "/helper-acao.js") => (200, Some("text/javascript"), acao_star(), HELPER.to_owned()),
        _ => (404, Some("text/plain"), Vec::new(), "missing".to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_fetch_cors_gate_mirrors_main_thread() {
    let (page_addr, _cross_addr) = spawn_pair();
    let page = browser()
        .open(&format!("http://{page_addr}/fetch-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    // No ACAO -> rejected; ACAO:* -> body; credentialed `*` -> rejected;
    // same-origin needs no ACAO; Origin carries the worker (script)
    // origin; `same-origin` mode rejects cross-origin pre-dispatch;
    // `no-cors` is opaque (status 0, empty body/URL); a non-simple PUT
    // passes its preflight; an unknown mode rejects.
    assert_eq!(
        attr(&page, "body", "data-result").as_deref(),
        Some(
            format!(
                "noacao=rejected|acao=cross-payload|cred=rejected|same=same-payload|\
                 origin=http://{page_addr}|samemode=rejected|nocors=0:\"\":|\
                 preflight=preflight-payload|badmode=rejected"
            )
            .as_str()
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_import_scripts_cross_origin_requires_acao() {
    let (page_addr, _cross_addr) = spawn_pair();

    // Without ACAO the cross-origin importScripts throws in the worker
    // (caught there and relayed by postMessage, error text included).
    let blocked = browser()
        .open(&format!("http://{page_addr}/import-noacao-page.html"))
        .await
        .expect("page");
    assert!(
        blocked.script_errors.is_empty(),
        "{:?}",
        blocked.script_errors
    );
    assert_eq!(
        attr(&blocked, "body", "data-result").as_deref(),
        Some("threw")
    );
    assert_eq!(
        attr(&blocked, "body", "data-greeting").as_deref(),
        Some("missing")
    );
    let import_error = attr(&blocked, "body", "data-import-error").unwrap_or_default();
    assert!(
        import_error.contains("Access-Control-Allow-Origin"),
        "import error was: {import_error}"
    );

    // With ACAO:* the helper loads and defines its global.
    let allowed = browser()
        .open(&format!("http://{page_addr}/import-acao-page.html"))
        .await
        .expect("page");
    assert!(
        allowed.script_errors.is_empty(),
        "{:?}",
        allowed.script_errors
    );
    assert_eq!(
        attr(&allowed, "body", "data-result").as_deref(),
        Some("loaded")
    );
    assert_eq!(
        attr(&allowed, "body", "data-greeting").as_deref(),
        Some("cross-helper")
    );
}
