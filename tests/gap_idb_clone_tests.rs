//! Structured-clone codec tests: IndexedDB value round-trips (including
//! persistence to disk and legacy plain-JSON files), the `structuredClone`
//! global, and Worker `postMessage` in both directions.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nexium::{Browser, Config, Page};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "nexium-idb-clone-{tag}-{}-{nanos}-{count}",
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

/// Minimal HTTP server returning the same small HTML document for every
/// path, so pages have a real origin to key IndexedDB storage against.
async fn spawn_page_server() -> SocketAddr {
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
                    b"<html><head><title>IDB CLONE</title></head><body><p id=out>ready</p></body></html>";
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

/// Poll a JS flag expression until it is true (bounded).
fn wait_true(browser: &mut Browser, expr: &str) {
    for _ in 0..100 {
        if eval(browser, expr) == json!(true) {
            return;
        }
    }
    panic!("timed out waiting for {expr}");
}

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

async fn browser_with_tab(root: &Path, addr: SocketAddr) -> Browser {
    let mut browser = Browser::with_profile(config_with_data_dir(root), "agent").unwrap();
    browser.open_tab(&format!("http://{addr}/")).await.unwrap();
    browser
}

fn open_clone_db(browser: &mut Browser) {
    eval(
        browser,
        r#"
        var open = indexedDB.open('clone-db', 1);
        open.onupgradeneeded = function () {
          var root = open.result;
          root.createObjectStore('kv');
          var byId = root.createObjectStore('byid', { keyPath: 'id' });
          byId.createIndex('byV', 'v');
          root.createObjectStore('auto', { keyPath: 'id', autoIncrement: true });
        };
        open.onsuccess = function () { globalThis.__db = open.result; };
        'open requested';
        "#,
    );
    assert_eq!(
        eval(browser, "typeof globalThis.__db"),
        json!("object"),
        "database was not opened"
    );
}

/// Queue a get for `key_js` (JS source for the key) in `store`, leaving the
/// result in `globalThis.__r`.
fn get_into(browser: &mut Browser, store: &str, key_js: &str) {
    eval(
        browser,
        &format!(
            r#"
            var request = globalThis.__db.transaction('{store}').objectStore('{store}').get({key_js});
            request.onsuccess = function () {{ globalThis.__r = request.result; }};
            'get queued';
            "#
        ),
    );
}

#[tokio::test]
async fn idb_clone_round_trip_and_persistence() {
    let root = temp_dir("roundtrip");
    let addr = spawn_page_server().await;
    {
        let mut browser = browser_with_tab(&root, addr).await;
        open_clone_db(&mut browser);

        // One transaction exercising every codec feature.
        eval(
            &mut browser,
            r#"
            globalThis.__done = false;
            var tx = globalThis.__db.transaction('kv', 'readwrite');
            tx.oncomplete = function () { globalThis.__done = true; };
            var s = tx.objectStore('kv');
            s.put({ u: undefined, n: null }, 'undef');
            s.put({ nan: NaN, inf: Infinity, ninf: -Infinity, nz: -0, pz: 0 }, 'nums');
            s.put({ big: 9007199254740993n, huge: 123456789012345678901234567890n }, 'big');
            s.put({ d: new Date(1700000000000) }, 'date');
            s.put({ r: /ab+c/gi }, 're');
            var keyObj = { id: 1 };
            var m = new Map();
            m.set(keyObj, 'objval');
            m.set('plain', 42);
            s.put({ m: m, keyObj: keyObj }, 'map');
            s.put({ s: new Set([1, 'two', { three: 3 }]) }, 'set');
            s.put({
              bytes: new Uint8Array([0, 1, 255, 128]),
              i16: new Int16Array([-300, 3000]),
              f64: new Float64Array([1.5, -2.5]),
              buf: new Uint8Array([9, 8]).buffer,
              dv: new DataView(new Uint8Array([3, 4]).buffer)
            }, 'bin');
            var cyc = { name: 'c' };
            cyc.self = cyc;
            cyc.list = [cyc];
            s.put(cyc, 'cyc');
            var shared = { v: 7 };
            s.put({ a: shared, b: shared }, 'shared');
            s.put({ e: new TypeError('boom') }, 'err');
            s.put({ blob: new Blob(['hello'], { type: 'text/plain' }) }, 'blob');
            'puts queued';
            "#,
        );
        wait_true(&mut browser, "globalThis.__done === true");

        get_into(&mut browser, "kv", "'undef'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.u === undefined"),
            json!(true)
        );
        assert_eq!(eval(&mut browser, "'u' in globalThis.__r"), json!(true));
        assert_eq!(eval(&mut browser, "globalThis.__r.n === null"), json!(true));

        get_into(&mut browser, "kv", "'nums'");
        assert_eq!(
            eval(&mut browser, "Number.isNaN(globalThis.__r.nan)"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.inf === Infinity"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.ninf === -Infinity"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "Object.is(globalThis.__r.nz, -0)"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "Object.is(globalThis.__r.pz, -0) === false"),
            json!(true)
        );

        get_into(&mut browser, "kv", "'big'");
        assert_eq!(
            eval(&mut browser, "typeof globalThis.__r.big"),
            json!("bigint")
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.big === 9007199254740993n"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "String(globalThis.__r.huge)"),
            json!("123456789012345678901234567890")
        );

        get_into(&mut browser, "kv", "'date'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.d instanceof Date"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.d.getTime()"),
            json!(1700000000000.0)
        );

        get_into(&mut browser, "kv", "'re'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.r instanceof RegExp"),
            json!(true)
        );
        assert_eq!(eval(&mut browser, "globalThis.__r.r.source"), json!("ab+c"));
        assert_eq!(
            eval(&mut browser, "globalThis.__r.r.global === true"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.r.ignoreCase === true"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.r.test('abbbc')"),
            json!(true)
        );

        get_into(&mut browser, "kv", "'map'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.m instanceof Map"),
            json!(true)
        );
        assert_eq!(eval(&mut browser, "globalThis.__r.m.size"), json!(2.0));
        assert_eq!(
            eval(&mut browser, "globalThis.__r.m.get(globalThis.__r.keyObj)"),
            json!("objval")
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.m.get('plain')"),
            json!(42.0)
        );

        get_into(&mut browser, "kv", "'set'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.s instanceof Set"),
            json!(true)
        );
        assert_eq!(eval(&mut browser, "globalThis.__r.s.size"), json!(3.0));
        assert_eq!(
            eval(
                &mut browser,
                "globalThis.__r.s.has(1) && globalThis.__r.s.has('two')"
            ),
            json!(true)
        );
        assert_eq!(
            eval(
                &mut browser,
                "(function () { var f = false; globalThis.__r.s.forEach(function (x) { if (x && x.three === 3) { f = true; } }); return f; })()"
            ),
            json!(true)
        );

        get_into(&mut browser, "kv", "'bin'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.bytes instanceof Uint8Array"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.bytes.join(',')"),
            json!("0,1,255,128")
        );
        assert_eq!(
            eval(
                &mut browser,
                "globalThis.__r.i16 instanceof Int16Array && globalThis.__r.i16[0] === -300 && globalThis.__r.i16[1] === 3000"
            ),
            json!(true)
        );
        assert_eq!(
            eval(
                &mut browser,
                "globalThis.__r.f64 instanceof Float64Array && globalThis.__r.f64[0] === 1.5 && globalThis.__r.f64[1] === -2.5"
            ),
            json!(true)
        );
        assert_eq!(
            eval(
                &mut browser,
                "globalThis.__r.buf instanceof ArrayBuffer && new Uint8Array(globalThis.__r.buf).join(',') === '9,8'"
            ),
            json!(true)
        );
        assert_eq!(
            eval(
                &mut browser,
                "globalThis.__r.dv instanceof DataView && globalThis.__r.dv.getUint8(0) === 3 && globalThis.__r.dv.getUint8(1) === 4"
            ),
            json!(true)
        );

        get_into(&mut browser, "kv", "'cyc'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.self === globalThis.__r"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.list[0] === globalThis.__r"),
            json!(true)
        );
        assert_eq!(eval(&mut browser, "globalThis.__r.name"), json!("c"));

        get_into(&mut browser, "kv", "'shared'");
        assert_eq!(
            eval(
                &mut browser,
                "globalThis.__r.a === globalThis.__r.b && globalThis.__r.a.v === 7"
            ),
            json!(true)
        );

        get_into(&mut browser, "kv", "'err'");
        assert_eq!(
            eval(&mut browser, "globalThis.__r.e instanceof Error"),
            json!(true)
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.e.name"),
            json!("TypeError")
        );
        assert_eq!(
            eval(&mut browser, "globalThis.__r.e.message"),
            json!("boom")
        );

        get_into(&mut browser, "kv", "'blob'");
        // Note: `instanceof Blob` throws in this engine even for a fresh
        // `new Blob` (its constructors have no `prototype`), so assert the
        // Blob shape instead: methods present, size/type/text round-trip.
        assert_eq!(
            eval(
                &mut browser,
                "typeof globalThis.__r.blob.text === 'function'"
            ),
            json!(true)
        );
        assert_eq!(eval(&mut browser, "globalThis.__r.blob.size"), json!(5.0));
        assert_eq!(
            eval(&mut browser, "globalThis.__r.blob.type"),
            json!("text/plain")
        );
        eval(
            &mut browser,
            "globalThis.__r.blob.text().then(function (t) { globalThis.__blobText = t; }); 'text queued';",
        );
        assert_eq!(eval(&mut browser, "globalThis.__blobText"), json!("hello"));

        // Key-path stores: tagged values unwrap for string/number/array keys.
        eval(
            &mut browser,
            r#"
            globalThis.__done = false;
            var tx = globalThis.__db.transaction('byid', 'readwrite');
            tx.oncomplete = function () { globalThis.__done = true; };
            var s = tx.objectStore('byid');
            s.put({ id: 'k-1', v: 'byid-val' });
            s.put({ id: 42, v: 'num-val' });
            s.put({ id: ['x', 2], v: 'arr-val' });
            'puts queued';
            "#,
        );
        wait_true(&mut browser, "globalThis.__done === true");
        get_into(&mut browser, "byid", "'k-1'");
        assert_eq!(eval(&mut browser, "globalThis.__r.v"), json!("byid-val"));
        get_into(&mut browser, "byid", "42");
        assert_eq!(eval(&mut browser, "globalThis.__r.v"), json!("num-val"));
        get_into(&mut browser, "byid", "['x', 2]");
        assert_eq!(eval(&mut browser, "globalThis.__r.v"), json!("arr-val"));
        // Secondary index over the key-pathed store.
        eval(
            &mut browser,
            r#"
            var request = globalThis.__db.transaction('byid').objectStore('byid').index('byV').get('byid-val');
            request.onsuccess = function () { globalThis.__r = request.result; };
            'index get queued';
            "#,
        );
        assert_eq!(eval(&mut browser, "globalThis.__r.id"), json!("k-1"));

        // autoIncrement with no usable key at the key path (undefined tag):
        // behaves as today — a generated numeric key.
        eval(
            &mut browser,
            r#"
            globalThis.__done = false;
            globalThis.__autoKeys = [];
            var tx = globalThis.__db.transaction('auto', 'readwrite');
            tx.oncomplete = function () { globalThis.__done = true; };
            var s = tx.objectStore('auto');
            var first = s.put({ id: undefined, v: 'auto1' });
            first.onsuccess = function () { globalThis.__autoKeys.push(first.result); };
            var second = s.put({ v: 'auto2' });
            second.onsuccess = function () { globalThis.__autoKeys.push(second.result); };
            'puts queued';
            "#,
        );
        wait_true(&mut browser, "globalThis.__done === true");
        assert_eq!(
            eval(&mut browser, "globalThis.__autoKeys.join(',')"),
            json!("1,2")
        );
        get_into(&mut browser, "auto", "1");
        assert_eq!(eval(&mut browser, "globalThis.__r.v"), json!("auto1"));
        assert_eq!(
            eval(
                &mut browser,
                "'id' in globalThis.__r && globalThis.__r.id === undefined"
            ),
            json!(true)
        );

        // Uncloneable values throw DataCloneError synchronously from put().
        eval(
            &mut browser,
            r#"
            globalThis.__errFn = '';
            globalThis.__errDom = '';
            globalThis.__errSym = '';
            var s = globalThis.__db.transaction('kv', 'readwrite').objectStore('kv');
            try { s.put({ fn: function () {} }, 'badfn'); globalThis.__errFn = 'no-throw'; }
            catch (e) { globalThis.__errFn = String(e && e.message || e); }
            try { s.put(document.body, 'badom'); globalThis.__errDom = 'no-throw'; }
            catch (e) { globalThis.__errDom = String(e && e.message || e); }
            try { s.put({ sym: Symbol('s') }, 'badsym'); globalThis.__errSym = 'no-throw'; }
            catch (e) { globalThis.__errSym = String(e && e.message || e); }
            'attempted';
            "#,
        );
        for name in ["__errFn", "__errDom", "__errSym"] {
            let message = eval(&mut browser, &format!("globalThis.{name}"));
            assert!(
                message.as_str().unwrap_or("").contains("DataCloneError"),
                "{name} should raise DataCloneError, got {message}"
            );
        }
    }

    // The persisted file uses format version 1 with clone tags.
    let index_dir = root.join("profiles/agent/storage/indexeddb");
    let files = idb_files(&index_dir);
    assert_eq!(files.len(), 1, "expected a single persisted database file");
    let raw = std::fs::read_to_string(&files[0]).unwrap();
    assert!(
        raw.contains("\"format_version\":1"),
        "missing format_version gate in {raw}"
    );
    assert!(raw.contains("$nexium_clone"), "missing clone tags in {raw}");

    // A fresh runtime reloads from disk: cycles/bigint/undefined survive.
    let mut browser = browser_with_tab(&root, addr).await;
    eval(
        &mut browser,
        r#"
        var open = indexedDB.open('clone-db');
        open.onsuccess = function () { globalThis.__db = open.result; };
        'reopened';
        "#,
    );
    get_into(&mut browser, "kv", "'cyc'");
    assert_eq!(
        eval(&mut browser, "globalThis.__r.self === globalThis.__r"),
        json!(true)
    );
    get_into(&mut browser, "kv", "'big'");
    assert_eq!(
        eval(&mut browser, "String(globalThis.__r.big)"),
        json!("9007199254740993")
    );
    get_into(&mut browser, "kv", "'undef'");
    assert_eq!(
        eval(
            &mut browser,
            "'u' in globalThis.__r && globalThis.__r.u === undefined"
        ),
        json!(true)
    );
    get_into(&mut browser, "kv", "'map'");
    assert_eq!(
        eval(&mut browser, "globalThis.__r.m.get(globalThis.__r.keyObj)"),
        json!("objval")
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn structured_clone_global_preserves_types_and_rejects_uncloneable() {
    let root = temp_dir("global");
    let addr = spawn_page_server().await;
    let mut browser = browser_with_tab(&root, addr).await;

    eval(
        &mut browser,
        r#"
        globalThis.__checks = [];
        function check(name, cond) {
          globalThis.__checks.push(name + ':' + (cond ? 'ok' : 'FAIL'));
        }
        var shared = { v: 7 };
        var cyc = { name: 'c' };
        cyc.self = cyc;
        cyc.list = [cyc];
        var keyObj = { id: 9 };
        var m = new Map();
        m.set(keyObj, 'ov');
        var orig = {
          u: undefined, n: null, nan: NaN, inf: Infinity, nz: -0,
          big: 9007199254740993n,
          d: new Date(1700000000000),
          re: /ab+c/gi,
          s: new Set([1, 2]),
          bytes: new Uint8Array([3, 1, 4]),
          m: m, keyObj: keyObj,
          a: shared, b: shared,
          cyc: cyc,
          e: new TypeError('boom')
        };
        var c = structuredClone(orig);
        check('undef', ('u' in c) && c.u === undefined && c.n === null);
        check('numbers', Number.isNaN(c.nan) && c.inf === Infinity && Object.is(c.nz, -0));
        check('bigint', typeof c.big === 'bigint' && c.big === 9007199254740993n);
        check('date', c.d instanceof Date && c.d.getTime() === 1700000000000);
        check('regexp', c.re instanceof RegExp && c.re.source === 'ab+c' && c.re.global);
        check('set', c.s instanceof Set && c.s.size === 2 && c.s.has(2));
        check('bytes', c.bytes instanceof Uint8Array && c.bytes.join(',') === '3,1,4');
        check('mapkey', c.m instanceof Map && c.m.get(c.keyObj) === 'ov');
        check('shared', c.a === c.b && c.a !== shared && c.a.v === 7);
        check('cycle', c.cyc.self === c.cyc && c.cyc.list[0] === c.cyc);
        check('error', c.e instanceof Error && c.e.name === 'TypeError' && c.e.message === 'boom');
        check('independent', c !== orig && c.d !== orig.d && c.m !== orig.m);
        check('primitives', structuredClone(undefined) === undefined && structuredClone(null) === null && structuredClone('x') === 'x');
        'checks done';
        "#,
    );
    assert_eq!(
        eval(&mut browser, "globalThis.__checks.join(',')"),
        json!(
            "undef:ok,numbers:ok,bigint:ok,date:ok,regexp:ok,set:ok,bytes:ok,mapkey:ok,shared:ok,cycle:ok,error:ok,independent:ok,primitives:ok"
        )
    );

    eval(
        &mut browser,
        r#"
        globalThis.__errFn = '';
        globalThis.__errSym = '';
        globalThis.__errDom = '';
        globalThis.__errNested = '';
        try { structuredClone(function () {}); globalThis.__errFn = 'no-throw'; }
        catch (e) { globalThis.__errFn = String(e && e.message || e); }
        try { structuredClone(Symbol('s')); globalThis.__errSym = 'no-throw'; }
        catch (e) { globalThis.__errSym = String(e && e.message || e); }
        try { structuredClone(document.body); globalThis.__errDom = 'no-throw'; }
        catch (e) { globalThis.__errDom = String(e && e.message || e); }
        try { structuredClone({ f: function () {} }); globalThis.__errNested = 'no-throw'; }
        catch (e) { globalThis.__errNested = String(e && e.message || e); }
        'attempted';
        "#,
    );
    for name in ["__errFn", "__errSym", "__errDom", "__errNested"] {
        let message = eval(&mut browser, &format!("globalThis.{name}"));
        assert!(
            message.as_str().unwrap_or("").contains("DataCloneError"),
            "{name} should raise DataCloneError, got {message}"
        );
    }

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn legacy_plain_json_db_still_reads_as_plain_objects() {
    let root = temp_dir("legacy");
    let addr = spawn_page_server().await;
    {
        let mut browser = browser_with_tab(&root, addr).await;
        eval(
            &mut browser,
            r#"
            var open = indexedDB.open('legacydb', 1);
            open.onupgradeneeded = function () { open.result.createObjectStore('items'); };
            open.onsuccess = function () { globalThis.__db = open.result; };
            'open requested';
            "#,
        );
        eval(
            &mut browser,
            r#"
            globalThis.__done = false;
            var tx = globalThis.__db.transaction('items', 'readwrite');
            tx.oncomplete = function () { globalThis.__done = true; };
            tx.objectStore('items').put({ text: 'seed' }, 'seed');
            'put queued';
            "#,
        );
        wait_true(&mut browser, "globalThis.__done === true");
    }

    // Rewrite the file in the pre-clone format: plain keys, no metadata,
    // no format_version. `k2` deliberately looks like a clone tag: as a
    // legacy plain object it must still decode as a plain object.
    let index_dir = root.join("profiles/agent/storage/indexeddb");
    let files = idb_files(&index_dir);
    assert_eq!(files.len(), 1, "expected a single persisted database file");
    let legacy = json!({
        "version": 1,
        "stores": {
            "items": {
                "k1": { "text": "old" },
                "k2": { "$nexium_clone": "undefined" },
                "k3": { "nested": { "v": 5 }, "arr": [1, 2] }
            }
        }
    });
    std::fs::write(&files[0], serde_json::to_vec(&legacy).unwrap()).unwrap();

    let mut browser = browser_with_tab(&root, addr).await;
    eval(
        &mut browser,
        r#"
        var open = indexedDB.open('legacydb');
        open.onsuccess = function () { globalThis.__db = open.result; };
        'reopened';
        "#,
    );
    get_into(&mut browser, "items", "'k1'");
    assert_eq!(eval(&mut browser, "globalThis.__r"), json!({"text": "old"}));
    get_into(&mut browser, "items", "'k2'");
    assert_eq!(eval(&mut browser, "typeof globalThis.__r"), json!("object"));
    assert_eq!(
        eval(&mut browser, "globalThis.__r['$nexium_clone']"),
        json!("undefined"),
        "legacy tag-shaped plain object must not be reinterpreted"
    );
    get_into(&mut browser, "items", "'k3'");
    assert_eq!(eval(&mut browser, "globalThis.__r.nested.v"), json!(5.0));
    assert_eq!(
        eval(&mut browser, "globalThis.__r.arr.join(',')"),
        json!("1,2")
    );

    let _ = std::fs::remove_dir_all(root);
}

fn attr(page: &Page, selector: &str, name: &str) -> Option<String> {
    let node = page.select(selector).expect("selector").expect("node");
    page.document.get_attribute(node, name).map(str::to_owned)
}

const CLONE_WORKER_PAGE: &str = r#"<!doctype html><body data-date="" data-map="" data-re="" data-cyclic="" data-cyclic-in="" data-undef="" data-big="" data-error=""><script>
  var worker = new Worker('/clone-worker.js');
  worker.onmessage = function (event) {
    var d = event.data;
    document.body.setAttribute('data-date', String(d.when instanceof Date && d.when.getTime() === 1700000000000));
    document.body.setAttribute('data-map', String(d.m instanceof Map && d.m.get('k') === 42 && d.m.size === 1));
    document.body.setAttribute('data-re', String(d.re instanceof RegExp && d.re.source === 'ab+c' && d.re.global));
    document.body.setAttribute('data-cyclic', String(d.self && d.self.self === d.self));
    document.body.setAttribute('data-cyclic-in', String(d.cyclicIn === true));
    document.body.setAttribute('data-undef', String(('u' in d) && d.u === undefined));
    document.body.setAttribute('data-big', String(typeof d.big === 'bigint' && String(d.big) === '9007199254740993'));
    clearInterval(timer);
  };
  worker.onerror = function (event) {
    document.body.setAttribute('data-error', event.message || 'error');
    clearInterval(timer);
  };
  var payload = { when: new Date(1700000000000), m: new Map([['k', 42]]), re: /ab+c/gi, u: undefined, big: 9007199254740993n };
  payload.self = payload;
  worker.postMessage(payload);
  var tries = 0;
  var timer = setInterval(function () { if (++tries > 200) clearInterval(timer); }, 10);
</script></body>"#;

const CLONE_WORKER: &str = r"
self.onmessage = function (event) {
  var d = event.data;
  postMessage({
    when: d.when,
    m: d.m,
    re: d.re,
    u: d.u,
    big: d.big,
    self: d,
    cyclicIn: d.self === d
  });
};
";

fn spawn_clone_worker_server() -> SocketAddr {
    use std::net::TcpListener;
    use std::thread;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        request.extend_from_slice(&chunk[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let text = String::from_utf8_lossy(&request);
            let raw_path = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let path = raw_path.split(['?', '#']).next().unwrap_or("/");
            let (status, reason, content_type, body) = match path {
                "/clone-page.html" => (200, "OK", "text/html", CLONE_WORKER_PAGE),
                "/clone-worker.js" => (200, "OK", "text/javascript", CLONE_WORKER),
                _ => (404, "Not Found", "text/plain", "missing"),
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_post_message_preserves_clone_types() {
    let addr = spawn_clone_worker_server();
    let page = Browser::new(Config::default())
        .open(&format!("http://{addr}/clone-page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(attr(&page, "body", "data-error").as_deref(), Some(""));
    // Worker -> main direction (echoed cloneable values).
    assert_eq!(attr(&page, "body", "data-date").as_deref(), Some("true"));
    assert_eq!(attr(&page, "body", "data-map").as_deref(), Some("true"));
    assert_eq!(attr(&page, "body", "data-re").as_deref(), Some("true"));
    assert_eq!(attr(&page, "body", "data-cyclic").as_deref(), Some("true"));
    assert_eq!(attr(&page, "body", "data-undef").as_deref(), Some("true"));
    assert_eq!(attr(&page, "body", "data-big").as_deref(), Some("true"));
    // Main -> worker direction (cycle intact inside the worker).
    assert_eq!(
        attr(&page, "body", "data-cyclic-in").as_deref(),
        Some("true")
    );
}
