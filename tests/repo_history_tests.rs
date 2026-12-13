//! Coverage for the deferred `repo_history` feature: GitHub API commits
//! (path filter, limit clamping, 404 mapping), REST/MCP parity, and the
//! browser-backend fixture with commit anchors.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use nexium::intelligence::{BrowserRepoBackend, GitHubApiBackend, RepoBackend, RepoError, RepoRef};
use nexium::{ApiService, Config};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const SHA_A: &str = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
const SHA_B: &str = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";
const SHA_C: &str = "cccc3333cccc3333cccc3333cccc3333cccc3333";
const MESSAGE_A: &str = "feat: add parser\n\nDetailed body";
const MESSAGE_B: &str = "fix: parser edge case";
const MESSAGE_C: &str = "docs: update readme";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-repo-history-{tag}-{}-{nanos}-{count}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    TempDir(path)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = |byte: u8| -> Option<u8> {
                    match byte {
                        b'0'..=b'9' => Some(byte - b'0'),
                        b'a'..=b'f' => Some(byte - b'a' + 10),
                        b'A'..=b'F' => Some(byte - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        index += 3;
                    }
                    _ => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (percent_decode(key), percent_decode(value)))
        .collect()
}

fn commit_json(sha: &str, message: &str, author: &str, date: &str) -> Value {
    json!({
        "sha": sha,
        "commit": {
            "message": message,
            "author": { "name": author, "date": date },
        },
        "html_url": format!("https://github.com/acme/demo/commit/{sha}"),
    })
}

fn all_commits() -> Vec<Value> {
    vec![
        commit_json(SHA_A, MESSAGE_A, "Alice", "2026-01-03T10:00:00Z"),
        commit_json(SHA_B, MESSAGE_B, "Bob", "2026-01-02T10:00:00Z"),
        commit_json(SHA_C, MESSAGE_C, "Carol", "2026-01-01T10:00:00Z"),
    ]
}

/// A minimal HTTP/1.1 server answering the endpoints used by both repo
/// backends. Every `/commits` request target is recorded for assertions.
async fn spawn_mock_github() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let server_recorded = Arc::clone(&recorded);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let recorded = Arc::clone(&server_recorded);
            tokio::spawn(async move { serve_mock(stream, recorded).await });
        }
    });
    (addr, recorded)
}

async fn serve_mock(mut stream: TcpStream, recorded: Arc<Mutex<Vec<String>>>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                if buffer.len() > 64 * 1024 {
                    return;
                }
            }
        }
    }
    let request = String::from_utf8_lossy(&buffer);
    let request_line = request.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));
    if path == "/repos/acme/demo/commits"
        && let Ok(mut recorded) = recorded.lock()
    {
        recorded.push(target.to_owned());
    }

    let (status, content_type, body): (u16, &str, Vec<u8>) = if method != "GET" {
        (
            405,
            "application/json",
            br#"{"message":"method not allowed"}"#.to_vec(),
        )
    } else {
        mock_response(path, query)
    };
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if stream.write_all(header.as_bytes()).await.is_err() {
        return;
    }
    let _ = stream.write_all(&body).await;
    let _ = stream.flush().await;
}

fn mock_response(path: &str, query: &str) -> (u16, &'static str, Vec<u8>) {
    const JSON: &str = "application/json";
    const HTML: &str = "text/html; charset=utf-8";

    match path {
        // Browser-backend fixture pages.
        "/acme/demo" => (
            200,
            HTML,
            br#"<html><head><meta name="description" content="Browser fixture"></head><body><a href="/acme/demo/tree/main">main</a></body></html>"#.to_vec(),
        ),
        "/acme/demo/tree/main" => (
            200,
            HTML,
            br#"<html><body><a href="/acme/demo/tree/main/src">src</a><a href="/acme/demo/blob/main/README.md">README.md</a></body></html>"#.to_vec(),
        ),
        "/acme/demo/commits/main" => (
            200,
            HTML,
            format!(
                "<html><body>\
                 <a href=\"/acme/demo/commit/{SHA_A}\">feat: add parser</a>\
                 <a href=\"/acme/demo/commit/{SHA_A}\">aaaa111</a>\
                 <a href=\"/acme/demo/commit/{SHA_B}\">bbbb222</a>\
                 <a href=\"/acme/demo/commit/{SHA_B}\">fix: parser edge case</a>\
                 <a href=\"/acme/demo/commit/{SHA_C}\">docs: update readme</a>\
                 <a href=\"/acme/demo/tree/main/src\">src</a>\
                 <a href=\"/acme/other/commit/deadbeefdeadbeef\">other repo</a>\
                 <a href=\"https://example.com/acme/demo/commit/fakefake\">external</a>\
                 </body></html>"
            )
            .into_bytes(),
        ),
        "/acme/demo/commits/main/src/lib.rs" => (
            200,
            HTML,
            format!(
                "<html><body>\
                 <a href=\"/acme/demo/commit/{SHA_A}\">feat: add parser</a>\
                 <a href=\"/acme/demo/commit/{SHA_B}\">fix: parser edge case</a>\
                 </body></html>"
            )
            .into_bytes(),
        ),
        // GitHub API fixture endpoints.
        "/repos/acme/demo" => (
            200,
            JSON,
            json!({
                "default_branch": "main",
                "description": "Demo repository",
                "visibility": "public",
                "size": 42,
            })
            .to_string()
            .into_bytes(),
        ),
        "/repos/acme/demo/commits" => {
            let params = parse_query(query);
            if params.get("path").map(String::as_str) == Some("missing-file") {
                return (404, JSON, br#"{"message":"Not Found"}"#.to_vec());
            }
            let per_page: usize = params
                .get("per_page")
                .and_then(|value| value.parse().ok())
                .unwrap_or(30);
            let mut commits = all_commits();
            if let Some(path) = params.get("path") {
                let keep: &[&str] = match path.as_str() {
                    "src/lib.rs" => &[SHA_A, SHA_B],
                    "README.md" => &[SHA_C],
                    _ => &[],
                };
                commits.retain(|commit| {
                    commit["sha"].as_str().is_some_and(|sha| keep.contains(&sha))
                });
            }
            commits.truncate(per_page);
            (200, JSON, json!(commits).to_string().into_bytes())
        }
        _ if path.starts_with("/repos/acme/demo/contents") => (
            200,
            JSON,
            json!([
                { "name": "README.md", "path": "README.md", "type": "file", "size": 40, "html_url": "https://github.com/acme/demo/blob/main/README.md" },
                { "name": "src", "path": "src", "type": "dir", "html_url": "https://github.com/acme/demo/tree/main/src" },
            ])
            .to_string()
            .into_bytes(),
        ),
        _ => (404, JSON, br#"{"message":"Not Found"}"#.to_vec()),
    }
}

fn last_commits_params(recorded: &Arc<Mutex<Vec<String>>>) -> HashMap<String, String> {
    let recorded = recorded.lock().unwrap();
    let target = recorded.last().expect("a commits request was recorded");
    let query = target.split_once('?').map_or("", |(_, query)| query);
    parse_query(query)
}

async fn spawn_api(addr: SocketAddr) -> (SocketAddr, Arc<ApiService>, TempDir) {
    let data_dir = temp_dir("server");
    let config = Config {
        data_dir: data_dir.0.clone(),
        repo_api_base: Some(format!("http://{addr}")),
        repo_raw_base: Some(format!("http://{addr}")),
        repo_web_base: Some(format!("http://{addr}")),
        github_token: None,
        ..Config::default()
    };
    let service = ApiService::new(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = listener.local_addr().unwrap();
    let server = Arc::clone(&service);
    tokio::spawn(async move {
        nexium::api::serve_on(listener, server).await.unwrap();
    });
    (api_addr, service, data_dir)
}

struct HttpResponse {
    status: u16,
    body: Value,
}

async fn http(
    addr: SocketAddr,
    path: &str,
    agent: &str,
    session: Option<&str>,
    body: Value,
) -> HttpResponse {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", addr.to_string())
        .header("content-type", "application/json")
        .header("x-nexium-agent", agent);
    if let Some(session) = session {
        builder = builder.header("x-nexium-session", session);
    }
    let request = builder
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    HttpResponse { status, body }
}

async fn mcp(
    service: &Arc<ApiService>,
    agent: &str,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    let auth = service.local_auth(agent);
    nexium::mcp::handle_request(
        service,
        &auth,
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

async fn open_demo(addr: SocketAddr) {
    let opened = http(
        addr,
        "/browser/repo/open",
        "agent-a",
        Some("s1"),
        json!({ "repo": "acme/demo@main" }),
    )
    .await;
    assert_eq!(opened.status, 200, "{}", opened.body);
}

#[tokio::test]
async fn rest_history_filters_by_path_and_preserves_full_message() {
    let (github, recorded) = spawn_mock_github().await;
    let (addr, _service, _dir) = spawn_api(github).await;
    open_demo(addr).await;

    let history = http(
        addr,
        "/browser/repo/history",
        "agent-a",
        Some("s1"),
        json!({ "path": "src/lib.rs" }),
    )
    .await;
    assert_eq!(history.status, 200, "{}", history.body);
    let data = &history.body["data"];
    assert_eq!(data["repo"], "acme/demo");
    assert_eq!(data["ref"], "main");
    assert_eq!(data["path"], "src/lib.rs");
    assert_eq!(data["kind"], "history");
    assert_eq!(data["source"], "github");

    let commits = data["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0]["sha"], SHA_A);
    assert_eq!(commits[0]["message"], MESSAGE_A);
    assert_eq!(commits[0]["author"], "Alice");
    assert_eq!(commits[0]["date"], "2026-01-03T10:00:00Z");
    let expected_url = format!("https://github.com/acme/demo/commit/{SHA_A}");
    assert_eq!(commits[0]["url"].as_str(), Some(expected_url.as_str()));
    assert_eq!(commits[1]["sha"], SHA_B);
    assert_eq!(commits[1]["message"], MESSAGE_B);
    assert_eq!(commits[1]["author"], "Bob");

    // Default limit is 20 and the path filter reaches the GitHub endpoint.
    let params = last_commits_params(&recorded);
    assert_eq!(params.get("per_page").map(String::as_str), Some("20"));
    assert_eq!(params.get("path").map(String::as_str), Some("src/lib.rs"));
    assert_eq!(params.get("sha").map(String::as_str), Some("main"));
}

#[tokio::test]
async fn rest_history_clamps_limit_to_1_through_100() {
    let (github, recorded) = spawn_mock_github().await;
    let (addr, _service, _dir) = spawn_api(github).await;
    open_demo(addr).await;

    let clamped_high = http(
        addr,
        "/browser/repo/history",
        "agent-a",
        Some("s1"),
        json!({ "limit": 500 }),
    )
    .await;
    assert_eq!(clamped_high.status, 200, "{}", clamped_high.body);
    assert_eq!(
        clamped_high.body["data"]["commits"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        last_commits_params(&recorded)
            .get("per_page")
            .map(String::as_str),
        Some("100")
    );

    let small = http(
        addr,
        "/browser/repo/history",
        "agent-a",
        Some("s1"),
        json!({ "limit": 1 }),
    )
    .await;
    let commits = small.body["data"]["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["sha"], SHA_A);
    assert_eq!(
        last_commits_params(&recorded)
            .get("per_page")
            .map(String::as_str),
        Some("1")
    );

    let clamped_low = http(
        addr,
        "/browser/repo/history",
        "agent-a",
        Some("s1"),
        json!({ "limit": 0 }),
    )
    .await;
    assert_eq!(clamped_low.status, 200, "{}", clamped_low.body);
    assert_eq!(
        clamped_low.body["data"]["commits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        last_commits_params(&recorded)
            .get("per_page")
            .map(String::as_str),
        Some("1")
    );
}

#[tokio::test]
async fn github_backend_history_parses_commits_directly() {
    let (github, recorded) = spawn_mock_github().await;
    let backend = GitHubApiBackend::new(&Config {
        repo_api_base: Some(format!("http://{github}")),
        github_token: None,
        ..Config::default()
    });
    assert_eq!(backend.name(), "github");
    let rf = RepoRef::parse("acme/demo@main").unwrap();

    let commits = backend.history(&rf, Some("src/lib.rs"), 500).await.unwrap();
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].sha, SHA_A);
    assert_eq!(commits[0].message, MESSAGE_A);
    assert_eq!(commits[0].author.as_deref(), Some("Alice"));
    assert_eq!(commits[0].date.as_deref(), Some("2026-01-03T10:00:00Z"));
    let expected_url = format!("https://github.com/acme/demo/commit/{SHA_A}");
    assert_eq!(commits[0].url.as_deref(), Some(expected_url.as_str()));
    assert_eq!(
        last_commits_params(&recorded)
            .get("per_page")
            .map(String::as_str),
        Some("100")
    );

    let serialized = serde_json::to_value(&commits[0]).unwrap();
    assert_eq!(serialized["sha"], SHA_A);
    assert_eq!(serialized["message"], MESSAGE_A);
    assert_eq!(serialized["author"], "Alice");
    assert_eq!(serialized["date"], "2026-01-03T10:00:00Z");
    assert!(serialized["url"].as_str().unwrap().contains("/commit/"));
}

#[tokio::test]
async fn unknown_repo_history_maps_to_404() {
    let (github, _recorded) = spawn_mock_github().await;
    let (addr, _service, _dir) = spawn_api(github).await;

    // No repository has been opened for this session yet.
    let not_opened = http(
        addr,
        "/browser/repo/history",
        "agent-a",
        Some("never-opened"),
        json!({}),
    )
    .await;
    assert_eq!(not_opened.status, 404, "{}", not_opened.body);
    assert_eq!(not_opened.body["error"]["code"], "not_found");

    // The commits endpoint 404s for this path; the service must keep the mapping.
    open_demo(addr).await;
    let missing = http(
        addr,
        "/browser/repo/history",
        "agent-a",
        Some("s1"),
        json!({ "path": "missing-file" }),
    )
    .await;
    assert_eq!(missing.status, 404, "{}", missing.body);
    assert_eq!(missing.body["error"]["code"], "not_found");

    // Directly against the backend, an unknown repository is a NotFound error.
    let backend = GitHubApiBackend::new(&Config {
        repo_api_base: Some(format!("http://{github}")),
        github_token: None,
        ..Config::default()
    });
    let rf = RepoRef::parse("acme/missing").unwrap();
    let error = backend.history(&rf, None, 20).await.unwrap_err();
    assert_eq!(error.code(), "not_found");
    assert!(matches!(error, RepoError::NotFound(_)));
}

#[tokio::test]
async fn rest_and_mcp_history_share_the_same_result() {
    let (github, _recorded) = spawn_mock_github().await;
    let (addr, service, _dir) = spawn_api(github).await;
    let agent = "agent-parity";
    let session = "shared";

    let opened = http(
        addr,
        "/browser/repo/open",
        agent,
        Some(session),
        json!({ "repo": "acme/demo@main" }),
    )
    .await;
    assert_eq!(opened.status, 200, "{}", opened.body);

    let arguments = json!({ "path": "src/lib.rs", "limit": 2, "session_id": session });
    let rest = http(
        addr,
        "/browser/repo/history",
        agent,
        Some(session),
        arguments.clone(),
    )
    .await;
    assert_eq!(rest.status, 200, "{}", rest.body);
    let via_mcp = mcp(&service, agent, 1, "repo_history", arguments).await;
    assert_eq!(via_mcp["result"]["isError"], false, "{via_mcp}");
    assert_eq!(rest.body["data"], via_mcp["result"]["structuredContent"]);
    assert_eq!(rest.body["data"]["kind"], "history");
    assert_eq!(rest.body["data"]["commits"].as_array().unwrap().len(), 2);

    // The MCP tool is advertised with path/limit/session_id and no required args.
    let auth = service.local_auth(agent);
    let listed = nexium::mcp::handle_request(
        &service,
        &auth,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await
    .unwrap();
    let tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "repo_history")
        .expect("repo_history tool should be listed");
    let schema = &tool["inputSchema"];
    for property in ["path", "limit", "session_id"] {
        assert!(schema["properties"].get(property).is_some(), "{tool}");
    }
    assert!(schema.get("required").is_none(), "{tool}");
}

#[tokio::test]
async fn browser_backend_history_reads_commit_anchors() {
    let (github, _recorded) = spawn_mock_github().await;
    let mut config = Config {
        repo_web_base: Some(format!("http://{github}")),
        ..Config::default()
    };
    config.cache_enabled = false;
    config.javascript_enabled = false;
    let backend = BrowserRepoBackend::new(&config);
    assert_eq!(backend.name(), "browser");
    let rf = RepoRef::parse("acme/demo@main").unwrap();

    let commits = backend.history(&rf, None, 10).await.unwrap();
    let shas: Vec<&str> = commits.iter().map(|commit| commit.sha.as_str()).collect();
    assert_eq!(shas, vec![SHA_A, SHA_B, SHA_C]);
    assert_eq!(commits[0].message, "feat: add parser");
    assert_eq!(commits[1].message, MESSAGE_B);
    assert_eq!(commits[2].message, MESSAGE_C);
    assert!(commits.iter().all(|commit| commit.author.is_none()));
    assert!(commits.iter().all(|commit| commit.date.is_none()));
    assert!(
        commits[0]
            .url
            .as_deref()
            .unwrap()
            .ends_with(&format!("/commit/{SHA_A}"))
    );

    let capped = backend.history(&rf, None, 2).await.unwrap();
    assert_eq!(capped.len(), 2);
    assert_eq!(capped[0].sha, SHA_A);
    assert_eq!(capped[1].sha, SHA_B);

    let filtered = backend.history(&rf, Some("src/lib.rs"), 10).await.unwrap();
    assert_eq!(filtered.len(), 2);
    assert_eq!(filtered[0].sha, SHA_A);
    assert_eq!(filtered[1].sha, SHA_B);
}

#[tokio::test]
async fn browser_history_via_rest_uses_the_stored_backend() {
    let (github, _recorded) = spawn_mock_github().await;
    let (addr, _service, _dir) = spawn_api(github).await;

    let opened = http(
        addr,
        "/browser/repo/open",
        "agent-browser",
        Some("browser-session"),
        json!({ "repo": "acme/demo@main", "backend": "browser" }),
    )
    .await;
    assert_eq!(opened.status, 200, "{}", opened.body);
    assert_eq!(opened.body["data"]["source"], "browser");

    let history = http(
        addr,
        "/browser/repo/history",
        "agent-browser",
        Some("browser-session"),
        json!({ "limit": 2 }),
    )
    .await;
    assert_eq!(history.status, 200, "{}", history.body);
    let data = &history.body["data"];
    assert_eq!(data["kind"], "history");
    assert_eq!(data["source"], "browser");
    let commits = data["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0]["sha"], SHA_A);
    assert_eq!(commits[0]["message"], "feat: add parser");
    assert_eq!(commits[0]["author"], Value::Null);
    assert_eq!(commits[0]["date"], Value::Null);
    assert!(
        commits[0]["url"]
            .as_str()
            .unwrap()
            .contains(&format!("/commit/{SHA_A}"))
    );
}
