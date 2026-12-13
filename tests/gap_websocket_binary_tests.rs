use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use nexium::{Browser, Config};
use tokio_tungstenite::tungstenite::Message;

fn browser() -> Browser {
    Browser::new(Config::default())
}

/// Recorded frame: `(is_binary, bytes)` for binary frames, `(false, text
/// bytes)` for text frames.
type FrameLog = Arc<Mutex<Vec<(bool, Vec<u8>)>>>;

/// Echo server: echoes binary frames back unchanged and text frames with an
/// `echo:` prefix, recording every frame it receives.
async fn spawn_echo_server() -> (std::net::SocketAddr, FrameLog) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log: FrameLog = Arc::new(Mutex::new(Vec::new()));
    let server_log = log.clone();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(message)) = socket.next().await {
            match message {
                Message::Binary(bytes) => {
                    server_log.lock().unwrap().push((true, bytes.to_vec()));
                    let _ = socket.send(Message::Binary(bytes)).await;
                }
                Message::Text(text) => {
                    server_log
                        .lock()
                        .unwrap()
                        .push((false, text.as_bytes().to_vec()));
                    let _ = socket
                        .send(Message::Text(format!("echo:{text}").into()))
                        .await;
                }
                _ => {}
            }
        }
    });
    (addr, log)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_binary_blob_round_trip() {
    let (addr, _log) = spawn_echo_server().await;
    let browser = browser();
    let html = format!(
        r#"<body><script>
  var ws = new WebSocket('ws://{addr}');
  ws.onopen = function () {{ ws.send(new Uint8Array([0, 255, 1, 2])); }};
  ws.onmessage = function (event) {{
    var data = event.data;
    document.body.setAttribute('data-is-string', String(typeof data === 'string'));
    document.body.setAttribute('data-size', String(data.size));
    document.body.setAttribute('data-has-arraybuffer', String(typeof data.arrayBuffer));
    data.arrayBuffer().then(function (buffer) {{
      document.body.setAttribute('data-buf-len', String(buffer.byteLength));
      document.body.setAttribute('data-bytes', Array.from(new Uint8Array(buffer)).join(','));
      ws.close();
      clearInterval(timer);
    }});
  }};
  var tries = 0;
  var timer = setInterval(function () {{ if (++tries > 200) clearInterval(timer); }}, 10);
</script></body>"#
    );
    let page = browser.load_html("http://ws.test/", &html).expect("page");
    let body = page.select("body").unwrap().unwrap();
    assert_eq!(
        page.document.get_attribute(body, "data-is-string"),
        Some("false")
    );
    assert_eq!(page.document.get_attribute(body, "data-size"), Some("4"));
    assert_eq!(
        page.document.get_attribute(body, "data-has-arraybuffer"),
        Some("function")
    );
    assert_eq!(page.document.get_attribute(body, "data-buf-len"), Some("4"));
    assert_eq!(
        page.document.get_attribute(body, "data-bytes"),
        Some("0,255,1,2")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_binary_arraybuffer_mode() {
    let (addr, _log) = spawn_echo_server().await;
    let browser = browser();
    let html = format!(
        r#"<body><script>
  var ws = new WebSocket('ws://{addr}');
  ws.binaryType = 'arraybuffer';
  ws.onopen = function () {{ ws.send(new Uint8Array([9, 8, 7, 6])); }};
  ws.onmessage = function (event) {{
    var data = event.data;
    document.body.setAttribute('data-is-ab', String(data instanceof ArrayBuffer));
    document.body.setAttribute('data-len', String(data.byteLength));
    document.body.setAttribute('data-bytes', Array.from(new Uint8Array(data)).join(','));
    ws.close();
    clearInterval(timer);
  }};
  var tries = 0;
  var timer = setInterval(function () {{ if (++tries > 200) clearInterval(timer); }}, 10);
</script></body>"#
    );
    let page = browser.load_html("http://ws.test/", &html).expect("page");
    let body = page.select("body").unwrap().unwrap();
    assert_eq!(
        page.document.get_attribute(body, "data-is-ab"),
        Some("true")
    );
    assert_eq!(page.document.get_attribute(body, "data-len"), Some("4"));
    assert_eq!(
        page.document.get_attribute(body, "data-bytes"),
        Some("9,8,7,6")
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_send_blob_arraybuffer_and_typed_array() {
    let (addr, log) = spawn_echo_server().await;
    let browser = browser();
    let html = format!(
        r#"<body><script>
  var ws = new WebSocket('ws://{addr}');
  var received = 0;
  ws.onopen = function () {{
    ws.send(new Blob([new Uint8Array([1, 2, 3]), 'ab']));
    ws.send(new Uint8Array([4, 5, 6]).buffer);
    ws.send(new Uint8Array([0, 7, 8, 0]).subarray(1, 3));
    ws.send('hi');
  }};
  ws.onmessage = function (event) {{
    received += 1;
    document.body.setAttribute('data-received', String(received));
    if (received >= 4) {{ ws.close(); clearInterval(timer); }}
  }};
  var tries = 0;
  var timer = setInterval(function () {{ if (++tries > 200) clearInterval(timer); }}, 10);
</script></body>"#
    );
    let page = browser.load_html("http://ws.test/", &html).expect("page");
    let body = page.select("body").unwrap().unwrap();
    assert_eq!(
        page.document.get_attribute(body, "data-received"),
        Some("4")
    );
    let frames = log.lock().unwrap().clone();
    assert_eq!(
        frames,
        vec![
            (true, vec![1, 2, 3, b'a', b'b']),
            (true, vec![4, 5, 6]),
            (true, vec![7, 8]),
            (false, b"hi".to_vec()),
        ]
    );
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_subprotocol_negotiation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let offered_log: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let server_offered = offered_log.clone();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let callback =
            move |request: &tokio_tungstenite::tungstenite::http::Request<()>,
                  mut response: tokio_tungstenite::tungstenite::http::Response<()>| {
                let offered = request
                    .headers()
                    .get("Sec-WebSocket-Protocol")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                *server_offered.lock().unwrap() = offered;
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", "chat.v2".parse().unwrap());
                Ok(response)
            };
        let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
            return;
        };
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Text(text) = message {
                let _ = socket
                    .send(Message::Text(format!("echo:{text}").into()))
                    .await;
            }
        }
    });
    let browser = browser();
    let html = format!(
        r#"<body><script>
  var ws = new WebSocket('ws://{addr}', ['chat.v1', 'chat.v2']);
  document.body.setAttribute('data-proto-early', ws.protocol);
  ws.onopen = function () {{
    document.body.setAttribute('data-proto', ws.protocol);
    ws.protocol = 'tampered';
    document.body.setAttribute('data-proto-after-write', ws.protocol);
    ws.send('hello');
  }};
  ws.onmessage = function (event) {{
    document.body.setAttribute('data-ws', event.data);
    ws.close();
    clearInterval(timer);
  }};
  var tries = 0;
  var timer = setInterval(function () {{ if (++tries > 200) clearInterval(timer); }}, 10);
</script></body>"#
    );
    let page = browser.load_html("http://ws.test/", &html).expect("page");
    let body = page.select("body").unwrap().unwrap();
    assert_eq!(
        page.document.get_attribute(body, "data-proto-early"),
        Some("")
    );
    assert_eq!(
        page.document.get_attribute(body, "data-proto"),
        Some("chat.v2")
    );
    assert_eq!(
        page.document.get_attribute(body, "data-proto-after-write"),
        Some("chat.v2")
    );
    assert_eq!(
        page.document.get_attribute(body, "data-ws"),
        Some("echo:hello")
    );
    let offered = offered_log.lock().unwrap().clone();
    assert!(offered.contains("chat.v1"), "offered={offered}");
    assert!(offered.contains("chat.v2"), "offered={offered}");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}
