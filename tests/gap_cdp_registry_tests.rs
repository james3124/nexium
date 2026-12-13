//! Phase 4 groundwork (`docs/V8_CDP_PLAN.md`): `/json/protocol`,
//! `Schema.getDomains` and `Browser.getVersion` must all be generated from
//! the single CDP command registry (`src/api/cdp_registry.rs`), so what is
//! advertised is exactly what is genuinely implemented. Stub commands
//! (dispatched today but returning canned results) and unsupported commands
//! (explicit `-32601`) must not be advertised, while their dispatch
//! behaviour is preserved unchanged.

mod common;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use nexium::ApiService;
use nexium::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

/// Commands dispatched today but classified Stub/Unsupported in the
/// registry: none of these may appear in `/json/protocol`.
const NOT_ADVERTISED: &[&str] = &[
    "Browser.close",
    "Browser.getBrowserCommandLine",
    "Console.enable",
    "DOM.disable",
    "DOM.enable",
    "Fetch.disable",
    "Fetch.enable",
    "Log.enable",
    "Network.enable",
    "Network.emulateNetworkConditions",
    "Network.setExtraHTTPHeaders",
    "Page.bringToFront",
    "Page.disable",
    "Page.enable",
    "Page.setLifecycleEventsEnabled",
    "Performance.disable",
    "Performance.enable",
    "Performance.getMetrics",
    "Runtime.disable",
    "Runtime.enable",
    "Runtime.getProperties",
    "Runtime.releaseObject",
    "Security.disable",
    "Security.enable",
    "Security.setIgnoreCertificateErrors",
    "Storage.getUsageAndQuota",
    "Target.activateTarget",
    "Target.detachFromTarget",
    "Target.setAutoAttach",
    "Target.setDiscoverTargets",
];

const EXPECTED_DOMAINS: &[&str] = &[
    "Browser",
    "Target",
    "Page",
    "Runtime",
    "DOM",
    "Input",
    "Network",
    "Storage",
    "Emulation",
    "Schema",
];

fn temp_dir() -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!("nexium-cdp-reg-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

async fn spawn_api() -> (SocketAddr, Arc<ApiService>, std::path::PathBuf) {
    let data_dir = temp_dir();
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

async fn raw_call(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: test\r\nX-Nexium-Agent: webdriver\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let json = serde_json::from_str(body).unwrap_or(Value::Null);
    (status, json)
}

async fn read_response(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    id: u64,
) -> Value {
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let value: Value = serde_json::from_str(&text).unwrap();
        if value["id"] == id {
            return value;
        }
    }
    panic!("no response for id {id}");
}

/// Flatten `/json/protocol` domains into `Domain.command` strings.
fn advertised_methods(protocol: &Value) -> HashSet<String> {
    let mut methods = HashSet::new();
    for domain in protocol["domains"].as_array().unwrap() {
        let domain = domain["domain"].as_str().unwrap();
        for command in domain["commands"].as_array().unwrap() {
            let name = command["name"].as_str().unwrap();
            assert!(
                methods.insert(format!("{domain}.{name}")),
                "duplicate advertised command {domain}.{name}"
            );
        }
    }
    methods
}

#[tokio::test]
async fn cdp_protocol_advertises_only_implemented_commands() {
    let (addr, _service, data_dir) = spawn_api().await;

    let (status, protocol) = raw_call(addr, "GET", "/json/protocol", None).await;
    assert_eq!(status, 200);
    assert_eq!(protocol["version"]["major"], "1");
    assert_eq!(protocol["version"]["minor"], "3");

    let domains = protocol["domains"].as_array().unwrap();
    let domain_names: Vec<&str> = domains
        .iter()
        .map(|domain| domain["domain"].as_str().unwrap())
        .collect();
    assert_eq!(domain_names.len(), EXPECTED_DOMAINS.len());
    assert_eq!(
        domain_names.iter().collect::<HashSet<_>>(),
        EXPECTED_DOMAINS.iter().collect::<HashSet<_>>(),
        "protocol domains must be exactly the domains with implemented commands \
         (stub-only Log/Console/Performance/Security domains are not advertised)"
    );
    for domain in domains {
        assert!(
            !domain["commands"].as_array().unwrap().is_empty(),
            "advertised domain {} must list at least one command",
            domain["domain"]
        );
    }

    let advertised = advertised_methods(&protocol);
    for method in NOT_ADVERTISED {
        assert!(
            !advertised.contains(*method),
            "{method} is a stub/unsupported command and must not be advertised"
        );
    }
    for method in [
        "Browser.getVersion",
        "Target.getTargets",
        "Target.createTarget",
        "Target.attachToTarget",
        "Page.navigate",
        "Page.captureScreenshot",
        "Runtime.evaluate",
        "Runtime.callFunctionOn",
        "DOM.getDocument",
        "DOM.resolveNode",
        "Input.dispatchMouseEvent",
        "Input.insertText",
        "Network.setCacheDisabled",
        "Network.clearBrowserCache",
        "Storage.getCookies",
        "Storage.setCookies",
        "Emulation.setDeviceMetricsOverride",
        "Emulation.clearDeviceMetricsOverride",
        "Schema.getDomains",
    ] {
        assert!(advertised.contains(method), "{method} should be advertised");
    }

    let _ = std::fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn cdp_schema_get_domains_and_get_version_match_protocol() {
    let page_addr = common::spawn_test_server().await;
    let (addr, _service, data_dir) = spawn_api().await;

    let (_, protocol) = raw_call(addr, "GET", "/json/protocol", None).await;
    let protocol_domains: HashSet<&str> = protocol["domains"]
        .as_array()
        .unwrap()
        .iter()
        .map(|domain| domain["domain"].as_str().unwrap())
        .collect();

    let (_, created) = raw_call(
        addr,
        "PUT",
        &format!("/json/new?url=http://{page_addr}/"),
        None,
    )
    .await;
    let target = created["id"].as_str().unwrap().to_owned();

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/devtools/page/{target}"))
            .await
            .unwrap();

    // Schema.getDomains: subset of (in fact, equal to) the protocol domains.
    // The previously missing dispatched domains Network/Storage/Schema are
    // now present in both surfaces.
    socket
        .send(Message::Text(
            json!({ "id": 1, "method": "Schema.getDomains" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let schema = read_response(&mut socket, 1).await;
    let schema_domains: HashSet<&str> = schema["result"]["domains"]
        .as_array()
        .unwrap()
        .iter()
        .map(|domain| domain["name"].as_str().unwrap())
        .collect();
    assert!(
        schema_domains.is_subset(&protocol_domains),
        "Schema domains {schema_domains:?} must be a subset of protocol domains {protocol_domains:?}"
    );
    assert_eq!(schema_domains, protocol_domains);
    for domain in ["Network", "Storage", "Schema"] {
        assert!(
            schema_domains.contains(domain),
            "{domain} missing from Schema"
        );
        assert!(
            protocol_domains.contains(domain),
            "{domain} missing from protocol"
        );
    }
    // Stub-only domains have no implemented commands, so neither surface
    // advertises them.
    for domain in ["Log", "Console", "Performance", "Security", "Fetch"] {
        assert!(
            !schema_domains.contains(domain),
            "{domain} must not be advertised"
        );
        assert!(
            !protocol_domains.contains(domain),
            "{domain} must not be advertised"
        );
    }

    // Browser.getVersion shape, from the single version helper.
    socket
        .send(Message::Text(
            json!({ "id": 2, "method": "Browser.getVersion" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let version = read_response(&mut socket, 2).await;
    let result = &version["result"];
    assert_eq!(result["protocolVersion"], "1.3");
    assert!(
        result["product"].as_str().unwrap().starts_with("NexiumX/"),
        "unexpected product {:?}",
        result["product"]
    );
    assert_eq!(result["jsVersion"], "Boa");
    assert!(
        result["userAgent"]
            .as_str()
            .is_some_and(|ua| !ua.is_empty())
    );
    assert!(result["revision"].is_string());

    // /json/version ends up reporting the same helper values.
    let (_, http_version) = raw_call(addr, "GET", "/json/version", None).await;
    assert_eq!(http_version["Protocol-Version"], "1.3");
    assert_eq!(http_version["V8-Version"], result["jsVersion"]);
    assert_eq!(http_version["Browser"], result["product"]);

    // Unknown methods still return -32601 (behaviour-preserving guard).
    socket
        .send(Message::Text(
            json!({ "id": 3, "method": "Runtime.noSuchCommand", "params": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let unknown = read_response(&mut socket, 3).await;
    assert_eq!(unknown["error"]["code"], -32601);

    // Explicitly unsupported commands also return -32601 and are not advertised.
    socket
        .send(Message::Text(
            json!({ "id": 4, "method": "Fetch.enable", "params": {} })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let unsupported = read_response(&mut socket, 4).await;
    assert_eq!(unsupported["error"]["code"], -32601);

    // Stub commands keep their current dispatch behaviour (accepted, `{}`)
    // even though they are no longer advertised.
    for (id, method) in [(5u64, "Runtime.enable"), (6, "Page.enable")] {
        socket
            .send(Message::Text(
                json!({ "id": id, "method": method, "params": {} })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let stub = read_response(&mut socket, id).await;
        assert_eq!(stub["result"], json!({}), "{method} stub dispatch changed");
    }

    socket.close(None).await.unwrap();
    let _ = raw_call(addr, "DELETE", &format!("/session/{target}"), None).await;
    let _ = std::fs::remove_dir_all(data_dir);
}
