//! Web Storage quota enforcement tests.
//!
//! Size accounting (see `storage_set_item`): each entry costs
//! `(key + value)` UTF-16 code units × 2 bytes, so an ASCII character
//! costs 2 bytes. A 64-byte quota therefore holds 32 code units in total.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nexium::Browser;
use nexium::Config;
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-storage-quota-{tag}-{}-{nanos}-{count}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn config_with_quota(quota: usize) -> Config {
    Config {
        storage_quota_bytes: quota,
        ..Config::default()
    }
}

fn config_with_data_dir_and_quota(root: &Path, quota: usize) -> Config {
    Config {
        data_dir: root.to_path_buf(),
        storage_quota_bytes: quota,
        ..Config::default()
    }
}

/// Minimal HTTP server returning the same page for every path, giving pages
/// a real origin (pattern from `gap_phase4_indexeddb.rs`).
async fn spawn_page_server() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await;
                let body = b"<html><head><title>Quota</title></head><body><p id=out>ready</p></body></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, head.as_bytes()).await;
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, body).await;
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut stream).await;
            });
        }
    });
    addr
}

fn eval(browser: &mut Browser, code: &str) -> Value {
    match browser.evaluate(code) {
        Ok(value) => value,
        Err(error) => panic!("evaluate failed: {error}\n-- code --\n{code}"),
    }
}

/// Run a `setItem` inside try/catch and return the caught error string,
/// or `"no-throw"` when the write succeeds.
fn try_set(browser: &mut Browser, storage: &str, key: &str, value_expr: &str) -> String {
    let code = format!(
        "(function() {{ try {{ {storage}.setItem('{key}', {value_expr}); return 'no-throw'; }} \
         catch (e) {{ return String(e) + '|' + (e && e.message ? e.message : ''); }} }})()"
    );
    eval(browser, &code).as_str().unwrap_or_default().to_owned()
}

fn assert_quota_error(browser: &mut Browser, storage: &str, key: &str, value_expr: &str) {
    let outcome = try_set(browser, storage, key, value_expr);
    assert!(
        outcome.contains("QuotaExceededError"),
        "expected QuotaExceededError for {storage}.setItem('{key}', {value_expr}), got {outcome:?}"
    );
}

#[tokio::test]
async fn default_quota_allows_small_writes() {
    assert_eq!(
        Config::default().storage_quota_bytes,
        5 * 1024 * 1024,
        "default Web Storage quota should be 5 MiB"
    );
    let addr = spawn_page_server().await;
    let mut browser = Browser::new(Config::default());
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();

    eval(
        &mut browser,
        "localStorage.setItem('k1', 'v1'); localStorage.setItem('k2', 'v2'); 'written'",
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('k1')"),
        json!("v1")
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('k2')"),
        json!("v2")
    );
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(2.0));
    assert_eq!(eval(&mut browser, "localStorage.key(0)"), json!("k1"));
    assert_eq!(eval(&mut browser, "localStorage.key(1)"), json!("k2"));

    eval(&mut browser, "localStorage.removeItem('k1'); 'removed'");
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('k1')"),
        json!(null)
    );
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));
}

#[tokio::test]
async fn tiny_quota_rejects_exceeding_write_and_preserves_state() {
    let addr = spawn_page_server().await;
    let mut browser = Browser::new(config_with_quota(64));
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();

    // 'a' (1) + 31 chars = 32 UTF-16 units = 64 bytes: exactly at quota.
    assert_eq!(
        try_set(&mut browser, "localStorage", "a", "'x'.repeat(31)"),
        "no-throw"
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('a').length"),
        json!(31.0)
    );
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));

    // Any further entry exceeds the quota and must throw, leaving the
    // previous value and length unchanged.
    assert_quota_error(&mut browser, "localStorage", "b", "'y'");
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('a')"),
        json!("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx")
    );
    assert_eq!(eval(&mut browser, "localStorage.getItem('b')"), json!(null));
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));
}

#[tokio::test]
async fn replacement_credits_old_size() {
    let addr = spawn_page_server().await;
    let mut browser = Browser::new(config_with_quota(64));
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();

    // Fill exactly to quota: 'a' + 31 chars = 64 bytes.
    eval(
        &mut browser,
        "localStorage.setItem('a', 'x'.repeat(31)); 'filled'",
    );

    // Same-size replacement at the cap must succeed (old size credited);
    // without the credit the projected total would be 128 bytes.
    assert_eq!(
        try_set(&mut browser, "localStorage", "a", "'y'.repeat(31)"),
        "no-throw"
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('a')"),
        json!("yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy")
    );

    // Shorter replacement at the cap also succeeds.
    assert_eq!(
        try_set(&mut browser, "localStorage", "a", "'short'"),
        "no-throw"
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('a')"),
        json!("short")
    );

    // Longer replacement that exceeds the quota throws and leaves the
    // old value intact: 'a' + 32 chars = 66 bytes > 64.
    assert_quota_error(&mut browser, "localStorage", "a", "'z'.repeat(32)");
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('a')"),
        json!("short")
    );
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));
}

#[tokio::test]
async fn remove_and_clear_free_space() {
    let addr = spawn_page_server().await;
    let mut browser = Browser::new(config_with_quota(64));
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();

    eval(
        &mut browser,
        "localStorage.setItem('a', 'x'.repeat(31)); 'filled'",
    );
    assert_quota_error(&mut browser, "localStorage", "b", "'y'");

    // removeItem frees the entry, so the previously rejected write succeeds.
    eval(&mut browser, "localStorage.removeItem('a'); 'removed'");
    assert_eq!(
        try_set(&mut browser, "localStorage", "b", "'y'"),
        "no-throw"
    );
    assert_eq!(eval(&mut browser, "localStorage.getItem('b')"), json!("y"));

    // Fill near the cap again ('b' uses 4 bytes; 'c' + 28 chars = 58 bytes,
    // total 62), confirm rejection, then clear() frees everything.
    eval(
        &mut browser,
        "localStorage.setItem('c', 'z'.repeat(28)); 'filled'",
    );
    assert_quota_error(&mut browser, "localStorage", "d", "'w'.repeat(20)");
    eval(&mut browser, "localStorage.clear(); 'cleared'");
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(0.0));
    assert_eq!(
        try_set(&mut browser, "localStorage", "d", "'w'.repeat(20)"),
        "no-throw"
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('d')"),
        json!("wwwwwwwwwwwwwwwwwwww")
    );
}

#[tokio::test]
async fn session_storage_quota_is_independent_of_local() {
    let addr = spawn_page_server().await;
    let mut browser = Browser::new(config_with_quota(64));
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();

    // Fill localStorage exactly to quota.
    eval(
        &mut browser,
        "localStorage.setItem('a', 'x'.repeat(31)); 'filled'",
    );
    assert_quota_error(&mut browser, "localStorage", "b", "'y'");

    // sessionStorage has its own budget: the same-sized write succeeds.
    assert_eq!(
        try_set(&mut browser, "sessionStorage", "a", "'s'.repeat(31)"),
        "no-throw"
    );
    assert_eq!(
        eval(&mut browser, "sessionStorage.getItem('a')"),
        json!("sssssssssssssssssssssssssssssss")
    );

    // sessionStorage is now at its own cap and rejects further writes,
    // while localStorage contents remain untouched.
    assert_quota_error(&mut browser, "sessionStorage", "b", "'y'");
    assert_eq!(eval(&mut browser, "sessionStorage.length"), json!(1.0));
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('a')"),
        json!("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx")
    );
}

#[tokio::test]
async fn rejected_write_absent_after_reload_accepted_persists() {
    let root = temp_dir("persist");
    let addr = spawn_page_server().await;
    {
        let mut browser =
            Browser::with_profile(config_with_data_dir_and_quota(&root, 64), "agent").unwrap();
        browser.open_tab(&format!("http://{addr}/")).await.unwrap();
        eval(
            &mut browser,
            "localStorage.setItem('kept', 'persisted-value'); 'written'",
        );
        // 'other' + 40 chars = 47 units = 94 bytes; with 'kept' present the
        // total exceeds 64, so this write is rejected.
        assert_quota_error(&mut browser, "localStorage", "other", "'n'.repeat(40)");
        assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));
    }
    {
        let mut browser =
            Browser::with_profile(config_with_data_dir_and_quota(&root, 64), "agent").unwrap();
        browser
            .open_tab(&format!("http://{addr}/again"))
            .await
            .unwrap();
        assert_eq!(
            eval(&mut browser, "localStorage.getItem('kept')"),
            json!("persisted-value")
        );
        assert_eq!(
            eval(&mut browser, "localStorage.getItem('other')"),
            json!(null),
            "rejected write must not persist"
        );
        assert_eq!(eval(&mut browser, "localStorage.length"), json!(1.0));
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn zero_quota_is_unlimited() {
    let addr = spawn_page_server().await;
    let mut browser = Browser::new(config_with_quota(0));
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();

    assert_eq!(
        try_set(&mut browser, "localStorage", "big", "'x'.repeat(100000)"),
        "no-throw"
    );
    assert_eq!(
        eval(&mut browser, "localStorage.getItem('big').length"),
        json!(100000.0)
    );
    eval(
        &mut browser,
        "for (var i = 0; i < 200; i += 1) { localStorage.setItem('k' + i, 'v'.repeat(50)); } 'many'",
    );
    assert_eq!(eval(&mut browser, "localStorage.length"), json!(201.0));
}
