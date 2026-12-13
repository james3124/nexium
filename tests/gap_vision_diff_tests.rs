//! Screenshot-diff hygiene: raw vs filtered ratios, ignore rects/focused
//! filtering, and the corrected `vision_act` `success_hint`.
//!
//! Pixel-level semantics (identical/noise/block/ignore-rect) are covered at
//! unit level in `src/rendering/screenshots.rs` where `DiffOutcome` is
//! defined, and through the public `compare_images` here. The service JSON
//! (`ratio` kept raw, `filtered_ratio` added) and `success_hint` are covered
//! end-to-end via `ApiService`, reusing the `vision_depth_api_tests` fixture
//! pattern.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use image::{Rgba, RgbaImage};
use nexium::api::service::{
    CreateOptions, EvaluateOptions, ScreenshotClip, ViewportOptions, VisionActOptions,
    VisionCompareOptions,
};
use nexium::intelligence::visual::compare_images;
use nexium::{ApiService, AuthContext, Config};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Same page as `vision_depth_api_tests`: clicking swaps `#out` to
/// "order submitted".
const ACTION_HTML: &str = r#"<!doctype html><html><head><title>Vision act</title><style>
body { margin: 0; font-family: sans-serif; }
#go { position: absolute; left: 20px; top: 40px; width: 160px; height: 44px; background: #2ea043; color: #fff; border: 0; }
#out { position: absolute; left: 20px; top: 120px; }
</style></head><body>
<h1>Act page</h1>
<button id="go">Submit order</button>
<div id="out">idle</div>
<script>
document.getElementById('go').addEventListener('click', function () {
  document.getElementById('out').textContent = 'order submitted';
});
</script>
</body></html>"#;

/// Clicking changes the button's own label, so the changed pixels live
/// inside the (focused) button rectangle.
const LABEL_HTML: &str = r#"<!doctype html><html><head><title>Label change</title><style>
body { margin: 0; font-family: sans-serif; }
#go { position: absolute; left: 20px; top: 40px; width: 200px; height: 44px; background: #2ea043; color: #fff; border: 0; font-size: 20px; }
</style></head><body>
<button id="go">Submit order</button>
<script>
document.getElementById('go').addEventListener('click', function () {
  this.textContent = 'Submitted';
});
</script>
</body></html>"#;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-gap-vision-diff-{tag}-{}-{nanos}-{count}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn service_with_data_dir(data_dir: PathBuf) -> Arc<ApiService> {
    ApiService::new(Config {
        data_dir,
        ..Config::default()
    })
}

async fn spawn_html_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(serve_page(stream));
        }
    });
    addr
}

async fn serve_page(mut stream: tokio::net::TcpStream) {
    let mut buffer = vec![0u8; 16 * 1024];
    let Ok(size) = stream.read(&mut buffer).await else {
        return;
    };
    let request = String::from_utf8_lossy(&buffer[..size]);
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    let body = if path == "/label" {
        LABEL_HTML
    } else {
        ACTION_HTML
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn session_on(service: &Arc<ApiService>, auth: &AuthContext, url: String) -> String {
    let created = service
        .create(
            auth,
            CreateOptions {
                url: Some(url),
                viewport: Some(ViewportOptions {
                    width: 800,
                    height: 600,
                }),
                ..CreateOptions::default()
            },
        )
        .await
        .unwrap();
    created["session_id"].as_str().unwrap().to_owned()
}

#[test]
fn compare_images_identical_block_and_noise() {
    let before = RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255]));

    // Identical images: no raw change, no regions.
    let identical = compare_images(&before, &before.clone(), 8, 10);
    assert_eq!(identical.ratio, 0.0);
    assert!(identical.changed_regions.is_empty());

    // Solid changed block: raw ratio > 0 and one kept region.
    let mut blocked = before.clone();
    for y in 10..20 {
        for x in 12..24 {
            blocked.put_pixel(x, y, Rgba([255, 0, 0, 255]));
        }
    }
    let block = compare_images(&before, &blocked, 8, 10);
    assert!(block.ratio > 0.0);
    assert_eq!(block.changed_regions.len(), 1);
    assert!(block.changed_regions[0].pixels >= 120);

    // Scattered single-pixel noise below `min_pixels`: the raw ratio still
    // counts every changed pixel, but no region survives filtering (the
    // unit tests in screenshots.rs assert `filtered_ratio == 0` here).
    let mut noisy = before.clone();
    for (x, y) in [(2, 2), (40, 2), (2, 40), (40, 40), (24, 24)] {
        noisy.put_pixel(x, y, Rgba([0, 0, 0, 255]));
    }
    let noise = compare_images(&before, &noisy, 8, 10);
    assert!(noise.ratio > 0.0, "raw ratio counts sub-min_pixels noise");
    assert!(
        noise.changed_regions.is_empty(),
        "sub-min_pixels noise must not produce regions"
    );
}

#[tokio::test]
async fn vision_compare_noop_reports_filtered_zero_and_success_false() {
    let web = spawn_html_server().await;
    let data_dir = temp_dir("noop");
    let service = service_with_data_dir(data_dir.clone());
    let auth = service.local_auth("agent-a");
    let session = session_on(&service, &auth, format!("http://{web}/action")).await;

    let data = service
        .vision_compare(
            &auth,
            Some(&session),
            VisionCompareOptions {
                session_id: Some(session.clone()),
                ..VisionCompareOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(data["ratio"], 0.0, "{data}");
    assert_eq!(data["filtered_ratio"], 0.0, "{data}");
    assert_eq!(data["changed_regions"], json!([]), "{data}");
    // Correction: success_hint previously compared the 0..=1 ratio to the
    // 0..=255 per-channel threshold (never true via pixels); a no-op must
    // be false and a real change (below) true.
    assert_eq!(data["success_hint"], false, "{data}");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn vision_act_real_click_reports_success_via_filtered_pixels() {
    let web = spawn_html_server().await;
    let data_dir = temp_dir("act");
    let service = service_with_data_dir(data_dir.clone());
    let auth = service.local_auth("agent-a");
    let session = session_on(&service, &auth, format!("http://{web}/action")).await;

    let data = service
        .vision_act(
            &auth,
            Some(&session),
            VisionActOptions {
                description: "Submit order button".to_owned(),
                session_id: Some(session.clone()),
                ..VisionActOptions::default()
            },
        )
        .await
        .unwrap();
    let verification = &data["verification"];
    assert_eq!(verification["success_hint"], true, "{verification}");
    assert!(
        verification["filtered_ratio"].as_f64().unwrap() > 0.0,
        "{verification}"
    );
    assert!(
        verification["ratio"].as_f64().unwrap() >= verification["filtered_ratio"].as_f64().unwrap(),
        "raw ratio must cover the filtered one: {verification}"
    );
    assert!(
        !verification["changed_regions"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn vision_act_ignore_rects_covering_the_change_filter_it_out() {
    let web = spawn_html_server().await;
    let data_dir = temp_dir("ignore");
    let service = service_with_data_dir(data_dir.clone());
    let auth = service.local_auth("agent-a");
    let session = session_on(&service, &auth, format!("http://{web}/action")).await;

    let data = service
        .vision_act(
            &auth,
            Some(&session),
            VisionActOptions {
                description: "Submit order button".to_owned(),
                // Cover the whole viewport: every changed pixel is ignored.
                ignore_rects: Some(vec![ScreenshotClip {
                    x: 0.0,
                    y: 0.0,
                    width: 2000.0,
                    height: 2000.0,
                    scale: None,
                }]),
                session_id: Some(session.clone()),
                ..VisionActOptions::default()
            },
        )
        .await
        .unwrap();
    let verification = &data["verification"];
    assert!(
        verification["ratio"].as_f64().unwrap() > 0.0,
        "raw ratio still counts ignored pixels: {verification}"
    );
    assert_eq!(verification["filtered_ratio"], 0.0, "{verification}");
    assert_eq!(verification["changed_regions"], json!([]), "{verification}");
    // Text still changed, so success_hint stays true on the text path even
    // though every changed pixel was ignored.
    assert_eq!(verification["success_hint"], true, "{verification}");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn vision_act_ignore_focused_excludes_the_focused_button_label() {
    let web = spawn_html_server().await;
    let data_dir = temp_dir("focused");
    let service = service_with_data_dir(data_dir.clone());
    let auth = service.local_auth("agent-a");

    // Control: without ignore_focused the label change is a filtered change.
    let control = session_on(&service, &auth, format!("http://{web}/label")).await;
    let control_data = service
        .vision_act(
            &auth,
            Some(&control),
            VisionActOptions {
                description: "Submit order button".to_owned(),
                session_id: Some(control.clone()),
                ..VisionActOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(
        control_data["verification"]["filtered_ratio"]
            .as_f64()
            .unwrap()
            > 0.0,
        "control should see the label change: {control_data}"
    );

    // Script-focus the button first (the service recovers focus from the
    // probe attribute PageSession persists), then act: the only changed
    // pixels are the button label, inside the focused rect.
    let focused = session_on(&service, &auth, format!("http://{web}/label")).await;
    service
        .evaluate(
            &auth,
            Some(&focused),
            EvaluateOptions {
                script: "document.getElementById('go').focus()".to_owned(),
                session_id: None,
            },
        )
        .await
        .unwrap();
    let data = service
        .vision_act(
            &auth,
            Some(&focused),
            VisionActOptions {
                description: "Submit order button".to_owned(),
                ignore_focused: Some(true),
                session_id: Some(focused.clone()),
                ..VisionActOptions::default()
            },
        )
        .await
        .unwrap();
    let verification = &data["verification"];
    assert!(
        verification["ratio"].as_f64().unwrap() > 0.0,
        "raw ratio still counts the label change: {verification}"
    );
    assert_eq!(
        verification["filtered_ratio"], 0.0,
        "focused label change must be filtered out: {verification}"
    );
    assert_eq!(verification["changed_regions"], json!([]), "{verification}");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn mcp_vision_schemas_advertise_ignore_options() {
    let data_dir = temp_dir("schema");
    let service = service_with_data_dir(data_dir.clone());
    let auth = service.local_auth("agent-a");

    let listed = nexium::mcp::handle_request(
        &service,
        &auth,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await
    .expect("JSON-RPC response");
    let tools = listed["result"]["tools"].as_array().unwrap();
    for name in ["vision_act", "vision_compare"] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        let properties: &Value = &tool["inputSchema"]["properties"];
        assert_eq!(properties["ignore_rects"]["type"], "array", "{name}");
        assert_eq!(
            properties["ignore_rects"]["items"]["type"], "object",
            "{name} items"
        );
        assert_eq!(properties["ignore_focused"]["type"], "boolean", "{name}");
    }

    let _ = std::fs::remove_dir_all(&data_dir);
}
