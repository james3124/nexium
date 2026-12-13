//! Slice 5b: cross-runtime connection registry with blocking version
//! upgrades and `deleteDatabase` (`onversionchange` / `onblocked`).
//!
//! Polling model under test: blocked requests are parked in the
//! process-wide registry and only progress when a runtime pumps its
//! IndexedDB task queue (`process_one`, reached from every
//! `Browser::evaluate` drain). Tests therefore pump explicitly — via a
//! trivial evaluation or a further operation — between closing the
//! blocking connection and reading the outcome flags in a *separate*
//! evaluation (the evaluation that reads a flag returns the value it
//! saw before that evaluation's own drain runs).

mod common;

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
        "nexium-idb-verchange-{tag}-{}-{nanos}-{count}",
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
                    b"<html><head><title>IDB VC</title></head><body><p id=out>ready</p></body></html>";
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

/// Read a JS expression in its own evaluation (after any pumping
/// evaluation has completed, so the value reflects the drained state).
fn flag(browser: &mut Browser, expr: &str) -> Value {
    eval(browser, expr)
}

/// Pump this runtime's IndexedDB task queue (the drain behind every
/// evaluation runs the registry poll). Issuing a trivial evaluation is
/// enough; tests that must also exercise `onversionchange` delivery
/// issue a real operation instead (see `get_value` use in the upgrade
/// test).
fn pump(browser: &mut Browser) {
    eval(browser, "globalThis.__pump = (globalThis.__pump || 0) + 1;");
}

async fn browser_with_tab(root: &Path, addr: std::net::SocketAddr, path: &str) -> Browser {
    let mut browser = Browser::with_profile(config_with_data_dir(root), "agent").unwrap();
    browser
        .open_tab(&format!("http://{addr}/{path}"))
        .await
        .unwrap();
    browser
}

/// Open `name` at `version`, leaving the handle in `globalThis.__db` and
/// recording `onblocked`/`onupgradeneeded`/`onsuccess` flags (prefixed
/// with `prefix`) plus the upgrade event versions.
fn open_db(browser: &mut Browser, name: &str, version: u64, prefix: &str, new_store: &str) {
    eval(
        browser,
        &format!(
            r#"
            globalThis.{prefix}Blocked = false;
            globalThis.{prefix}Upgraded = false;
            globalThis.{prefix}Success = false;
            var open = indexedDB.open('{name}', {version});
            open.onblocked = function (event) {{
              globalThis.{prefix}Blocked = true;
              globalThis.{prefix}BlockedEvent =
                event.type + ':' + event.oldVersion + '->' + event.newVersion;
            }};
            open.onupgradeneeded = function (event) {{
              globalThis.{prefix}Upgraded = true;
              globalThis.{prefix}UpgradeEvent =
                event.type + ':' + event.oldVersion + '->' + event.newVersion;
              open.result.createObjectStore('{new_store}');
            }};
            open.onsuccess = function () {{
              globalThis.{prefix}Success = true;
              globalThis.__db = open.result;
            }};
            'open requested';
            "#
        ),
    );
}

/// Put `{ v: value }` under string `key` in `store` via the handle in
/// `globalThis.__db` (or `handle_expr`) and wait for tx completion.
fn put_value(browser: &mut Browser, handle_expr: &str, store: &str, key: &str, value: &str) {
    eval(
        browser,
        &format!(
            r#"
            globalThis.__putDone = false;
            var tx = {handle_expr}.transaction('{store}', 'readwrite');
            tx.oncomplete = function () {{ globalThis.__putDone = true; }};
            tx.objectStore('{store}').put({{ v: '{value}' }}, '{key}');
            'put queued';
            "#
        ),
    );
    assert_eq!(
        eval(browser, "globalThis.__putDone"),
        json!(true),
        "put of {key} into {store} did not complete"
    );
}

/// Read the `v` field stored under `key` in `store`, or `"missing"`.
fn get_value(browser: &mut Browser, handle_expr: &str, store: &str, key: &str) -> Value {
    eval(
        browser,
        &format!(
            r#"
            var request = {handle_expr}.transaction('{store}').objectStore('{store}').get('{key}');
            request.onsuccess = function () {{
              globalThis.__got = request.result === undefined ? 'missing' : request.result.v;
            }};
            'get queued';
            "#
        ),
    );
    eval(browser, "globalThis.__got")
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
async fn upgrade_blocked_until_other_connection_closes() {
    let root = temp_dir("upgrade");
    let addr = spawn_page_server().await;
    let mut a_browser = browser_with_tab(&root, addr, "a").await;
    let mut b_browser = browser_with_tab(&root, addr, "b").await;

    // B opens v1 and commits a value other runtimes must keep seeing.
    open_db(&mut b_browser, "vcdb", 1, "__bOpen", "items");
    assert_eq!(
        flag(&mut b_browser, "globalThis.__bOpenSuccess"),
        json!(true)
    );
    put_value(&mut b_browser, "globalThis.__db", "items", "k1", "v1val");
    eval(
        &mut b_browser,
        r#"
        globalThis.__bVersionChange = '';
        globalThis.__bClosed = false;
        globalThis.__db.onversionchange = function (event) {
          globalThis.__bVersionChange =
            event.type + ':' + event.oldVersion + '->' + event.newVersion;
        };
        globalThis.__db.onclose = function () { globalThis.__bClosed = true; };
        'handlers set';
        "#,
    );

    // A opens v2: blocked by B's connection. `onblocked` fires during
    // A's drain; the upgrade and success must not have happened yet.
    open_db(&mut a_browser, "vcdb", 2, "__aOpen", "items2");
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenBlocked"),
        json!(true)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenBlockedEvent"),
        json!("blocked:1->2")
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenSuccess"),
        json!(false)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenUpgraded"),
        json!(false)
    );

    // B pumps by issuing a get: the poll fires B's `onversionchange`
    // exactly once, and the get still reads the v1 value.
    assert_eq!(
        get_value(&mut b_browser, "globalThis.__db", "items", "k1"),
        json!("v1val")
    );
    assert_eq!(
        flag(&mut b_browser, "globalThis.__bVersionChange"),
        json!("versionchange:1->2")
    );

    // A pumps while B is still open: still blocked (`onblocked` does not
    // refire as a side effect of pumping, and no success yet).
    pump(&mut a_browser);
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenSuccess"),
        json!(false)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenUpgraded"),
        json!(false)
    );

    // B closes (unregisters + fires onclose); A pumps and the pending
    // upgrade completes with the usual semantics.
    eval(&mut b_browser, "globalThis.__db.close();");
    assert_eq!(flag(&mut b_browser, "globalThis.__bClosed"), json!(true));
    pump(&mut a_browser);
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenUpgraded"),
        json!(true)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenUpgradeEvent"),
        json!("upgradeneeded:1->2")
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenSuccess"),
        json!(true)
    );
    assert_eq!(flag(&mut a_browser, "globalThis.__db.version"), json!(2.0));

    // The new store exists and is usable, and B's committed v1 data is
    // still visible through the upgraded handle.
    put_value(&mut a_browser, "globalThis.__db", "items2", "k2", "v2val");
    assert_eq!(
        get_value(&mut a_browser, "globalThis.__db", "items2", "k2"),
        json!("v2val")
    );
    assert_eq!(
        get_value(&mut a_browser, "globalThis.__db", "items", "k1"),
        json!("v1val")
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn delete_blocked_until_close() {
    let root = temp_dir("delete");
    let addr = spawn_page_server().await;
    let mut a_browser = browser_with_tab(&root, addr, "a").await;
    let mut b_browser = browser_with_tab(&root, addr, "b").await;
    let index_dir = root.join("profiles/agent/storage/indexeddb");

    open_db(&mut b_browser, "deldb", 1, "__bOpen", "items");
    assert_eq!(
        flag(&mut b_browser, "globalThis.__bOpenSuccess"),
        json!(true)
    );
    put_value(&mut b_browser, "globalThis.__db", "items", "k1", "keepme");
    eval(
        &mut b_browser,
        r#"
        globalThis.__bVersionChange = '';
        globalThis.__db.onversionchange = function (event) {
          globalThis.__bVersionChange =
            event.type + ':' + event.oldVersion + '->' + event.newVersion;
        };
        'handler set';
        "#,
    );
    assert_eq!(idb_files(&index_dir).len(), 1);

    // A deletes while B's connection is open: onblocked fires, deletion
    // is deferred (file and data intact).
    eval(
        &mut a_browser,
        r#"
        globalThis.__aDelBlocked = false;
        globalThis.__aDelSuccess = false;
        var del = indexedDB.deleteDatabase('deldb');
        del.onblocked = function () { globalThis.__aDelBlocked = true; };
        del.onsuccess = function () { globalThis.__aDelSuccess = true; };
        'delete requested';
        "#,
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aDelBlocked"),
        json!(true)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aDelSuccess"),
        json!(false)
    );
    assert_eq!(
        idb_files(&index_dir).len(),
        1,
        "file must survive a blocked delete"
    );

    // B pumps (a get): its onversionchange fires for the pending delete.
    assert_eq!(
        get_value(&mut b_browser, "globalThis.__db", "items", "k1"),
        json!("keepme")
    );
    assert_eq!(
        flag(&mut b_browser, "globalThis.__bVersionChange"),
        json!("versionchange:1->0")
    );

    // A pumps while B is still open: still deferred.
    pump(&mut a_browser);
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aDelSuccess"),
        json!(false)
    );
    assert_eq!(idb_files(&index_dir).len(), 1);

    // B closes; A pumps and the delete completes.
    eval(&mut b_browser, "globalThis.__db.close();");
    pump(&mut a_browser);
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aDelSuccess"),
        json!(true)
    );
    assert_eq!(
        idb_files(&index_dir).len(),
        0,
        "file must be removed after delete"
    );

    // Reopening recreates an empty database at v1 (upgrade fires again).
    open_db(&mut a_browser, "deldb", 1, "__aReopen", "items");
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aReopenUpgraded"),
        json!(true)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aReopenSuccess"),
        json!(true)
    );
    assert_eq!(
        get_value(&mut a_browser, "globalThis.__db", "items", "k1"),
        json!("missing")
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn equal_and_lower_version_opens_do_not_block() {
    let root = temp_dir("equal");
    let addr = spawn_page_server().await;
    let mut a_browser = browser_with_tab(&root, addr, "a").await;
    let mut b_browser = browser_with_tab(&root, addr, "b").await;

    // B holds the only connection, at v2.
    open_db(&mut b_browser, "eqdb", 2, "__bOpen", "items");
    assert_eq!(
        flag(&mut b_browser, "globalThis.__bOpenSuccess"),
        json!(true)
    );

    // A opens the same version (explicitly and via no-version): both
    // succeed immediately despite B's open connection.
    for (expr, prefix) in [
        ("indexedDB.open('eqdb', 2)", "__aEq"),
        ("indexedDB.open('eqdb')", "__aNoVer"),
    ] {
        eval(
            &mut a_browser,
            &format!(
                r#"
                globalThis.{prefix}Blocked = false;
                globalThis.{prefix}Success = false;
                var open = {expr};
                open.onblocked = function () {{ globalThis.{prefix}Blocked = true; }};
                open.onsuccess = function () {{ globalThis.{prefix}Success = true; }};
                'open requested';
                "#
            ),
        );
        assert_eq!(
            flag(&mut a_browser, &format!("globalThis.{prefix}Success")),
            json!(true),
            "{prefix} open must succeed immediately"
        );
        assert_eq!(
            flag(&mut a_browser, &format!("globalThis.{prefix}Blocked")),
            json!(false),
            "{prefix} open must not block"
        );
    }

    // A lower-version open errors (VersionError) instead of blocking.
    eval(
        &mut a_browser,
        r#"
        globalThis.__aLowBlocked = false;
        globalThis.__aLowError = '';
        var open = indexedDB.open('eqdb', 1);
        open.onblocked = function () { globalThis.__aLowBlocked = true; };
        open.onerror = function () { globalThis.__aLowError = String(open.error); };
        'open requested';
        "#,
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aLowBlocked"),
        json!(false)
    );
    let error = flag(&mut a_browser, "globalThis.__aLowError");
    assert!(
        error.as_str().unwrap_or("").contains("VersionError"),
        "expected a VersionError, got {error}"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn same_runtime_upgrade_blocks_until_first_close() {
    let root = temp_dir("same");
    let addr = spawn_page_server().await;
    let mut browser = browser_with_tab(&root, addr, "a").await;

    open_db(&mut browser, "samedb", 1, "__v1", "items");
    assert_eq!(flag(&mut browser, "globalThis.__v1Success"), json!(true));
    eval(
        &mut browser,
        r#"
        globalThis.__v1VersionChange = '';
        globalThis.__db.onversionchange = function (event) {
          globalThis.__v1VersionChange =
            event.type + ':' + event.oldVersion + '->' + event.newVersion;
        };
        globalThis.__db1 = globalThis.__db;
        'handler set';
        "#,
    );

    // A second open at v2 in the same page blocks on the v1 connection
    // (a different connection id in the same runtime). The v1 object's
    // onversionchange fires on the next pump in that same drain.
    eval(
        &mut browser,
        r#"
        globalThis.__v2Blocked = false;
        globalThis.__v2Success = false;
        globalThis.__v2Upgraded = false;
        var open2 = indexedDB.open('samedb', 2);
        open2.onblocked = function () { globalThis.__v2Blocked = true; };
        open2.onupgradeneeded = function () {
          globalThis.__v2Upgraded = true;
          open2.result.createObjectStore('items2');
        };
        open2.onsuccess = function () {
          globalThis.__v2Success = true;
          globalThis.__db2 = open2.result;
        };
        'open v2 requested';
        "#,
    );
    assert_eq!(flag(&mut browser, "globalThis.__v2Blocked"), json!(true));
    assert_eq!(flag(&mut browser, "globalThis.__v2Success"), json!(false));
    assert_eq!(flag(&mut browser, "globalThis.__v2Upgraded"), json!(false));
    assert_eq!(
        flag(&mut browser, "globalThis.__v1VersionChange"),
        json!("versionchange:1->2")
    );

    // Pumping without closing the v1 connection changes nothing.
    pump(&mut browser);
    assert_eq!(flag(&mut browser, "globalThis.__v2Success"), json!(false));

    // Closing the first handle unblocks the pending upgrade; the next
    // pump completes it.
    eval(&mut browser, "globalThis.__db1.close();");
    pump(&mut browser);
    assert_eq!(flag(&mut browser, "globalThis.__v2Upgraded"), json!(true));
    assert_eq!(flag(&mut browser, "globalThis.__v2Success"), json!(true));
    assert_eq!(flag(&mut browser, "globalThis.__db2.version"), json!(2.0));
    put_value(&mut browser, "globalThis.__db2", "items2", "k", "sameval");
    assert_eq!(
        get_value(&mut browser, "globalThis.__db2", "items2", "k"),
        json!("sameval")
    );

    // Same-runtime close-then-delete in one task sequence needs no
    // manual pumping tricks: the close unregisters synchronously and
    // the queued delete executes right after it.
    eval(
        &mut browser,
        r#"
        globalThis.__sameDelSuccess = false;
        globalThis.__db2.close();
        var del = indexedDB.deleteDatabase('samedb');
        del.onsuccess = function () { globalThis.__sameDelSuccess = true; };
        'close then delete';
        "#,
    );
    assert_eq!(
        flag(&mut browser, "globalThis.__sameDelSuccess"),
        json!(true)
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn no_connection_upgrade_and_delete_succeed_immediately() {
    let root = temp_dir("free");
    let addr = spawn_page_server().await;
    let mut browser = browser_with_tab(&root, addr, "a").await;
    let index_dir = root.join("profiles/agent/storage/indexeddb");

    // v1, then close, then v2: no registered connections at upgrade
    // time, so no blocking (regression for the pre-registry behaviour).
    open_db(&mut browser, "freedb", 1, "__v1", "items");
    assert_eq!(flag(&mut browser, "globalThis.__v1Success"), json!(true));
    eval(&mut browser, "globalThis.__db.close();");

    open_db(&mut browser, "freedb", 2, "__v2", "items2");
    assert_eq!(flag(&mut browser, "globalThis.__v2Blocked"), json!(false));
    assert_eq!(flag(&mut browser, "globalThis.__v2Upgraded"), json!(true));
    assert_eq!(flag(&mut browser, "globalThis.__v2Success"), json!(true));
    assert_eq!(flag(&mut browser, "globalThis.__db.version"), json!(2.0));

    // Delete with no open connections also succeeds immediately.
    eval(&mut browser, "globalThis.__db.close();");
    eval(
        &mut browser,
        r#"
        globalThis.__delBlocked = false;
        globalThis.__delSuccess = false;
        var del = indexedDB.deleteDatabase('freedb');
        del.onblocked = function () { globalThis.__delBlocked = true; };
        del.onsuccess = function () { globalThis.__delSuccess = true; };
        'delete requested';
        "#,
    );
    assert_eq!(flag(&mut browser, "globalThis.__delBlocked"), json!(false));
    assert_eq!(flag(&mut browser, "globalThis.__delSuccess"), json!(true));
    assert_eq!(idb_files(&index_dir).len(), 0);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn in_memory_mode_blocks_by_name_within_process() {
    // No profile: `indexeddb_dir` is None, so the registry keys by
    // database name alone (documented process-local coordination; the
    // two runtimes keep separate in-memory contents, so only the
    // blocking flags/version are asserted here, not shared data).
    let addr = spawn_page_server().await;
    let mut a_browser = Browser::new(Config::default());
    a_browser
        .open_tab(&format!("http://{addr}/a"))
        .await
        .unwrap();
    let mut b_browser = Browser::new(Config::default());
    b_browser
        .open_tab(&format!("http://{addr}/b"))
        .await
        .unwrap();

    open_db(&mut b_browser, "memvcdb", 1, "__bOpen", "items");
    assert_eq!(
        flag(&mut b_browser, "globalThis.__bOpenSuccess"),
        json!(true)
    );

    open_db(&mut a_browser, "memvcdb", 2, "__aOpen", "items2");
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenBlocked"),
        json!(true)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenSuccess"),
        json!(false)
    );

    eval(&mut b_browser, "globalThis.__db.close();");
    pump(&mut a_browser);
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenUpgraded"),
        json!(true)
    );
    assert_eq!(
        flag(&mut a_browser, "globalThis.__aOpenSuccess"),
        json!(true)
    );
    assert_eq!(flag(&mut a_browser, "globalThis.__db.version"), json!(2.0));
}
