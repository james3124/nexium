mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
        "nexium-idb-fresh-{tag}-{}-{nanos}-{count}",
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

/// Minimal HTTP server that returns the same small HTML document for every
/// path, so pages have a real origin to key IndexedDB storage against.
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
                let body =
                    b"<html><head><title>IDB FRESH</title></head><body><p id=out>ready</p></body></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, head.as_bytes()).await;
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, body).await;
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

async fn browser_with_tab(root: &Path, addr: std::net::SocketAddr, path: &str) -> Browser {
    let mut browser = Browser::with_profile(config_with_data_dir(root), "agent").unwrap();
    browser
        .open_tab(&format!("http://{addr}/{path}"))
        .await
        .unwrap();
    browser
}

/// Create database `name` with one keyless `items` store at version 1,
/// leaving the handle in `globalThis.__db`.
fn open_new_db(browser: &mut Browser, name: &str) {
    eval(
        browser,
        &format!(
            r#"
            var open = indexedDB.open('{name}', 1);
            open.onupgradeneeded = function () {{ open.result.createObjectStore('items'); }};
            open.onsuccess = function () {{ globalThis.__db = open.result; }};
            'open requested';
            "#
        ),
    );
    assert_eq!(
        eval(browser, "typeof globalThis.__db"),
        json!("object"),
        "database was not opened"
    );
}

/// Open the existing database `name` (no version, so no upgrade), leaving
/// the handle in `globalThis.__db`. This loads its state into memory; later
/// calls on this browser reuse that handle without reopening.
fn open_existing_db(browser: &mut Browser, name: &str) {
    eval(
        browser,
        &format!(
            r#"
            var open = indexedDB.open('{name}');
            open.onsuccess = function () {{ globalThis.__db = open.result; }};
            'open requested';
            "#
        ),
    );
    assert_eq!(
        eval(browser, "typeof globalThis.__db"),
        json!("object"),
        "database was not reopened"
    );
}

/// Put `{ v: value }` under string `key` in a readwrite transaction and
/// wait for the transaction's deferred persist to complete.
fn put_key(browser: &mut Browser, key: &str, value: &str) {
    eval(
        browser,
        &format!(
            r#"
            globalThis.__putDone = false;
            var tx = globalThis.__db.transaction('items', 'readwrite');
            tx.oncomplete = function () {{ globalThis.__putDone = true; }};
            tx.objectStore('items').put({{ v: '{value}' }}, '{key}');
            'put queued';
            "#
        ),
    );
    assert_eq!(
        eval(browser, "globalThis.__putDone"),
        json!(true),
        "put of {key} did not complete"
    );
}

/// Read the `v` field stored under `key`, or `"missing"` when absent.
fn get_value(browser: &mut Browser, key: &str) -> Value {
    eval(
        browser,
        &format!(
            r#"
            var request = globalThis.__db.transaction('items').objectStore('items').get('{key}');
            request.onsuccess = function () {{
              globalThis.__got = request.result === undefined ? 'missing' : request.result.v;
            }};
            'get queued';
            "#
        ),
    );
    eval(browser, "globalThis.__got")
}

/// All values in key order.
fn get_all(browser: &mut Browser) -> Value {
    eval(
        browser,
        r#"
        var request = globalThis.__db.transaction('items').objectStore('items').getAll();
        request.onsuccess = function () { globalThis.__all = request.result; };
        'getAll queued';
        "#,
    );
    eval(browser, "globalThis.__all")
}

/// Recursively collect `<name>.json` files in the IndexedDB directory.
fn idb_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(idb_files(&path));
        } else if path.extension().and_then(|value| value.to_str()) == Some("json") {
            files.push(path);
        }
    }
    files
}

#[tokio::test]
async fn already_open_runtime_sees_other_commit_and_does_not_clobber_it() {
    let root = temp_dir("basic");
    let addr = spawn_page_server().await;
    let mut a_browser = browser_with_tab(&root, addr, "a").await;
    let mut b_browser = browser_with_tab(&root, addr, "b").await;

    // A creates the database; B opens (loads) the same database afterwards
    // and keeps that handle/state in memory.
    open_new_db(&mut a_browser, "freshdb");
    open_existing_db(&mut b_browser, "freshdb");

    // A commits a write. B reads through its already-open handle — no
    // reopen — and must observe A's value (clean reload at transaction
    // creation / ensure_loaded).
    put_key(&mut a_browser, "ka", "from-a");
    assert_eq!(get_value(&mut b_browser, "ka"), json!("from-a"));

    // B now writes a different key and commits. Its persist must be based
    // on A's newer state, so A's key survives; A then sees both keys.
    put_key(&mut b_browser, "kb", "from-b");
    assert_eq!(
        get_all(&mut a_browser),
        json!([{"v": "from-a"}, {"v": "from-b"}]),
        "B's commit must not clobber A's key"
    );
    assert_eq!(
        get_all(&mut b_browser),
        json!([{"v": "from-a"}, {"v": "from-b"}])
    );

    let _ = std::fs::remove_dir_all(root);
}

/// Hold B's transaction in its pending state (put applied, dirty, persist
/// deferred) by spinning inside the put's success handler — the handler
/// runs before transaction completion, which is exactly the window in
/// which the other runtime commits. Returns both browsers (A's handed
/// back from the writer thread).
async fn pending_tx_while_other_runtime_commits(
    root: &Path,
    addr: std::net::SocketAddr,
    abort_after_spin: bool,
) -> (Browser, Browser) {
    let mut a_browser = browser_with_tab(root, addr, "a").await;
    let mut b_browser = browser_with_tab(root, addr, "b").await;
    open_new_db(&mut a_browser, "penddb");
    open_existing_db(&mut b_browser, "penddb");

    // Runtime A commits `ka` from its own thread while B's handler spins.
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        put_key(&mut a_browser, "ka", "from-a");
        a_browser
    });

    let after_spin = if abort_after_spin { "tx.abort();" } else { "" };
    eval(
        &mut b_browser,
        &format!(
            r#"
            globalThis.__bDone = false;
            globalThis.__bAborted = false;
            var tx = globalThis.__db.transaction('items', 'readwrite');
            tx.oncomplete = function () {{ globalThis.__bDone = true; }};
            tx.onabort = function () {{ globalThis.__bAborted = true; }};
            var request = tx.objectStore('items').put({{ v: 'from-b' }}, 'kb');
            request.onsuccess = function () {{
              var end = Date.now() + 3000;
              while (Date.now() < end) {{}}
              {after_spin}
            }};
            'pending transaction queued';
            "#
        ),
    );

    let a_browser = writer.join().expect("runtime A writer thread panicked");
    (a_browser, b_browser)
}

#[tokio::test]
async fn pending_tx_completion_merges_other_runtime_commit() {
    let root = temp_dir("merge");
    let addr = spawn_page_server().await;
    let (mut a_browser, mut b_browser) =
        pending_tx_while_other_runtime_commits(&root, addr, false).await;

    // Documented rule: at completion the deferred persist first merges
    // B's delta (kb) onto A's newer on-disk state, so neither committed
    // write is lost (same-key conflicts would go to the completer).
    assert_eq!(eval(&mut b_browser, "globalThis.__bDone"), json!(true));
    assert_eq!(eval(&mut b_browser, "globalThis.__bAborted"), json!(false));
    assert_eq!(
        get_all(&mut b_browser),
        json!([{"v": "from-a"}, {"v": "from-b"}]),
        "merged completion must keep A's committed key"
    );
    assert_eq!(
        get_all(&mut a_browser),
        json!([{"v": "from-a"}, {"v": "from-b"}]),
        "runtime A must observe B's merged key"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn pending_tx_abort_preserves_other_runtime_commit() {
    let root = temp_dir("abortmerge");
    let addr = spawn_page_server().await;
    let (mut a_browser, mut b_browser) =
        pending_tx_while_other_runtime_commits(&root, addr, true).await;

    // Documented rule: an aborted transaction discards its delta without
    // persisting or merging; the next clean access reloads A's committed
    // state wholesale, so A's write survives and B's aborted write is gone.
    assert_eq!(eval(&mut b_browser, "globalThis.__bAborted"), json!(true));
    assert_eq!(eval(&mut b_browser, "globalThis.__bDone"), json!(false));
    assert_eq!(
        get_all(&mut b_browser),
        json!([{"v": "from-a"}]),
        "abort must not lose A's committed key or keep B's aborted key"
    );
    assert_eq!(get_all(&mut a_browser), json!([{"v": "from-a"}]));

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn externally_deleted_file_is_observed_and_recreated_on_reopen() {
    let root = temp_dir("deleted");
    let addr = spawn_page_server().await;
    let mut b_browser = browser_with_tab(&root, addr, "b").await;
    open_new_db(&mut b_browser, "gone");
    put_key(&mut b_browser, "k1", "original");
    assert_eq!(get_value(&mut b_browser, "k1"), json!("original"));

    // Delete the persisted file behind the runtime's back.
    let index_dir = root.join("profiles/agent/storage/indexeddb");
    let files = idb_files(&index_dir);
    assert_eq!(files.len(), 1, "expected a single persisted database file");
    std::fs::remove_file(&files[0]).unwrap();

    // Documented behaviour: the next clean access reloads the missing
    // file as an absent (empty) database, so the already-open handle's
    // store no longer exists — a NotFoundError, not a panic or stale read.
    eval(
        &mut b_browser,
        r#"
        globalThis.__err = '';
        try {
          var store = globalThis.__db.transaction('items').objectStore('items');
          var request = store.get('k1');
          request.onsuccess = function () { globalThis.__err = 'no-throw'; };
        } catch (e) {
          globalThis.__err = e && e.message ? e.message : String(e);
        }
        'attempted';
        "#,
    );
    let err = eval(&mut b_browser, "globalThis.__err");
    assert!(
        err.as_str().unwrap_or("").contains("NotFoundError"),
        "expected a NotFoundError after external deletion, got {err}"
    );

    // Reopening with a higher version runs an upgrade that recreates the
    // store, and the next write recreates the file cleanly. The v1 handle is
    // still open, so the v2 open blocks until it closes (slice 5b
    // versionchange semantics); close it from its onversionchange handler.
    eval(
        &mut b_browser,
        r#"
        globalThis.__db.onversionchange = function () { globalThis.__db.close(); };
        var open = indexedDB.open('gone', 2);
        open.onupgradeneeded = function () { open.result.createObjectStore('items'); };
        open.onsuccess = function () { globalThis.__db = open.result; };
        'reopening at version 2';
        "#,
    );
    // Pump once more so the parked upgrade can complete after the close.
    eval(&mut b_browser, "'pump';");
    assert_eq!(
        eval(&mut b_browser, "typeof globalThis.__db"),
        json!("object")
    );
    put_key(&mut b_browser, "k1", "recreated");
    let files = idb_files(&index_dir);
    assert_eq!(files.len(), 1, "the database file should be recreated");

    // A fresh runtime reads the recreated value back from disk.
    let mut c_browser = browser_with_tab(&root, addr, "c").await;
    open_existing_db(&mut c_browser, "gone");
    assert_eq!(get_value(&mut c_browser, "k1"), json!("recreated"));

    let _ = std::fs::remove_dir_all(root);
}
