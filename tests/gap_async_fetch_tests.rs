//! Async networking core: non-blocking `fetch`, mid-flight abort,
//! `Response.arrayBuffer()`/`blob()`/`body` reader, and asynchronous
//! `XMLHttpRequest` on the same task pump.

use std::net::SocketAddr;
use std::time::Duration;

use nexium::{Browser, Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn browser() -> Browser {
    Browser::new(Config::default())
}

const SLOW_MS: u64 = 500;
const BIN_BYTES: [u8; 8] = [0, 255, 1, 128, 10, 13, 0, 99];

fn html(script: &str) -> Vec<u8> {
    format!("<html><body><script>{script}</script></body></html>").into_bytes()
}

/// Local fixture: delayed text endpoint, fast endpoint, exact-byte binary
/// endpoint, and one page per scenario.
async fn spawn_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(handle(stream));
        }
    });
    addr
}

async fn handle(mut stream: TcpStream) {
    let mut buf = vec![0u8; 16 * 1024];
    let Ok(n) = stream.read(&mut buf).await else {
        return;
    };
    if n == 0 {
        return;
    }
    let request = String::from_utf8_lossy(&buf[..n]).to_string();
    let path = request
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_owned();

    let (status, reason, headers, body): (u16, &str, &str, Vec<u8>) = match path.as_str() {
        "/slow" => {
            tokio::time::sleep(Duration::from_millis(SLOW_MS)).await;
            (
                200,
                "OK",
                "Content-Type: text/plain\r\n",
                b"slow-body".to_vec(),
            )
        }
        "/fast" => (
            200,
            "OK",
            "Content-Type: text/plain\r\n",
            b"fast-body".to_vec(),
        ),
        "/bin" => (
            200,
            "OK",
            "Content-Type: application/octet-stream\r\n",
            BIN_BYTES.to_vec(),
        ),
        "/page-nonblocking" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                var order = [];
                var flagSetAfterFetch = false;
                fetch('/slow').then(function (r) { return r.text(); }).then(function (t) {
                  order.push('fetch');
                  document.body.setAttribute('data-text', t);
                  document.body.setAttribute('data-flag', flagSetAfterFetch ? 'set' : 'unset');
                  document.body.setAttribute('data-order', order.join(','));
                });
                flagSetAfterFetch = true;
                order.push('sync');
                setTimeout(function () {
                  order.push('timer');
                  document.body.setAttribute('data-order', order.join(','));
                }, 50);
                "#,
            ),
        ),
        "/page-abort" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                var controller = new AbortController();
                var result = 'pending';
                fetch('/slow', { signal: controller.signal })
                  .then(function () { result = 'resolved'; })
                  .catch(function (e) {
                    result = String(e).indexOf('AbortError') >= 0 ? 'aborted' : ('other:' + String(e));
                  });
                setTimeout(function () { controller.abort(); }, 50);
                fetch('/fast').then(function (r) { return r.text(); }).then(function (t) {
                  document.body.setAttribute('data-fast', t);
                });
                setTimeout(function () {
                  document.body.setAttribute('data-result', result);
                }, 1000);
                "#,
            ),
        ),
        "/page-bin" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                function dump(buf, key) {
                  var b = new Uint8Array(buf);
                  var s = '';
                  for (var i = 0; i < b.length; i++) { s += b[i] + ','; }
                  document.body.setAttribute(key, s);
                }
                fetch('/bin').then(function (r) {
                  var p1 = r.arrayBuffer().then(function (buf) { dump(buf, 'data-ab'); });
                  var p2 = r.blob().then(function (bl) {
                    document.body.setAttribute('data-blob-size', String(bl.size));
                    return bl.arrayBuffer();
                  }).then(function (buf) { dump(buf, 'data-blob'); });
                  var p3 = r.body.getReader().read().then(function (res) {
                    document.body.setAttribute('data-reader-done', String(res.done));
                    if (!res.done) {
                      document.body.setAttribute('data-reader-len', String(res.value.length));
                      var s = '';
                      for (var i = 0; i < res.value.length; i++) { s += res.value[i] + ','; }
                      document.body.setAttribute('data-reader', s);
                    }
                  });
                  return Promise.all([p1, p2, p3]);
                }).then(function () {
                  document.body.setAttribute('data-done', 'yes');
                });
                "#,
            ),
        ),
        "/page-xhr" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                var order = '';
                var xhr = new XMLHttpRequest();
                xhr.open('GET', '/slow', true);
                xhr.onreadystatechange = function () { order += 'r' + xhr.readyState + ','; };
                xhr.onload = function () {
                  order += 'load,';
                  document.body.setAttribute('data-order', order);
                  document.body.setAttribute('data-text', xhr.responseText);
                  document.body.setAttribute('data-status', String(xhr.status));
                  document.body.setAttribute('data-response', String(xhr.response));
                };
                xhr.send();
                order += 'sent,';
                document.body.setAttribute('data-sync', order);
                "#,
            ),
        ),
        "/page-xhr-abort" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                var events = '';
                var xhr = new XMLHttpRequest();
                xhr.open('GET', '/slow', true);
                xhr.onabort = function () {
                  events += 'abort,';
                  document.body.setAttribute('data-abort-state', String(xhr.readyState));
                };
                xhr.onload = function () { events += 'load,'; };
                xhr.onerror = function () { events += 'error,'; };
                xhr.send();
                setTimeout(function () {
                  xhr.abort();
                  document.body.setAttribute('data-after-abort', String(xhr.readyState));
                }, 50);
                setTimeout(function () {
                  document.body.setAttribute('data-events', events);
                }, 900);
                "#,
            ),
        ),
        "/page-xhr-sync" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                var xhr = new XMLHttpRequest();
                var loaded = '';
                xhr.open('GET', '/fast', false);
                xhr.onload = function () { loaded = 'yes'; };
                xhr.send();
                document.body.setAttribute('data-loaded', loaded);
                document.body.setAttribute('data-text', xhr.responseText);
                document.body.setAttribute('data-state', String(xhr.readyState));
                "#,
            ),
        ),
        "/page-xhr-error" => (
            200,
            "OK",
            "Content-Type: text/html\r\n",
            html(
                r#"
                var xhr = new XMLHttpRequest();
                xhr.open('GET', 'http://127.0.0.1:1/nope', true);
                xhr.onload = function () { document.body.setAttribute('data-result', 'load'); };
                xhr.onerror = function () { document.body.setAttribute('data-result', 'error'); };
                xhr.send();
                setTimeout(function () {
                  if (!document.body.hasAttribute('data-result')) {
                    document.body.setAttribute('data-result', 'none');
                  }
                }, 1500);
                "#,
            ),
        ),
        _ => (
            404,
            "Not Found",
            "Content-Type: text/plain\r\n",
            b"nope".to_vec(),
        ),
    };

    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "HTTP/1.1 {status} {reason}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(&body);
    let _ = stream.write_all(&out).await;
    let _ = stream.shutdown().await;
}

#[tokio::test]
async fn fetch_returns_control_before_response() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-nonblocking"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    let attr = |name: &str| page.document.get_attribute(body, name);
    // The synchronous statement after fetch() ran before the (500ms) response:
    // the 50ms timer also fired before the fetch handler.
    assert_eq!(attr("data-order").as_deref(), Some("sync,timer,fetch"));
    assert_eq!(attr("data-flag").as_deref(), Some("set"));
    assert_eq!(attr("data-text").as_deref(), Some("slow-body"));
}

#[tokio::test]
async fn abort_mid_flight_rejects() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-abort"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    let attr = |name: &str| page.document.get_attribute(body, name);
    assert_eq!(attr("data-result").as_deref(), Some("aborted"));
    // A second, independent fetch still completes.
    assert_eq!(attr("data-fast").as_deref(), Some("fast-body"));
}

#[tokio::test]
async fn arraybuffer_and_blob_preserve_binary_bytes() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-bin"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    let attr = |name: &str| page.document.get_attribute(body, name);
    let expected = "0,255,1,128,10,13,0,99,";
    assert_eq!(attr("data-done").as_deref(), Some("yes"));
    assert_eq!(attr("data-ab").as_deref(), Some(expected));
    assert_eq!(attr("data-blob").as_deref(), Some(expected));
    assert_eq!(attr("data-blob-size").as_deref(), Some("8"));
    assert_eq!(attr("data-reader-len").as_deref(), Some("8"));
    assert_eq!(attr("data-reader").as_deref(), Some(expected));
    assert_eq!(attr("data-reader-done").as_deref(), Some("false"));
}

#[tokio::test]
async fn xhr_async_flow() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-xhr"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    let attr = |name: &str| page.document.get_attribute(body, name);
    // send() returned before any response state (2/4) was observed. (The
    // handler is installed after open(), so no r1 event is recorded.)
    assert_eq!(attr("data-sync").as_deref(), Some("sent,"));
    assert_eq!(attr("data-order").as_deref(), Some("sent,r2,r4,load,"));
    assert_eq!(attr("data-text").as_deref(), Some("slow-body"));
    assert_eq!(attr("data-response").as_deref(), Some("slow-body"));
    assert_eq!(attr("data-status").as_deref(), Some("200"));
}

#[tokio::test]
async fn xhr_abort() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-xhr-abort"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    let attr = |name: &str| page.document.get_attribute(body, name);
    assert_eq!(attr("data-events").as_deref(), Some("abort,"));
    assert_eq!(attr("data-abort-state").as_deref(), Some("0"));
    assert_eq!(attr("data-after-abort").as_deref(), Some("0"));
}

#[tokio::test]
async fn xhr_sync_still_blocks() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-xhr-sync"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    let attr = |name: &str| page.document.get_attribute(body, name);
    assert_eq!(attr("data-loaded").as_deref(), Some("yes"));
    assert_eq!(attr("data-text").as_deref(), Some("fast-body"));
    assert_eq!(attr("data-state").as_deref(), Some("4"));
}

#[tokio::test]
async fn xhr_network_error_fires_onerror() {
    let addr = spawn_server().await;
    let browser = browser();
    let page = browser
        .open(&format!("http://{addr}/page-xhr-error"))
        .await
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let body = page.select("body").unwrap().unwrap();
    assert_eq!(
        page.document.get_attribute(body, "data-result").as_deref(),
        Some("error")
    );
}
