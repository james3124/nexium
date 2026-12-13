//! CORS + MIME enforcement (scoping slice 4): cross-origin `fetch()` and
//! ES module loads require a matching `Access-Control-Allow-Origin`,
//! module sources over http(s) require a JavaScript MIME type, and
//! same-origin / `data:` behaviour is unchanged.
//!
//! Two local HTTP servers on different ports act as two origins: the
//! "page" server (`page_addr`) serves the HTML, the "cross" server
//! (`cross_addr`, a different port origin) serves the CORS/MIME-gated
//! resources. Page HTML embeds the cross-origin base, mirroring the
//! scoped-module server pattern in `gap_js_selector_modules_tests.rs`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::thread;

use nexium::{Browser, Config, Page};

fn browser() -> Browser {
    Browser::new(Config::default())
}

async fn load(url: &str) -> Page {
    browser().open(url).await.expect("page")
}

fn out_text(page: &Page) -> String {
    let node = page.select("#out").expect("selector").expect("node");
    page.document.text_content(node)
}

fn errors_join(page: &Page) -> String {
    page.script_errors.join("\n")
}

/// A dependency served from a `data:` URL (no network needed), mirroring
/// the helper in `javascript_tests.rs`.
fn data_module(source: &str) -> String {
    let mut url = String::from("data:text/javascript,");
    for byte in source.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

fn spawn_pair() -> (SocketAddr, SocketAddr) {
    // Cross-origin resource server first so the page server knows its
    // origin and can embed it in the served HTML.
    let cross = spawn_server(String::new());
    let page = spawn_server(format!("http://{cross}"));
    (page, cross)
}

fn spawn_server(cross_base: String) -> SocketAddr {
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
            let text = String::from_utf8_lossy(&request);
            let path = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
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
            let (status, content_type, acao, body) = server_response(&path, &cross_base, &origin);
            let mut head = format!("HTTP/1.1 {status} OK\r\n");
            if let Some(content_type) = content_type {
                head.push_str(&format!("Content-Type: {content_type}\r\n"));
            }
            if let Some(acao) = acao {
                head.push_str(&format!("Access-Control-Allow-Origin: {acao}\r\n"));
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

/// `(status, content_type, access_control_allow_origin, body)`
fn server_response(
    path: &str,
    cross_base: &str,
    origin: &str,
) -> (u16, Option<&'static str>, Option<String>, String) {
    let star = || Some("*".to_owned());
    match path {
        "/fetch-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script>
var results = [];
function record(label, promise) {{
  return promise.then(
    function (r) {{ return r.text().then(function (t) {{ results.push(label + '=' + t); }}); }},
    function () {{ results.push(label + '=rejected'); }}
  );
}}
record('noacao', fetch('{cross_base}/data.txt'))
  .then(function () {{ return record('acao', fetch('{cross_base}/data-acao')); }})
  .then(function () {{ return record('acao-echo', fetch('{cross_base}/data-acao-echo')); }})
  .then(function () {{ return record('cred', fetch('{cross_base}/data-acao', {{ credentials: 'include' }})); }})
  .then(function () {{ return record('same', fetch('/data.txt')); }})
  .then(function () {{ return record('origin', fetch('/echo-origin')); }})
  .then(function () {{
    return fetch('{cross_base}/data-acao', {{ mode: 'no-cors' }}).then(
      function (r) {{ return r.text().then(function (t) {{ results.push('nocors=' + r.status + ':' + JSON.stringify(t)); }}); }},
      function () {{ results.push('nocors=rejected'); }}
    );
  }})
  .then(function () {{ document.getElementById('out').textContent = results.join('|'); }});
</script></body>"#
            ),
        ),
        "/module-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module">import {{ value }} from '{cross_base}/module.js'; document.getElementById('out').textContent = value;</script></body>"#
            ),
        ),
        "/module-acao-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module">import {{ value }} from '{cross_base}/module-acao.js'; document.getElementById('out').textContent = value;</script></body>"#
            ),
        ),
        "/module-ok-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module">import {{ value }} from '{cross_base}/module-ok.js'; document.getElementById('out').textContent = value;</script></body>"#
            ),
        ),
        "/module-plain-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module">import {{ value }} from '{cross_base}/module-plain.js'; document.getElementById('out').textContent = value;</script></body>"#
            ),
        ),
        "/module-nomime-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module">import {{ value }} from '{cross_base}/module-nomime.js'; document.getElementById('out').textContent = value;</script></body>"#
            ),
        ),
        "/module-same-page.html" => (
            200,
            Some("text/html"),
            None,
            r#"<!doctype html><body><p id="out">waiting</p><script type="module">import { value } from '/module-same.js'; document.getElementById('out').textContent = value;</script></body>"#
                .to_owned(),
        ),
        "/ext-module-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module" src="{cross_base}/ext-module.js"></script></body>"#
            ),
        ),
        "/ext-module-acao-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module" src="{cross_base}/ext-module-acao.js"></script></body>"#
            ),
        ),
        "/ext-module-plain-page.html" => (
            200,
            Some("text/html"),
            None,
            format!(
                r#"<!doctype html><body><p id="out">waiting</p><script type="module" src="{cross_base}/ext-module-plain.js"></script></body>"#
            ),
        ),
        "/data.txt" => (200, Some("text/plain"), None, "payload".to_owned()),
        "/data-acao" => (200, Some("text/plain"), star(), "payload".to_owned()),
        "/data-acao-echo" => (
            200,
            Some("text/plain"),
            Some(if origin.is_empty() { "*".to_owned() } else { origin.to_owned() }),
            "payload".to_owned(),
        ),
        "/echo-origin" => (200, Some("text/plain"), None, origin.to_owned()),
        "/module.js" => (
            200,
            Some("text/javascript"),
            None,
            "export const value = 'cross-noacao';".to_owned(),
        ),
        "/module-acao.js" => (
            200,
            Some("text/javascript"),
            star(),
            "export const value = 'cross-acao';".to_owned(),
        ),
        "/module-ok.js" => (
            200,
            Some("text/javascript"),
            star(),
            "export const value = 'cross-ok';".to_owned(),
        ),
        "/module-plain.js" => (
            200,
            Some("text/plain"),
            star(),
            "export const value = 'plain-value';".to_owned(),
        ),
        "/module-nomime.js" => (
            200,
            None,
            star(),
            "export const value = 'nomime-value';".to_owned(),
        ),
        "/module-same.js" => (
            200,
            Some("text/javascript"),
            None,
            "export const value = 'same-origin';".to_owned(),
        ),
        "/ext-module.js" => (
            200,
            Some("text/javascript"),
            None,
            "document.getElementById('out').textContent = 'ext-noacao';".to_owned(),
        ),
        "/ext-module-acao.js" => (
            200,
            Some("text/javascript"),
            star(),
            "document.getElementById('out').textContent = 'ext-acao';".to_owned(),
        ),
        "/ext-module-plain.js" => (
            200,
            Some("text/plain"),
            star(),
            "document.getElementById('out').textContent = 'ext-plain';".to_owned(),
        ),
        _ => (404, Some("text/plain"), None, "missing".to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_origin_fetch_requires_acao_and_same_origin_is_unaffected() {
    let (page_addr, _cross_addr) = spawn_pair();
    let page = load(&format!("http://{page_addr}/fetch-page.html")).await;
    // No ACAO -> rejected; ACAO:* and exact-origin ACAO -> resolves with the
    // body; creds-include with ACAO:* -> rejected; same-origin fetch needs
    // no ACAO; the Origin header carries the page origin; `no-cors` yields
    // an opaque response (status 0, empty body).
    assert_eq!(
        out_text(&page),
        format!(
            "noacao=rejected|acao=payload|acao-echo=payload|cred=rejected|same=payload|origin=http://{page_addr}|nocors=0:\"\""
        )
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_origin_module_import_requires_acao() {
    let (page_addr, _cross_addr) = spawn_pair();

    let blocked = load(&format!("http://{page_addr}/module-page.html")).await;
    assert_eq!(out_text(&blocked), "waiting");
    assert!(
        errors_join(&blocked).contains("Access-Control-Allow-Origin"),
        "{:?}",
        blocked.script_errors
    );

    let allowed = load(&format!("http://{page_addr}/module-acao-page.html")).await;
    assert_eq!(out_text(&allowed), "cross-acao");
    assert!(
        allowed.script_errors.is_empty(),
        "{:?}",
        allowed.script_errors
    );

    // Same-origin module imports need no ACAO.
    let same = load(&format!("http://{page_addr}/module-same-page.html")).await;
    assert_eq!(out_text(&same), "same-origin");
    assert!(same.script_errors.is_empty(), "{:?}", same.script_errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_mime_must_be_javascript() {
    let (page_addr, _cross_addr) = spawn_pair();

    // text/plain (with ACAO:*, so MIME is the only failing gate).
    let plain = load(&format!("http://{page_addr}/module-plain-page.html")).await;
    assert_eq!(out_text(&plain), "waiting");
    assert!(
        errors_join(&plain).contains("MIME"),
        "{:?}",
        plain.script_errors
    );

    // Missing Content-Type is also rejected.
    let nomime = load(&format!("http://{page_addr}/module-nomime-page.html")).await;
    assert_eq!(out_text(&nomime), "waiting");
    assert!(
        errors_join(&nomime).contains("MIME"),
        "{:?}",
        nomime.script_errors
    );

    let ok = load(&format!("http://{page_addr}/module-ok-page.html")).await;
    assert_eq!(out_text(&ok), "cross-ok");
    assert!(ok.script_errors.is_empty(), "{:?}", ok.script_errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_module_script_requires_cors_and_js_mime() {
    let (page_addr, _cross_addr) = spawn_pair();

    let blocked = load(&format!("http://{page_addr}/ext-module-page.html")).await;
    assert_eq!(out_text(&blocked), "waiting");
    assert!(
        errors_join(&blocked).contains("Access-Control-Allow-Origin"),
        "{:?}",
        blocked.script_errors
    );

    let allowed = load(&format!("http://{page_addr}/ext-module-acao-page.html")).await;
    assert_eq!(out_text(&allowed), "ext-acao");
    assert!(
        allowed.script_errors.is_empty(),
        "{:?}",
        allowed.script_errors
    );

    let plain = load(&format!("http://{page_addr}/ext-module-plain-page.html")).await;
    assert_eq!(out_text(&plain), "waiting");
    assert!(
        errors_join(&plain).contains("MIME"),
        "{:?}",
        plain.script_errors
    );
}

#[test]
fn data_module_still_loads() {
    let dep = data_module("export const value = 'from-data';");
    let page = browser()
        .load_html(
            "https://js.test/",
            &format!(
                r#"<p id="out"></p><script type="module">
  import {{ value }} from "{dep}";
  document.getElementById("out").textContent = value;
</script>"#
            ),
        )
        .unwrap();
    let node = page.select("#out").unwrap().unwrap();
    assert_eq!(page.document.text_content(node), "from-data");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}
