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
        "nexium-idb-tx-{tag}-{}-{nanos}-{count}",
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
                    b"<html><head><title>IDB TX</title></head><body><p id=out>ready</p></body></html>";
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

/// Open (creating if needed) a database whose stores are created by
/// `upgrade_body` inside `onupgradeneeded`, leaving it in `globalThis.__db`.
fn open_db(browser: &mut Browser, db_name: &str, upgrade_body: &str) {
    eval(
        browser,
        &format!(
            r#"
            var open = indexedDB.open('{db_name}', 1);
            open.onupgradeneeded = function () {{ {upgrade_body} }};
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

#[tokio::test]
async fn readonly_transaction_rejects_writes_but_allows_reads() {
    let root = temp_dir("readonly");
    let addr = spawn_page_server().await;
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();
    open_db(
        &mut browser,
        "rodb",
        "open.result.createObjectStore('items', { keyPath: 'id' });",
    );

    // Seed one record through a readwrite transaction.
    eval(
        &mut browser,
        r#"
        var seed = globalThis.__db.transaction('items', 'readwrite').objectStore('items');
        var seeded = seed.put({ id: 1, v: 'original' });
        seeded.onsuccess = function () { globalThis.__seeded = true; };
        'seeded';
        "#,
    );
    assert_eq!(eval(&mut browser, "globalThis.__seeded"), json!(true));

    // Every write form on a readonly transaction throws synchronously with
    // a ReadOnlyError, and reads (including cursors) still work there.
    eval(
        &mut browser,
        r#"
        globalThis.__roErrors = [];
        globalThis.__roCursorValues = [];
        var store = globalThis.__db.transaction('items', 'readonly').objectStore('items');
        function attempt(label, fn) {
          try { fn(); globalThis.__roErrors.push(label + ':no-throw'); }
          catch (e) { globalThis.__roErrors.push(label + ':' + (e && e.message ? e.message : String(e))); }
        }
        attempt('put', function () { store.put({ id: 1, v: 'changed' }); });
        attempt('add', function () { store.add({ id: 2, v: 'added' }); });
        attempt('delete', function () { store.delete(1); });
        attempt('clear', function () { store.clear(); });
        var got = store.get(1);
        got.onsuccess = function () { globalThis.__roValue = got.result && got.result.v; };
        var cursorReq = store.openCursor();
        cursorReq.onsuccess = function () {
          var row = cursorReq.result;
          if (row) { globalThis.__roCursorValues.push(row.value.v); row.continue(); }
        };
        'readonly attempts queued';
        "#,
    );
    let errors = eval(&mut browser, "globalThis.__roErrors");
    let errors = errors
        .as_array()
        .unwrap_or_else(|| panic!("expected an array, got {errors}"));
    assert_eq!(
        errors.len(),
        4,
        "expected four readonly write attempts, got {errors:?}"
    );
    for (index, label) in ["put", "add", "delete", "clear"].iter().enumerate() {
        let message = errors[index].as_str().unwrap_or("");
        assert!(
            message.starts_with(&format!("{label}:")) && message.contains("ReadOnlyError"),
            "readonly {label} should fail with a ReadOnlyError, got {message:?}"
        );
    }
    assert_eq!(
        eval(&mut browser, "globalThis.__roValue"),
        json!("original")
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__roCursorValues"),
        json!(["original"]),
        "cursors must be usable in a readonly transaction"
    );

    // The rejected writes did not mutate the store.
    eval(
        &mut browser,
        r#"
        var check = globalThis.__db.transaction('items').objectStore('items').getAll();
        check.onsuccess = function () { globalThis.__afterRo = check.result; };
        'check queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__afterRo"),
        json!([{"id": 1.0, "v": "original"}])
    );

    // The same writes succeed in a readwrite transaction; `add` on an
    // existing key fails asynchronously with a ConstraintError.
    eval(
        &mut browser,
        r#"
        globalThis.__rwErrors = [];
        var store = globalThis.__db.transaction('items', 'readwrite').objectStore('items');
        var put = store.put({ id: 1, v: 'changed' });
        put.onsuccess = function () { globalThis.__putDone = true; };
        var add = store.add({ id: 2, v: 'added' });
        add.onsuccess = function () { globalThis.__addDone = true; };
        var dup = store.add({ id: 2, v: 'duplicate' });
        dup.onerror = function () { globalThis.__rwErrors.push(dup.error); };
        'readwrite writes queued';
        "#,
    );
    assert_eq!(eval(&mut browser, "globalThis.__putDone"), json!(true));
    assert_eq!(eval(&mut browser, "globalThis.__addDone"), json!(true));
    let dup_errors = eval(&mut browser, "globalThis.__rwErrors");
    let dup_message = dup_errors
        .as_array()
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        dup_message.contains("ConstraintError"),
        "duplicate add should fail with a ConstraintError, got {dup_message:?}"
    );

    // Omitting the mode defaults to readwrite.
    eval(
        &mut browser,
        r#"
        var store = globalThis.__db.transaction('items').objectStore('items');
        var request = store.put({ id: 3, v: 'default-mode' });
        request.onsuccess = function () { globalThis.__defaultDone = true; };
        'default-mode write queued';
        "#,
    );
    assert_eq!(eval(&mut browser, "globalThis.__defaultDone"), json!(true));
    eval(
        &mut browser,
        r#"
        var all = globalThis.__db.transaction('items').objectStore('items').getAll();
        all.onsuccess = function () { globalThis.__finalAll = all.result; };
        'final read queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__finalAll"),
        json!([
            {"id": 1.0, "v": "changed"},
            {"id": 2.0, "v": "added"},
            {"id": 3.0, "v": "default-mode"}
        ])
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn object_store_outside_transaction_scope_throws() {
    let root = temp_dir("scope");
    let addr = spawn_page_server().await;
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();
    open_db(
        &mut browser,
        "scopedb",
        "open.result.createObjectStore('a', { keyPath: 'id' }); open.result.createObjectStore('b', { keyPath: 'id' });",
    );

    eval(
        &mut browser,
        r#"
        globalThis.__scopeErrors = [];
        var tx = globalThis.__db.transaction('a', 'readwrite');
        try { tx.objectStore('b'); globalThis.__scopeErrors.push('b:no-throw'); }
        catch (e) { globalThis.__scopeErrors.push('b:' + (e && e.message ? e.message : String(e))); }
        try { globalThis.__scopeA = tx.objectStore('a').name; }
        catch (e) { globalThis.__scopeErrors.push('a:' + (e && e.message ? e.message : String(e))); }
        var wide = globalThis.__db.transaction(['a', 'b'], 'readwrite');
        try { globalThis.__scopeB = wide.objectStore('b').name; }
        catch (e) { globalThis.__scopeErrors.push('wide-b:' + (e && e.message ? e.message : String(e))); }
        'scope checks done';
        "#,
    );
    assert_eq!(eval(&mut browser, "globalThis.__scopeA"), json!("a"));
    assert_eq!(eval(&mut browser, "globalThis.__scopeB"), json!("b"));
    let errors = eval(&mut browser, "globalThis.__scopeErrors");
    let errors = errors
        .as_array()
        .unwrap_or_else(|| panic!("expected an array, got {errors}"));
    assert_eq!(
        errors.len(),
        1,
        "only the out-of-scope access should fail, got {errors:?}"
    );
    let message = errors[0].as_str().unwrap_or("");
    assert!(
        message.starts_with("b:") && message.contains("NotFoundError"),
        "out-of-scope objectStore should throw a NotFoundError, got {message:?}"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn abort_rolls_back_put_and_delete_and_fires_onabort_only() {
    let root = temp_dir("abort");
    let addr = spawn_page_server().await;
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();
    open_db(
        &mut browser,
        "abortdb",
        "open.result.createObjectStore('items', { keyPath: 'id' });",
    );
    eval(
        &mut browser,
        r#"
        var store = globalThis.__db.transaction('items', 'readwrite').objectStore('items');
        store.put({ id: 1, v: 'old' });
        store.put({ id: 2, v: 'keep' });
        'seeded';
        "#,
    );

    // Both the put and the delete are applied before abort() runs (from the
    // delete request's success handler), so this exercises snapshot
    // rollback rather than queued-request suppression.
    eval(
        &mut browser,
        r#"
        globalThis.__txCompleted = false;
        globalThis.__txAborted = false;
        globalThis.__latePutError = '';
        var tx = globalThis.__db.transaction('items', 'readwrite');
        var store = tx.objectStore('items');
        tx.oncomplete = function () { globalThis.__txCompleted = true; };
        tx.onabort = function () { globalThis.__txAborted = true; };
        store.put({ id: 1, v: 'new' });
        var del = store.delete(2);
        del.onsuccess = function () {
          tx.abort();
          try { store.put({ id: 3, v: 'late' }); globalThis.__latePutError = 'no-throw'; }
          catch (e) { globalThis.__latePutError = e && e.message ? e.message : String(e); }
        };
        'aborting transaction queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__txAborted"),
        json!(true),
        "onabort should fire"
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__txCompleted"),
        json!(false),
        "oncomplete must not fire for an aborted transaction"
    );
    let late = eval(&mut browser, "globalThis.__latePutError");
    assert!(
        late.as_str().unwrap_or("").contains("AbortError"),
        "a write after abort() should fail with an AbortError, got {late:?}"
    );

    // A fresh read sees the pre-transaction values: the put is undone and
    // the deleted record is back.
    eval(
        &mut browser,
        r#"
        var store = globalThis.__db.transaction('items').objectStore('items');
        var all = store.getAll();
        all.onsuccess = function () { globalThis.__afterAbort = all.result; };
        'post-abort read queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__afterAbort"),
        json!([{"id": 1.0, "v": "old"}, {"id": 2.0, "v": "keep"}]),
        "abort must roll back both the put and the delete"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn two_puts_commit_together_and_abort_after_first_hides_both() {
    let root = temp_dir("twoputs");
    let addr = spawn_page_server().await;
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();
    open_db(
        &mut browser,
        "pairdb",
        "open.result.createObjectStore('items', { keyPath: 'id' });",
    );

    // Both puts in one readwrite transaction are visible after completion.
    eval(
        &mut browser,
        r#"
        globalThis.__pairCompleted = false;
        var tx = globalThis.__db.transaction('items', 'readwrite');
        tx.oncomplete = function () { globalThis.__pairCompleted = true; };
        var store = tx.objectStore('items');
        store.put({ id: 1, v: 'one' });
        store.put({ id: 2, v: 'two' });
        'pair queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__pairCompleted"),
        json!(true)
    );
    eval(
        &mut browser,
        r#"
        var all = globalThis.__db.transaction('items').objectStore('items').getAll();
        all.onsuccess = function () { globalThis.__pairAll = all.result; };
        'pair read queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__pairAll"),
        json!([{"id": 1.0, "v": "one"}, {"id": 2.0, "v": "two"}])
    );

    // Aborting after the first put's success hides both puts of the second
    // transaction: the first is rolled back, the second never applies.
    eval(
        &mut browser,
        r#"
        globalThis.__pairAborted = false;
        globalThis.__pairCompleted2 = false;
        var tx = globalThis.__db.transaction('items', 'readwrite');
        tx.onabort = function () { globalThis.__pairAborted = true; };
        tx.oncomplete = function () { globalThis.__pairCompleted2 = true; };
        var store = tx.objectStore('items');
        var first = store.put({ id: 3, v: 'three' });
        first.onsuccess = function () { tx.abort(); };
        store.put({ id: 4, v: 'four' });
        'aborting pair queued';
        "#,
    );
    assert_eq!(eval(&mut browser, "globalThis.__pairAborted"), json!(true));
    assert_eq!(
        eval(&mut browser, "globalThis.__pairCompleted2"),
        json!(false)
    );
    eval(
        &mut browser,
        r#"
        var all = globalThis.__db.transaction('items').objectStore('items').getAll();
        all.onsuccess = function () { globalThis.__pairAllAfter = all.result; };
        'pair re-read queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__pairAllAfter"),
        json!([{"id": 1.0, "v": "one"}, {"id": 2.0, "v": "two"}]),
        "neither put of the aborted transaction should be visible"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn zero_request_transaction_fires_oncomplete() {
    let root = temp_dir("zerotx");
    let addr = spawn_page_server().await;
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();
    open_db(
        &mut browser,
        "zerodb",
        "open.result.createObjectStore('items', { keyPath: 'id' });",
    );

    eval(
        &mut browser,
        r#"
        globalThis.__zeroComplete = 0;
        globalThis.__zeroAbort = false;
        var tx = globalThis.__db.transaction('items', 'readwrite');
        tx.oncomplete = function () { globalThis.__zeroComplete += 1; };
        tx.onabort = function () { globalThis.__zeroAbort = true; };
        var ro = globalThis.__db.transaction('items', 'readonly');
        ro.oncomplete = function () { globalThis.__zeroComplete += 10; };
        'zero-request transactions created';
        "#,
    );
    // Both transactions complete on the next drain (a later evaluate), each
    // exactly once.
    assert_eq!(eval(&mut browser, "globalThis.__zeroComplete"), json!(11.0));
    assert_eq!(eval(&mut browser, "globalThis.__zeroAbort"), json!(false));
    assert_eq!(eval(&mut browser, "globalThis.__zeroComplete"), json!(11.0));

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn committed_write_survives_reload_aborted_write_does_not() {
    let root = temp_dir("persist");
    let addr = spawn_page_server().await;
    {
        let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
        browser.open_tab(&format!("http://{addr}/")).await.unwrap();
        open_db(
            &mut browser,
            "persistdb",
            "open.result.createObjectStore('items', { keyPath: 'id' });",
        );
        eval(
            &mut browser,
            r#"
            globalThis.__committedDone = false;
            var tx = globalThis.__db.transaction('items', 'readwrite');
            tx.oncomplete = function () { globalThis.__committedDone = true; };
            tx.objectStore('items').put({ id: 1, v: 'committed' });
            'committed write queued';
            "#,
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__committedDone"),
            json!(true)
        );

        // This write is applied and then aborted from its own success
        // handler; because persistence is deferred to completion it must
        // never reach disk.
        eval(
            &mut browser,
            r#"
            globalThis.__persistAborted = false;
            var tx = globalThis.__db.transaction('items', 'readwrite');
            tx.onabort = function () { globalThis.__persistAborted = true; };
            var request = tx.objectStore('items').put({ id: 2, v: 'aborted' });
            request.onsuccess = function () { tx.abort(); };
            'aborted write queued';
            "#,
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__persistAborted"),
            json!(true)
        );
    }

    // A fresh browser (fresh runtime) reloads from disk.
    let mut browser = Browser::with_profile(config_with_data_dir(&root), "agent").unwrap();
    browser
        .open_tab(&format!("http://{addr}/reload"))
        .await
        .unwrap();
    eval(
        &mut browser,
        r#"
        var open = indexedDB.open('persistdb');
        open.onsuccess = function () { globalThis.__db = open.result; };
        'reopened';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "typeof globalThis.__db"),
        json!("object")
    );
    eval(
        &mut browser,
        r#"
        var store = globalThis.__db.transaction('items').objectStore('items');
        var committed = store.get(1);
        committed.onsuccess = function () { globalThis.__committed = committed.result && committed.result.v; };
        var aborted = store.get(2);
        aborted.onsuccess = function () { globalThis.__aborted = aborted.result === undefined ? 'missing' : aborted.result.v; };
        var all = store.getAll();
        all.onsuccess = function () { globalThis.__all = all.result; };
        'reload reads queued';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__committed"),
        json!("committed")
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__aborted"),
        json!("missing"),
        "the aborted write must not have been persisted"
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__all"),
        json!([{"id": 1.0, "v": "committed"}])
    );

    let _ = std::fs::remove_dir_all(root);
}
