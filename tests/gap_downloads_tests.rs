//! Downloads queue: profile persistence + files, filename resolution
//! (explicit / Content-Disposition / URL path, traversal sanitization),
//! the non-profile in-memory fallback, `<a download>` click capture,
//! and REST/MCP parity.
//!
//! Response shapes (REST wraps the payload in `{ok, data}`; MCP returns it
//! as `structuredContent`):
//! - add:    `{download: {...}, downloads: [...]}`
//! - list:   `{downloads: [...]}`
//! - remove: `{removed: bool, downloads: [...]}`
//! - clear:  `{downloads: []}`

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use nexium::api::service::{DownloadAddOptions, DownloadClearOptions, DownloadRemoveOptions};
use nexium::engine::css::Viewport;
use nexium::{ApiService, Browser, Config, PageSession};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-downloads-{tag}-{}-{nanos}-{count}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn config_with_data_dir(root: &Path) -> Config {
    Config {
        data_dir: root.to_path_buf(),
        ..Config::default()
    }
}

/// Tiny HTTP fixture server for download endpoints.
async fn spawn_download_server() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                let (status, reason, headers, body): (u16, &str, &str, &[u8]) = match path.as_str()
                {
                    "/file.txt" => (200, "OK", "Content-Type: text/plain\r\n", b"hello-download"),
                    "/report" => (
                        200,
                        "OK",
                        "Content-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\n",
                        b"pdf-bytes",
                    ),
                    "/utf8name" => (
                        200,
                        "OK",
                        "Content-Type: text/plain\r\nContent-Disposition: attachment; filename*=UTF-8''my%20file.txt\r\n",
                        b"utf8-body",
                    ),
                    "/page" => (
                        200,
                        "OK",
                        "Content-Type: text/html\r\n",
                        br#"<html><head><title>Downloads</title><style>
  body { margin: 0; }
  #dl { position: absolute; left: 20px; top: 40px; width: 120px; height: 40px; }
  #dlnamed { position: absolute; left: 20px; top: 100px; width: 120px; height: 40px; }
</style></head><body>
  <a id="dl" href="/file.txt" download>plain</a>
  <a id="dlnamed" href="/file.txt" download="named.bin">named</a>
</body></html>"#,
                    ),
                    _ => (404, "Not Found", "Content-Type: text/plain\r\n", b"nope"),
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

async fn spawn_api(data_dir: PathBuf) -> (SocketAddr, Arc<ApiService>) {
    let config = Config {
        data_dir,
        ..Config::default()
    };
    let service = ApiService::new(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Arc::clone(&service);
    tokio::spawn(async move {
        nexium::api::serve_on(listener, server).await.unwrap();
    });
    (addr, service)
}

struct HttpResponse {
    status: u16,
    body: Value,
}

async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    agent: Option<&str>,
    session: Option<&str>,
    body: Option<Value>,
) -> HttpResponse {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let payload = body.map(|body| body.to_string()).unwrap_or_default();
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("content-type", "application/json");
    if let Some(agent) = agent {
        builder = builder.header("x-nexium-agent", agent);
    }
    if let Some(session) = session {
        builder = builder.header("x-nexium-session", session);
    }
    let request = builder.body(Full::new(Bytes::from(payload))).unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    HttpResponse { status, body }
}

async fn mcp_call(
    service: &Arc<ApiService>,
    auth: &nexium::AuthContext,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    nexium::mcp::handle_request(
        service,
        auth,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }),
    )
    .await
    .unwrap()
}

fn downloads_dir(root: &Path) -> PathBuf {
    root.join("profiles/agent/downloads")
}

#[tokio::test]
async fn profile_download_saves_file_and_persists_across_recreation() {
    let fixture = spawn_download_server().await;
    let root = temp_dir("persist");
    let url = format!("http://{fixture}/file.txt");
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        let entry = browser.download_url(&url, None).await.unwrap();
        assert_eq!(entry.filename, "file.txt");
        assert_eq!(entry.url, url);
        assert_eq!(entry.bytes, b"hello-download".len() as u64);
        assert_eq!(entry.state, "complete");
        assert!(entry.created_ms > 0);
        assert!(!entry.id.is_empty());
        assert_eq!(entry.path.as_deref(), Some("downloads/file.txt"));
        let file = downloads_dir(&root).join("file.txt");
        assert_eq!(std::fs::read(&file).unwrap(), b"hello-download");
        assert!(downloads_dir(&root).join("downloads.json").exists());
        assert_eq!(browser.downloads().len(), 1);
    }
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        let entries = browser.downloads();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].filename, "file.txt");
        assert_eq!(entries[0].bytes, b"hello-download".len() as u64);
        let id = entries[0].id.clone();
        assert!(browser.remove_download(&id));
        assert!(!browser.remove_download(&id));
        assert!(!downloads_dir(&root).join("file.txt").exists());
        assert!(browser.downloads().is_empty());
    }
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        assert!(browser.downloads().is_empty());
        browser.download_url(&url, None).await.unwrap();
        browser
            .download_url(&format!("http://{fixture}/report"), None)
            .await
            .unwrap();
        assert_eq!(browser.downloads().len(), 2);
        browser.clear_downloads().unwrap();
        assert!(browser.downloads().is_empty());
        assert!(!downloads_dir(&root).join("file.txt").exists());
        assert!(!downloads_dir(&root).join("report.pdf").exists());
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn filename_resolution_content_disposition_explicit_and_traversal() {
    let fixture = spawn_download_server().await;
    let root = temp_dir("names");
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();

    // Content-Disposition filename is honoured.
    let entry = browser
        .download_url(&format!("http://{fixture}/report"), None)
        .await
        .unwrap();
    assert_eq!(entry.filename, "report.pdf");
    assert_eq!(
        std::fs::read(downloads_dir(&root).join("report.pdf")).unwrap(),
        b"pdf-bytes"
    );

    // RFC 5987 filename* is percent-decoded.
    let entry = browser
        .download_url(&format!("http://{fixture}/utf8name"), None)
        .await
        .unwrap();
    assert_eq!(entry.filename, "my file.txt");

    // An explicit filename overrides Content-Disposition.
    let entry = browser
        .download_url(&format!("http://{fixture}/report"), Some("chosen.txt"))
        .await
        .unwrap();
    assert_eq!(entry.filename, "chosen.txt");

    // Traversal is stripped to a safe basename inside downloads/.
    let entry = browser
        .download_url(
            &format!("http://{fixture}/file.txt"),
            Some("../../evil.txt"),
        )
        .await
        .unwrap();
    assert_eq!(entry.filename, "evil.txt");
    let saved = downloads_dir(&root).join("evil.txt");
    assert!(saved.exists());
    assert_eq!(std::fs::read(&saved).unwrap(), b"hello-download");
    assert!(!root.join("evil.txt").exists());
    assert!(!root.join("profiles/agent/evil.txt").exists());
    assert!(!root.join("profiles/evil.txt").exists());
    for entry in browser.downloads() {
        let path = entry.path.expect("profile entry path");
        assert!(
            path.starts_with("downloads/") && !path.contains(".."),
            "{path}"
        );
    }

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn non_2xx_and_empty_url_record_no_entry() {
    let fixture = spawn_download_server().await;
    let root = temp_dir("errors");
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    let error = browser
        .download_url(&format!("http://{fixture}/missing"), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("404"), "{error}");
    assert!(browser.downloads().is_empty());
    assert!(browser.download_url("", None).await.is_err());
    assert!(browser.download_url("   ", None).await.is_err());
    assert!(browser.downloads().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn non_profile_browser_keeps_downloads_in_memory_only() {
    let fixture = spawn_download_server().await;
    let mut browser = Browser::new(Config::default());
    assert!(browser.downloads().is_empty());
    let entry = browser
        .download_url(&format!("http://{fixture}/file.txt"), None)
        .await
        .unwrap();
    assert_eq!(entry.path, None);
    assert_eq!(
        browser.download_bytes(&entry.id),
        Some(b"hello-download".as_slice())
    );
    assert_eq!(browser.downloads().len(), 1);

    assert!(browser.remove_download(&entry.id));
    assert!(!browser.remove_download(&entry.id));
    assert_eq!(browser.download_bytes(&entry.id), None);
    assert!(browser.downloads().is_empty());

    let second = browser
        .download_url(&format!("http://{fixture}/report"), None)
        .await
        .unwrap();
    assert_eq!(second.filename, "report.pdf");
    browser.clear_downloads().unwrap();
    assert!(browser.downloads().is_empty());
    assert_eq!(browser.download_bytes(&second.id), None);

    // A fresh non-profile browser starts empty: nothing was persisted.
    let fresh = Browser::new(Config::default());
    assert!(fresh.downloads().is_empty());
}

#[tokio::test]
async fn anchor_download_click_downloads_instead_of_navigating() {
    let fixture = spawn_download_server().await;
    let root = temp_dir("anchor");
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    let page_url = format!("http://{fixture}/page");
    browser.open_tab(&page_url).await.unwrap();

    // Bare `<a download>`: filename comes from the URL.
    let link = browser.element("#dl").unwrap().expect("download link");
    let (x, y) = (
        link.rect.x + link.rect.width / 2.0,
        link.rect.y + link.rect.height / 2.0,
    );
    let (_result, navigation) = browser
        .click_with_navigation(x, y, nexium::interaction::MouseButton::Left)
        .unwrap();
    let navigation = navigation.expect("click navigation");
    assert_eq!(navigation.url, format!("http://{fixture}/file.txt"));
    let page = browser.navigate_navigation(navigation).await.unwrap();
    assert_eq!(page.url.to_string(), page_url);
    assert_eq!(
        browser.active_page().unwrap().url.to_string(),
        page_url,
        "page must not navigate away"
    );
    let entries = browser.downloads();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].filename, "file.txt");
    assert_eq!(
        std::fs::read(downloads_dir(&root).join("file.txt")).unwrap(),
        b"hello-download"
    );

    // `<a download="named.bin">`: the attribute filename wins.
    let link = browser.element("#dlnamed").unwrap().expect("named link");
    let (x, y) = (
        link.rect.x + link.rect.width / 2.0,
        link.rect.y + link.rect.height / 2.0,
    );
    let (_result, navigation) = browser
        .click_with_navigation(x, y, nexium::interaction::MouseButton::Left)
        .unwrap();
    let page = browser
        .navigate_navigation(navigation.expect("click navigation"))
        .await
        .unwrap();
    assert_eq!(page.url.to_string(), page_url);
    let entries = browser.downloads();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].filename, "named.bin");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn page_session_detects_anchor_download() {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html(
            "http://test.local/anchor",
            r#"<html><head><style>
  body { margin: 0; }
  #dl { position: absolute; left: 20px; top: 40px; width: 120px; height: 40px; }
</style></head><body>
  <a id="dl" href="/file.txt" download="named.bin">get</a>
</body></html>"#,
        )
        .unwrap();
    let mut session = PageSession::new(
        page,
        Viewport {
            width: 800.0,
            height: 600.0,
        },
    );
    let node = session.page().select("#dl").unwrap().unwrap();
    let info = session.element_info(node).unwrap();
    session.click(
        info.rect.x + info.rect.width / 2.0,
        info.rect.y + info.rect.height / 2.0,
    );
    let pending = session.pending_download().expect("pending download");
    assert_eq!(pending.url, "http://test.local/file.txt");
    assert_eq!(pending.filename.as_deref(), Some("named.bin"));
    // The ordinary pending navigation is still recorded (Browser layer
    // intercepts it); PageSession users see both signals.
    assert_eq!(
        session.pending_navigation().map(|nav| nav.url.as_str()),
        Some("http://test.local/file.txt")
    );
    let taken = session.take_pending_download().expect("take");
    assert_eq!(taken.filename.as_deref(), Some("named.bin"));
    assert!(session.pending_download().is_none());
}

#[tokio::test]
async fn rest_and_mcp_downloads_are_in_parity() {
    let fixture = spawn_download_server().await;
    let data_dir = temp_dir("server");
    let (addr, service) = spawn_api(data_dir.clone()).await;
    let auth = service.local_auth("agent-a");

    let created = http(
        addr,
        "POST",
        "/browser/create",
        Some("agent-a"),
        None,
        Some(json!({ "profile": "agent-profile" })),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.body);
    let session = created.body["data"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let file_url = format!("http://{fixture}/file.txt");

    // REST add -> {download, downloads}
    let added = http(
        addr,
        "POST",
        "/browser/downloads/add",
        Some("agent-a"),
        Some(&session),
        Some(json!({ "url": file_url, "filename": "via-rest.txt" })),
    )
    .await;
    assert_eq!(added.status, 200, "{}", added.body);
    assert_eq!(added.body["data"]["download"]["filename"], "via-rest.txt");
    assert_eq!(added.body["data"]["download"]["state"], "complete");
    assert_eq!(
        added.body["data"]["download"]["bytes"],
        b"hello-download".len()
    );
    let first_id = added.body["data"]["download"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let rest_downloads = added.body["data"]["downloads"].clone();
    assert_eq!(rest_downloads.as_array().unwrap().len(), 1);
    assert_eq!(rest_downloads[0], added.body["data"]["download"]);
    // The profile session persisted queue + file to disk.
    let profile_downloads = data_dir.join("profiles/agent-profile/downloads");
    assert!(profile_downloads.join("downloads.json").exists());
    assert_eq!(
        std::fs::read(profile_downloads.join("via-rest.txt")).unwrap(),
        b"hello-download"
    );

    // MCP list sees exactly what REST added.
    let listed = mcp_call(
        &service,
        &auth,
        1,
        "browser_downloads_list",
        json!({ "session_id": session }),
    )
    .await;
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert_eq!(
        listed["result"]["structuredContent"]["downloads"],
        rest_downloads
    );

    // MCP add (Content-Disposition name) -> REST list sees both entries.
    let mcp_added = mcp_call(
        &service,
        &auth,
        2,
        "browser_downloads_add",
        json!({
            "session_id": session,
            "url": format!("http://{fixture}/report"),
        }),
    )
    .await;
    assert_eq!(mcp_added["result"]["isError"], false, "{mcp_added}");
    assert_eq!(
        mcp_added["result"]["structuredContent"]["download"]["filename"],
        "report.pdf"
    );
    let second_id = mcp_added["result"]["structuredContent"]["download"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let after_mcp_add = mcp_added["result"]["structuredContent"]["downloads"].clone();
    assert_eq!(after_mcp_add.as_array().unwrap().len(), 2);

    let rest_listed = http(
        addr,
        "POST",
        "/browser/downloads/list",
        Some("agent-a"),
        None,
        Some(json!({ "session_id": session })),
    )
    .await;
    assert_eq!(rest_listed.status, 200, "{}", rest_listed.body);
    assert_eq!(rest_listed.body["data"]["downloads"], after_mcp_add);

    // MCP remove by id -> REST list reflects it and deletes the file.
    let removed = mcp_call(
        &service,
        &auth,
        3,
        "browser_downloads_remove",
        json!({ "session_id": session, "id": first_id }),
    )
    .await;
    assert_eq!(removed["result"]["isError"], false, "{removed}");
    assert_eq!(removed["result"]["structuredContent"]["removed"], true);
    let after_remove = removed["result"]["structuredContent"]["downloads"].clone();
    assert_eq!(after_remove.as_array().unwrap().len(), 1);
    assert!(!profile_downloads.join("via-rest.txt").exists());

    // REST remove of a missing id reports removed=false.
    let rest_removed = http(
        addr,
        "POST",
        "/browser/downloads/remove",
        Some("agent-a"),
        Some(&session),
        Some(json!({ "id": first_id })),
    )
    .await;
    assert_eq!(rest_removed.status, 200, "{}", rest_removed.body);
    assert_eq!(rest_removed.body["data"]["removed"], false);
    assert_eq!(rest_removed.body["data"]["downloads"], after_remove);

    // REST clear -> MCP list is empty and files are gone.
    let cleared = http(
        addr,
        "POST",
        "/browser/downloads/clear",
        Some("agent-a"),
        Some(&session),
        Some(json!({})),
    )
    .await;
    assert_eq!(cleared.status, 200, "{}", cleared.body);
    assert_eq!(cleared.body["data"]["downloads"], json!([]));
    let _ = second_id;
    assert!(!profile_downloads.join("report.pdf").exists());

    let listed = mcp_call(
        &service,
        &auth,
        4,
        "browser_downloads_list",
        json!({ "session_id": session }),
    )
    .await;
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert_eq!(
        listed["result"]["structuredContent"]["downloads"],
        json!([])
    );

    // MCP clear on an already-empty queue is a no-op success.
    let cleared = mcp_call(
        &service,
        &auth,
        5,
        "browser_downloads_clear",
        json!({ "session_id": session }),
    )
    .await;
    assert_eq!(cleared["result"]["isError"], false, "{cleared}");
    assert_eq!(
        cleared["result"]["structuredContent"]["downloads"],
        json!([])
    );

    let _ = std::fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn empty_download_url_and_id_are_bad_request_over_rest_mcp_and_service() {
    let data_dir = temp_dir("empty");
    let (addr, service) = spawn_api(data_dir.clone()).await;
    let auth = service.local_auth("agent-a");

    let created = http(
        addr,
        "POST",
        "/browser/create",
        Some("agent-a"),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.body);
    let session = created.body["data"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    for (path, body) in [
        ("/browser/downloads/add", json!({ "url": "" })),
        ("/browser/downloads/add", json!({ "url": "   " })),
        ("/browser/downloads/add", json!({})),
        ("/browser/downloads/remove", json!({ "id": "" })),
        ("/browser/downloads/remove", json!({ "id": "  " })),
    ] {
        let rejected = http(
            addr,
            "POST",
            path,
            Some("agent-a"),
            Some(&session),
            Some(body),
        )
        .await;
        assert_eq!(rejected.status, 400, "{path}: {}", rejected.body);
        assert_eq!(rejected.body["ok"], false);
        assert_eq!(rejected.body["error"]["code"], "bad_request");
    }

    for (name, arguments) in [
        (
            "browser_downloads_add",
            json!({ "session_id": session, "url": "" }),
        ),
        (
            "browser_downloads_remove",
            json!({ "session_id": session, "id": "   " }),
        ),
    ] {
        let rejected = mcp_call(&service, &auth, 10, name, arguments).await;
        assert_eq!(rejected["result"]["isError"], true, "{name}: {rejected}");
        let text = rejected["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(text.contains("bad_request"), "{name}: {text}");
    }

    let error = service
        .downloads_add(
            &auth,
            Some(&session),
            DownloadAddOptions {
                url: String::new(),
                filename: None,
                session_id: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.code, "bad_request");

    let error = service
        .downloads_remove(
            &auth,
            Some(&session),
            DownloadRemoveOptions {
                id: " ".to_owned(),
                session_id: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.code, "bad_request");

    let listed = service
        .downloads_list(
            &auth,
            Some(&session),
            nexium::api::service::DownloadListOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(listed["downloads"], json!([]));

    let cleared = service
        .downloads_clear(&auth, Some(&session), DownloadClearOptions::default())
        .await
        .unwrap();
    assert_eq!(cleared["downloads"], json!([]));

    let _ = std::fs::remove_dir_all(data_dir);
}
