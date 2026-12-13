//! Bookmarks API: profile persistence, dedupe/cap semantics, the
//! non-profile in-memory fallback, and REST/MCP parity.
//!
//! Response shapes (REST wraps the payload in `{ok, data}`; MCP returns it
//! as `structuredContent`):
//! - add:    `{bookmark: {...}, bookmarks: [...]}`
//! - list:   `{bookmarks: [...]}`
//! - remove: `{removed: bool, bookmarks: [...]}`

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use nexium::api::service::{BookmarkAddOptions, BookmarkListOptions, BookmarkRemoveOptions};
use nexium::storage::{Bookmark, MAX_BOOKMARKS, Profile};
use nexium::{ApiService, Browser, Config};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-bookmarks-{tag}-{}-{nanos}-{count}",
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

async fn spawn_api() -> (SocketAddr, Arc<ApiService>, PathBuf) {
    let data_dir = temp_dir("server");
    let config = Config {
        data_dir: data_dir.clone(),
        ..Config::default()
    };
    let service = ApiService::new(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Arc::clone(&service);
    tokio::spawn(async move {
        nexium::api::serve_on(listener, server).await.unwrap();
    });
    (addr, service, data_dir)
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

fn bookmark_urls(bookmarks: &[Bookmark]) -> Vec<&str> {
    bookmarks
        .iter()
        .map(|bookmark| bookmark.url.as_str())
        .collect()
}

#[test]
fn profile_bookmarks_persist_across_browser_recreation() {
    let root = temp_dir("persist");
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        let first = browser
            .add_bookmark("https://example.com/a", Some("A"), &["one".to_owned()])
            .unwrap();
        assert_eq!(first.url, "https://example.com/a");
        assert_eq!(first.title.as_deref(), Some("A"));
        assert_eq!(first.tags, ["one"]);
        assert!(first.created_ms > 0);
        browser
            .add_bookmark("https://example.com/b", None, &[])
            .unwrap();
        assert_eq!(browser.bookmarks().len(), 2);
        assert!(
            root.join("profiles/agent/bookmarks/bookmarks.json")
                .exists()
        );
    }
    {
        let browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        let bookmarks = browser.bookmarks();
        assert_eq!(
            bookmark_urls(&bookmarks),
            ["https://example.com/a", "https://example.com/b"]
        );
        assert_eq!(bookmarks[0].title.as_deref(), Some("A"));
        assert_eq!(bookmarks[0].tags, ["one"]);
        assert_eq!(bookmarks[1].title, None);
        assert!(bookmarks[1].tags.is_empty());
    }
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        assert!(browser.remove_bookmark("https://example.com/a"));
        assert!(!browser.remove_bookmark("https://example.com/a"));
        assert!(!browser.remove_bookmark("https://example.com/missing"));
    }
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        assert_eq!(
            bookmark_urls(&browser.bookmarks()),
            ["https://example.com/b"]
        );
        assert!(browser.remove_bookmark("https://example.com/b"));
    }
    {
        let browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        assert!(browser.bookmarks().is_empty());
    }
    // A different profile does not see these bookmarks.
    {
        let other = Browser::with_profile(config_with_data_dir(&root), "other").unwrap();
        assert!(other.bookmarks().is_empty());
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn profile_bookmark_dedupe_replaces_title_and_tags_keeps_created_ms_and_position() {
    let root = temp_dir("dedupe");
    let profile = Profile::open(&root, "agent").unwrap();
    let first = profile
        .add_bookmark("https://example.com/a", Some("A1"), &["x".to_owned()])
        .unwrap();
    profile
        .add_bookmark("https://example.com/b", Some("B"), &[])
        .unwrap();

    let updated = profile
        .add_bookmark(
            "https://example.com/a",
            Some("A2"),
            &["y".to_owned(), "z".to_owned()],
        )
        .unwrap();
    assert_eq!(updated.title.as_deref(), Some("A2"));
    assert_eq!(updated.tags, ["y", "z"]);
    // Deduping by URL: the original creation time is kept, not refreshed.
    assert_eq!(updated.created_ms, first.created_ms);

    let bookmarks = profile.bookmarks();
    assert_eq!(bookmarks.len(), 2);
    // The updated entry keeps its original position.
    assert_eq!(
        bookmark_urls(&bookmarks),
        ["https://example.com/a", "https://example.com/b"]
    );
    assert_eq!(bookmarks[0].created_ms, first.created_ms);

    // Title/tags are replaced wholesale, even with none/empty values.
    let cleared = profile
        .add_bookmark("https://example.com/a", None, &[])
        .unwrap();
    assert_eq!(cleared.title, None);
    assert!(cleared.tags.is_empty());
    assert_eq!(cleared.created_ms, first.created_ms);
    assert_eq!(profile.bookmarks().len(), 2);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn bookmark_cap_drops_oldest_on_overflow() {
    assert_eq!(MAX_BOOKMARKS, 5_000);
    let root = temp_dir("cap");
    let profile = Profile::open(&root, "agent").unwrap();
    // Seed the on-disk file directly with more than the cap allows.
    let seeded: Vec<Bookmark> = (0..(MAX_BOOKMARKS + 1) as u64)
        .map(|index| Bookmark {
            url: format!("https://example.com/{index}"),
            title: None,
            tags: Vec::new(),
            created_ms: index,
        })
        .collect();
    let path = profile.root().join("bookmarks/bookmarks.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&seeded).unwrap()).unwrap();
    assert_eq!(profile.bookmarks().len(), MAX_BOOKMARKS + 1);

    profile
        .add_bookmark("https://example.com/new", Some("New"), &[])
        .unwrap();

    let bookmarks = profile.bookmarks();
    assert_eq!(bookmarks.len(), MAX_BOOKMARKS);
    let urls = bookmark_urls(&bookmarks);
    assert!(!urls.contains(&"https://example.com/0"));
    assert!(!urls.contains(&"https://example.com/1"));
    assert_eq!(urls[0], "https://example.com/2");
    assert_eq!(urls[urls.len() - 1], "https://example.com/new");
    assert_eq!(bookmarks[bookmarks.len() - 1].title.as_deref(), Some("New"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn non_profile_browser_keeps_bookmarks_in_memory_only() {
    {
        let mut browser = Browser::new(Config::default());
        assert!(browser.bookmarks().is_empty());
        let added = browser
            .add_bookmark("https://example.com/a", Some("A"), &["t".to_owned()])
            .unwrap();
        browser
            .add_bookmark("https://example.com/b", None, &[])
            .unwrap();

        // Same dedupe semantics as a profile: title/tags replaced,
        // created_ms kept, no duplicate entry.
        let updated = browser
            .add_bookmark("https://example.com/a", Some("A2"), &[])
            .unwrap();
        assert_eq!(updated.created_ms, added.created_ms);
        assert_eq!(updated.title.as_deref(), Some("A2"));

        let bookmarks = browser.bookmarks();
        assert_eq!(
            bookmark_urls(&bookmarks),
            ["https://example.com/a", "https://example.com/b"]
        );

        assert!(browser.remove_bookmark("https://example.com/a"));
        assert!(!browser.remove_bookmark("https://example.com/a"));
        assert_eq!(
            bookmark_urls(&browser.bookmarks()),
            ["https://example.com/b"]
        );
    }
    // A fresh non-profile browser starts empty: nothing was persisted.
    let fresh = Browser::new(Config::default());
    assert!(fresh.bookmarks().is_empty());
}

#[test]
fn corrupt_bookmarks_file_yields_empty_list_and_recovers() {
    let root = temp_dir("corrupt");
    let profile = Profile::open(&root, "agent").unwrap();
    let path = profile.root().join("bookmarks/bookmarks.json");

    // Missing file -> empty.
    assert!(profile.bookmarks().is_empty());

    // Corrupt file -> empty, never a panic, at Profile and Browser level.
    std::fs::write(&path, b"not json {{{").unwrap();
    assert!(profile.bookmarks().is_empty());
    {
        let browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        assert!(browser.bookmarks().is_empty());
    }

    // Adding over a corrupt file treats it as empty and overwrites it.
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser
        .add_bookmark("https://example.com/a", Some("A"), &[])
        .unwrap();
    assert_eq!(browser.bookmarks().len(), 1);
    assert_eq!(profile.bookmarks().len(), 1);
    assert_eq!(profile.bookmarks()[0].title.as_deref(), Some("A"));

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn rest_and_mcp_bookmarks_are_in_parity() {
    let (addr, service, data_dir) = spawn_api().await;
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

    // REST add -> {bookmark, bookmarks}
    let added = http(
        addr,
        "POST",
        "/browser/bookmarks/add",
        Some("agent-a"),
        Some(&session),
        Some(json!({
            "url": "https://example.com/a",
            "title": "A",
            "tags": ["one", "two"],
        })),
    )
    .await;
    assert_eq!(added.status, 200, "{}", added.body);
    assert_eq!(
        added.body["data"]["bookmark"]["url"],
        "https://example.com/a"
    );
    assert_eq!(added.body["data"]["bookmark"]["title"], "A");
    assert_eq!(
        added.body["data"]["bookmark"]["tags"],
        json!(["one", "two"])
    );
    assert!(
        added.body["data"]["bookmark"]["created_ms"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    let rest_bookmarks = added.body["data"]["bookmarks"].clone();
    assert_eq!(rest_bookmarks.as_array().unwrap().len(), 1);
    assert_eq!(rest_bookmarks[0], added.body["data"]["bookmark"]);
    // The profile session persisted the bookmark to disk.
    assert!(
        data_dir
            .join("profiles/agent-profile/bookmarks/bookmarks.json")
            .exists()
    );

    // MCP list sees exactly what REST added.
    let listed = mcp_call(
        &service,
        &auth,
        1,
        "browser_bookmarks_list",
        json!({ "session_id": session }),
    )
    .await;
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert_eq!(
        listed["result"]["structuredContent"]["bookmarks"],
        rest_bookmarks
    );

    // REST list (session via header) agrees.
    let rest_listed = http(
        addr,
        "POST",
        "/browser/bookmarks/list",
        Some("agent-a"),
        Some(&session),
        Some(json!({})),
    )
    .await;
    assert_eq!(rest_listed.status, 200, "{}", rest_listed.body);
    assert_eq!(rest_listed.body["data"]["bookmarks"], rest_bookmarks);

    // MCP add -> REST list sees both entries, in insertion order.
    let mcp_added = mcp_call(
        &service,
        &auth,
        2,
        "browser_bookmarks_add",
        json!({
            "session_id": session,
            "url": "https://example.com/b",
            "title": "B",
        }),
    )
    .await;
    assert_eq!(mcp_added["result"]["isError"], false, "{mcp_added}");
    assert_eq!(
        mcp_added["result"]["structuredContent"]["bookmark"]["url"],
        "https://example.com/b"
    );
    let after_mcp_add = mcp_added["result"]["structuredContent"]["bookmarks"].clone();
    assert_eq!(after_mcp_add.as_array().unwrap().len(), 2);
    assert_eq!(after_mcp_add[0]["url"], "https://example.com/a");
    assert_eq!(after_mcp_add[1]["url"], "https://example.com/b");

    let rest_listed = http(
        addr,
        "POST",
        "/browser/bookmarks/list",
        Some("agent-a"),
        None,
        Some(json!({ "session_id": session })),
    )
    .await;
    assert_eq!(rest_listed.status, 200, "{}", rest_listed.body);
    assert_eq!(rest_listed.body["data"]["bookmarks"], after_mcp_add);

    // MCP remove -> REST list reflects it.
    let removed = mcp_call(
        &service,
        &auth,
        3,
        "browser_bookmarks_remove",
        json!({ "session_id": session, "url": "https://example.com/a" }),
    )
    .await;
    assert_eq!(removed["result"]["isError"], false, "{removed}");
    assert_eq!(removed["result"]["structuredContent"]["removed"], true);
    let after_remove = removed["result"]["structuredContent"]["bookmarks"].clone();
    assert_eq!(after_remove.as_array().unwrap().len(), 1);
    assert_eq!(after_remove[0]["url"], "https://example.com/b");

    // REST remove of a missing URL reports removed=false, list unchanged.
    let rest_removed = http(
        addr,
        "POST",
        "/browser/bookmarks/remove",
        Some("agent-a"),
        Some(&session),
        Some(json!({ "url": "https://example.com/a" })),
    )
    .await;
    assert_eq!(rest_removed.status, 200, "{}", rest_removed.body);
    assert_eq!(rest_removed.body["data"]["removed"], false);
    assert_eq!(rest_removed.body["data"]["bookmarks"], after_remove);

    // REST remove of the last entry -> MCP list is empty.
    let rest_removed = http(
        addr,
        "POST",
        "/browser/bookmarks/remove",
        Some("agent-a"),
        Some(&session),
        Some(json!({ "url": "https://example.com/b" })),
    )
    .await;
    assert_eq!(rest_removed.status, 200, "{}", rest_removed.body);
    assert_eq!(rest_removed.body["data"]["removed"], true);
    assert_eq!(rest_removed.body["data"]["bookmarks"], json!([]));

    let listed = mcp_call(
        &service,
        &auth,
        4,
        "browser_bookmarks_list",
        json!({ "session_id": session }),
    )
    .await;
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert_eq!(
        listed["result"]["structuredContent"]["bookmarks"],
        json!([])
    );

    let _ = std::fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn empty_bookmark_url_is_bad_request_over_rest_mcp_and_service() {
    let (addr, service, data_dir) = spawn_api().await;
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
        ("/browser/bookmarks/add", json!({ "url": "" })),
        ("/browser/bookmarks/add", json!({ "url": "   " })),
        ("/browser/bookmarks/add", json!({})),
        ("/browser/bookmarks/remove", json!({ "url": "" })),
        ("/browser/bookmarks/remove", json!({ "url": "  " })),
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
            "browser_bookmarks_add",
            json!({ "session_id": session, "url": "" }),
        ),
        (
            "browser_bookmarks_remove",
            json!({ "session_id": session, "url": "   " }),
        ),
    ] {
        let rejected = mcp_call(&service, &auth, 10, name, arguments).await;
        assert_eq!(rejected["result"]["isError"], true, "{name}: {rejected}");
        let text = rejected["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(text.contains("bad_request"), "{name}: {text}");
    }

    // The shared service layer rejects directly too (before resolving).
    let error = service
        .bookmarks_add(
            &auth,
            Some(&session),
            BookmarkAddOptions {
                url: String::new(),
                title: None,
                tags: Vec::new(),
                session_id: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.code, "bad_request");

    let error = service
        .bookmarks_remove(
            &auth,
            Some(&session),
            BookmarkRemoveOptions {
                url: " ".to_owned(),
                session_id: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.code, "bad_request");

    // And a valid list call through the service still works on this
    // (non-profile) session.
    let listed = service
        .bookmarks_list(&auth, Some(&session), BookmarkListOptions::default())
        .await
        .unwrap();
    assert_eq!(listed["bookmarks"], json!([]));

    let _ = std::fs::remove_dir_all(data_dir);
}
