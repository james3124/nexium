//! Session-storage crash-recovery autosave tests.
//!
//! A crash is simulated with `std::mem::forget(browser)`, which skips
//! `Drop` — the path that previously persisted the profile session on
//! shutdown. Only autosaves performed during the load / interaction
//! itself can therefore be observed by the restored browser.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use common::spawn_test_server;
use nexium::{Browser, Config};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-test-{tag}-{}-{nanos}-{count}",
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

fn session_file(root: &Path) -> PathBuf {
    root.join("profiles/agent/sessions/current.json")
}

fn eval(browser: &mut Browser, code: &str) -> Value {
    match browser.evaluate(code) {
        Ok(value) => value,
        Err(error) => panic!("evaluate failed: {error}\n-- code --\n{code}"),
    }
}

#[tokio::test]
async fn crash_after_evaluate_restores_session_storage() {
    let root = temp_dir("crash-evaluate");
    let addr = spawn_test_server().await;

    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser
        .open_tab(&format!("http://{addr}/one"))
        .await
        .unwrap();
    eval(
        &mut browser,
        "sessionStorage.setItem('crash-key', 'survived'); \
         localStorage.setItem('local-key', 'local-value'); 'written'",
    );
    // Direct tab-state check (no further interaction before the crash).
    assert_eq!(
        browser.tabs()[0]
            .session_storage
            .get("crash-key")
            .map(String::as_str),
        Some("survived")
    );
    assert!(
        session_file(&root).exists(),
        "profile session snapshot must be autosaved before a crash"
    );

    // Simulate a crash: `Drop` (the old snapshot path) never runs.
    std::mem::forget(browser);

    let mut restored = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    restored.restore_profile_session().await.unwrap();
    assert_eq!(restored.tabs().len(), 1);
    assert_eq!(
        restored
            .active_tab()
            .unwrap()
            .session_storage
            .get("crash-key")
            .map(String::as_str),
        Some("survived")
    );
    assert_eq!(
        eval(&mut restored, "sessionStorage.getItem('crash-key')"),
        json!("survived")
    );
    // Regression: localStorage persistence is unchanged.
    assert_eq!(
        eval(&mut restored, "localStorage.getItem('local-key')"),
        json!("local-value")
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn crash_after_load_restores_script_set_session_storage() {
    let root = temp_dir("crash-load");
    let addr = spawn_test_server().await;

    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    // `/ss-write` sets sessionStorage from a load-time script; no
    // interaction (`evaluate`/`click`/...) runs after the load.
    browser
        .open_tab(&format!("http://{addr}/ss-write"))
        .await
        .unwrap();
    assert_eq!(
        browser.tabs()[0]
            .session_storage
            .get("s")
            .map(String::as_str),
        Some("per-tab")
    );
    // Prove the load-time autosave reached disk before any interaction
    // (the restore below re-runs the page script, which would mask a
    // missing snapshot if this check were absent).
    let snapshot = std::fs::read_to_string(session_file(&root))
        .expect("profile session snapshot must exist after load");
    assert!(snapshot.contains("per-tab"), "{snapshot}");

    std::mem::forget(browser);

    let mut restored = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    restored.restore_profile_session().await.unwrap();
    assert_eq!(restored.tabs().len(), 1);
    assert_eq!(
        restored
            .active_tab()
            .unwrap()
            .session_storage
            .get("s")
            .map(String::as_str),
        Some("per-tab")
    );
    assert_eq!(
        eval(&mut restored, "sessionStorage.getItem('s')"),
        json!("per-tab")
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn crash_after_navigate_restores_new_page_and_session_storage() {
    let root = temp_dir("crash-navigate");
    let addr = spawn_test_server().await;

    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser
        .open_tab(&format!("http://{addr}/one"))
        .await
        .unwrap();
    eval(
        &mut browser,
        "sessionStorage.setItem('nav-key', 'nav-value'); 'written'",
    );
    browser
        .navigate(&format!("http://{addr}/two"))
        .await
        .unwrap();
    // No interaction after the navigation: the snapshot on disk must
    // already describe the new page (a stale snapshot would restore
    // `/one` instead).
    let snapshot =
        std::fs::read_to_string(session_file(&root)).expect("profile session snapshot exists");
    assert!(snapshot.contains("/two"), "{snapshot}");

    std::mem::forget(browser);

    let mut restored = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    restored.restore_profile_session().await.unwrap();
    assert_eq!(restored.tabs().len(), 1);
    assert_eq!(
        restored.active_tab().unwrap().url().map(|url| url.path()),
        Some("/two")
    );
    assert_eq!(
        restored.active_page().unwrap().title().as_deref(),
        Some("Two")
    );
    assert_eq!(
        restored
            .active_tab()
            .unwrap()
            .session_storage
            .get("nav-key")
            .map(String::as_str),
        Some("nav-value")
    );
    assert_eq!(
        eval(&mut restored, "sessionStorage.getItem('nav-key')"),
        json!("nav-value")
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn non_profile_browser_creates_no_profile_session_artefacts() {
    let root = temp_dir("non-profile");
    let addr = spawn_test_server().await;

    let mut browser = Browser::new(config_with_data_dir(&root));
    browser
        .open_tab(&format!("http://{addr}/ss-write"))
        .await
        .unwrap();
    eval(
        &mut browser,
        "sessionStorage.setItem('crash-key', 'survived'); \
         localStorage.setItem('local-key', 'local-value'); 'written'",
    );

    assert!(
        !root.join("profiles").exists(),
        "non-profile browser must not create a profile directory"
    );
    assert!(!session_file(&root).exists());
    assert!(
        std::fs::read_dir(&root).unwrap().next().is_none(),
        "non-profile browser must not write artefacts under data_dir"
    );
    let _ = std::fs::remove_dir_all(root);
}
