//! Per-document History API: `pushState`/`replaceState`, traversal with
//! `popstate`, reactive `location.hash`/`href` with `hashchange`, and
//! relative resolution against the live URL after same-document navigations.
//!
//! Semantics asserted here (implemented in `webapi.rs`):
//! * `pushState`/`replaceState` never fire `popstate`; they fire
//!   `hashchange` synchronously iff the fragment changed on an otherwise
//!   identical (same-document) URL.
//! * Traversal (`back`/`forward`/`go`) clamps to the stack, is a silent
//!   no-op when the index does not change, and dispatches `popstate`
//!   (then `hashchange` for fragment-only crossings) synchronously during
//!   the history call.
//! * `location.hash` assignment pushes a same-document entry preserving
//!   the current state and fires `hashchange` with `oldURL`/`newURL`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn browser() -> Browser {
    Browser::new(Config::default())
}

fn body_attribute(page: &Page, name: &str) -> Option<String> {
    let body = page.select("body").unwrap().unwrap();
    page.document.get_attribute(body, name).map(str::to_owned)
}

#[test]
fn push_state_updates_length_state_and_location() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  document.body.setAttribute("data-initial-len", String(history.length));
  document.body.setAttribute("data-initial-state", String(history.state));
  history.pushState({ page: 1 }, "", "/one");
  history.pushState({ page: 2, nested: { tags: ["a", "b"] } }, "", "/two?x=1#frag");
  document.body.setAttribute("data-len", String(history.length));
  document.body.setAttribute("data-state", JSON.stringify(history.state));
  document.body.setAttribute("data-path", location.pathname);
  document.body.setAttribute("data-href", location.href);
  document.body.setAttribute("data-hash", location.hash);
  document.body.setAttribute("data-search", location.search);
  document.body.setAttribute("data-protocol", location.protocol);
  document.body.setAttribute("data-hostname", location.hostname);
  document.body.setAttribute("data-origin", location.origin);
  document.body.setAttribute("data-docurl", document.URL);
</script></body>"#,
        )
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(
        body_attribute(&page, "data-initial-len").as_deref(),
        Some("1")
    );
    assert_eq!(
        body_attribute(&page, "data-initial-state").as_deref(),
        Some("null")
    );
    assert_eq!(body_attribute(&page, "data-len").as_deref(), Some("3"));
    // Note: state round-trips through JSON (`js_to_json`/`json_to_js`), so
    // object keys come back in sorted order; content is deep-equal.
    assert_eq!(
        body_attribute(&page, "data-state").as_deref(),
        Some(r#"{"nested":{"tags":["a","b"]},"page":2}"#)
    );
    assert_eq!(body_attribute(&page, "data-path").as_deref(), Some("/two"));
    assert_eq!(
        body_attribute(&page, "data-href").as_deref(),
        Some("https://js.test/two?x=1#frag")
    );
    assert_eq!(body_attribute(&page, "data-hash").as_deref(), Some("#frag"));
    assert_eq!(
        body_attribute(&page, "data-search").as_deref(),
        Some("?x=1")
    );
    assert_eq!(
        body_attribute(&page, "data-protocol").as_deref(),
        Some("https:")
    );
    assert_eq!(
        body_attribute(&page, "data-hostname").as_deref(),
        Some("js.test")
    );
    assert_eq!(
        body_attribute(&page, "data-origin").as_deref(),
        Some("https://js.test")
    );
    // document.URL reads the same live base URL as location.href.
    assert_eq!(
        body_attribute(&page, "data-docurl").as_deref(),
        Some("https://js.test/two?x=1#frag")
    );

    // The stack persists in the live session (snapshot/restore of the
    // running runtime), not just during the initial script run.
    let mut session = nexium::PageSession::new(
        page,
        Viewport {
            width: 640.0,
            height: 480.0,
        },
    );
    let value = session.evaluate("history.state.nested.tags[1]").unwrap();
    assert_eq!(value.as_str(), Some("b"));
    let value = session.evaluate("history.length").unwrap();
    assert_eq!(value.as_f64(), Some(3.0));
}

#[test]
fn back_forward_and_go_dispatch_popstate_and_clamp() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  var events = [];
  window.addEventListener("popstate", function (e) {
    events.push("pop:" + JSON.stringify(e.state) + ":" + location.pathname + location.hash + ":" + String(e.target === document));
    document.body.setAttribute("data-events", events.join("|"));
  });
  history.pushState({ n: 1 }, "", "/one");
  history.pushState({ n: 2 }, "", "/two#top");
</script></body>"#,
        )
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let mut session = nexium::PageSession::new(
        page,
        Viewport {
            width: 640.0,
            height: 480.0,
        },
    );

    session.evaluate("history.back()").unwrap();
    assert_eq!(
        session.evaluate("location.pathname").unwrap().as_str(),
        Some("/one")
    );
    assert_eq!(
        session
            .evaluate("JSON.stringify(history.state)")
            .unwrap()
            .as_str(),
        Some(r#"{"n":1}"#)
    );
    assert_eq!(
        session
            .evaluate("document.body.getAttribute('data-events')")
            .unwrap()
            .as_str(),
        Some(r#"pop:{"n":1}:/one:true"#)
    );

    session.evaluate("history.forward()").unwrap();
    assert_eq!(
        session.evaluate("location.pathname").unwrap().as_str(),
        Some("/two")
    );
    assert_eq!(
        session.evaluate("location.hash").unwrap().as_str(),
        Some("#top")
    );
    assert_eq!(
        session
            .evaluate("document.body.getAttribute('data-events')")
            .unwrap()
            .as_str(),
        Some(r#"pop:{"n":1}:/one:true|pop:{"n":2}:/two#top:true"#)
    );

    // go(-5) clamps to the bottom entry and fires one popstate there.
    session.evaluate("history.go(-5)").unwrap();
    assert_eq!(
        session.evaluate("location.pathname").unwrap().as_str(),
        Some("/")
    );
    assert_eq!(
        session
            .evaluate("JSON.stringify(history.state)")
            .unwrap()
            .as_str(),
        Some("null")
    );
    let at_bottom = session
        .evaluate("document.body.getAttribute('data-events')")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        at_bottom,
        r#"pop:{"n":1}:/one:true|pop:{"n":2}:/two#top:true|pop:null:/:true"#
    );

    // At the bottom, further back()/go(-5) cannot move the index: silent
    // no-ops with no additional popstate.
    session.evaluate("history.back()").unwrap();
    session.evaluate("history.go(-5)").unwrap();
    session.evaluate("history.go(0)").unwrap();
    assert_eq!(
        session
            .evaluate("document.body.getAttribute('data-events')")
            .unwrap()
            .as_str(),
        Some(at_bottom.as_str())
    );
    assert_eq!(
        session.evaluate("location.pathname").unwrap().as_str(),
        Some("/")
    );
}

#[test]
fn push_state_mid_stack_truncates_forward_entries() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  var pops = [];
  window.addEventListener("popstate", function () { pops.push(location.pathname); });
  history.pushState({ n: 1 }, "", "/one");
  history.pushState({ n: 2 }, "", "/two");
  history.back();
  history.pushState({ n: 3 }, "", "/three");
  document.body.setAttribute("data-len", String(history.length));
  document.body.setAttribute("data-state", JSON.stringify(history.state));
  history.forward();
  document.body.setAttribute("data-after-forward", location.pathname);
  document.body.setAttribute("data-pops", pops.join(","));
  history.back();
  document.body.setAttribute("data-back1", location.pathname + ":" + JSON.stringify(history.state));
  history.back();
  document.body.setAttribute("data-back2", location.pathname + ":" + JSON.stringify(history.state));
  history.forward();
  history.forward();
  document.body.setAttribute("data-top", location.pathname + ":" + String(history.length));
</script></body>"#,
        )
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(body_attribute(&page, "data-len").as_deref(), Some("3"));
    assert_eq!(
        body_attribute(&page, "data-state").as_deref(),
        Some(r#"{"n":3}"#)
    );
    // forward() at the top after truncation is a no-op: still on /three,
    // and the only popstate so far is the explicit back() to /one.
    assert_eq!(
        body_attribute(&page, "data-after-forward").as_deref(),
        Some("/three")
    );
    assert_eq!(body_attribute(&page, "data-pops").as_deref(), Some("/one"));
    assert_eq!(
        body_attribute(&page, "data-back1").as_deref(),
        Some(r#"/one:{"n":1}"#)
    );
    assert_eq!(
        body_attribute(&page, "data-back2").as_deref(),
        Some("/:null")
    );
    assert_eq!(
        body_attribute(&page, "data-top").as_deref(),
        Some("/three:3")
    );
}

#[test]
fn location_hash_assignment_fires_hashchange_and_traversal_fires_both() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  var log = [];
  window.addEventListener("hashchange", function (e) { log.push("hash:" + e.oldURL + "->" + e.newURL); });
  window.addEventListener("popstate", function (e) { log.push("pop:" + JSON.stringify(e.state) + ":" + location.pathname + location.hash); });
  history.pushState({ n: 1 }, "", "/page#a");
  location.hash = "b";
  location.hash = '#c';
  document.body.setAttribute("data-log1", log.join("|"));
  document.body.setAttribute("data-len", String(history.length));
  document.body.setAttribute("data-state", JSON.stringify(history.state));
  document.body.setAttribute("data-hash", location.hash);
  history.back();
  document.body.setAttribute("data-log2", log.join("|"));
  document.body.setAttribute("data-hash2", location.hash);
  document.body.setAttribute("data-state2", JSON.stringify(history.state));
  history.back();
  document.body.setAttribute("data-log3", log.join("|"));
  document.body.setAttribute("data-path3", location.pathname + location.hash);
  location.hash = "";
  document.body.setAttribute("data-hash4", location.hash);
  document.body.setAttribute("data-href4", location.href);
  document.body.setAttribute("data-log4", log.join("|"));
  document.body.setAttribute("data-len4", String(history.length));
</script></body>"#,
        )
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    // pushState changed path AND fragment, so no hashchange for it; the
    // two fragment-only hash assignments each fired one, synchronously.
    assert_eq!(
        body_attribute(&page, "data-log1").as_deref(),
        Some(
            "hash:https://js.test/page#a->https://js.test/page#b|\
             hash:https://js.test/page#b->https://js.test/page#c"
        )
    );
    assert_eq!(body_attribute(&page, "data-len").as_deref(), Some("4"));
    // Hash navigation preserves the current entry state.
    assert_eq!(
        body_attribute(&page, "data-state").as_deref(),
        Some(r#"{"n":1}"#)
    );
    assert_eq!(body_attribute(&page, "data-hash").as_deref(), Some("#c"));
    // Traversal across a fragment change: popstate first, then hashchange.
    assert_eq!(
        body_attribute(&page, "data-log2").as_deref(),
        Some(
            "hash:https://js.test/page#a->https://js.test/page#b|\
             hash:https://js.test/page#b->https://js.test/page#c|\
             pop:{\"n\":1}:/page#b|\
             hash:https://js.test/page#c->https://js.test/page#b"
        )
    );
    assert_eq!(body_attribute(&page, "data-hash2").as_deref(), Some("#b"));
    assert_eq!(
        body_attribute(&page, "data-state2").as_deref(),
        Some(r#"{"n":1}"#)
    );
    assert_eq!(
        body_attribute(&page, "data-log3").as_deref(),
        Some(
            "hash:https://js.test/page#a->https://js.test/page#b|\
             hash:https://js.test/page#b->https://js.test/page#c|\
             pop:{\"n\":1}:/page#b|\
             hash:https://js.test/page#c->https://js.test/page#b|\
             pop:{\"n\":1}:/page#a|\
             hash:https://js.test/page#b->https://js.test/page#a"
        )
    );
    assert_eq!(
        body_attribute(&page, "data-path3").as_deref(),
        Some("/page#a")
    );
    // Clearing the hash is a fragment-only navigation from /page#a: it
    // truncates the two forward entries and pushes /page (length 4 -> 3).
    assert_eq!(body_attribute(&page, "data-hash4").as_deref(), Some(""));
    assert_eq!(
        body_attribute(&page, "data-href4").as_deref(),
        Some("https://js.test/page")
    );
    assert_eq!(body_attribute(&page, "data-len4").as_deref(), Some("3"));
    let log4 = body_attribute(&page, "data-log4").unwrap();
    assert!(
        log4.ends_with("hash:https://js.test/page#a->https://js.test/page"),
        "{log4}"
    );
}

#[test]
fn push_and_replace_state_fire_hashchange_only_for_fragment_only_changes() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  var log = [];
  window.addEventListener("hashchange", function (e) { log.push(e.oldURL + "->" + e.newURL); });
  history.pushState({ n: 1 }, "", '#section');
  history.pushState({ n: 2 }, "", "/other#section2");
  history.replaceState({ n: 3 }, "", '#only');
  document.body.setAttribute("data-log", log.join("|"));
  document.body.setAttribute("data-len", String(history.length));
  document.body.setAttribute("data-state", JSON.stringify(history.state));
  document.body.setAttribute("data-href", location.href);
</script></body>"#,
        )
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    // Fragment-only pushState ("" -> #section) and fragment-only
    // replaceState (#section2 -> #only) fire hashchange; the pushState
    // that also changed the path (#section -> /other#section2) does not.
    assert_eq!(
        body_attribute(&page, "data-log").as_deref(),
        Some(
            "https://js.test/->https://js.test/#section|\
             https://js.test/other#section2->https://js.test/other#only"
        )
    );
    assert_eq!(body_attribute(&page, "data-len").as_deref(), Some("3"));
    assert_eq!(
        body_attribute(&page, "data-state").as_deref(),
        Some(r#"{"n":3}"#)
    );
    assert_eq!(
        body_attribute(&page, "data-href").as_deref(),
        Some("https://js.test/other#only")
    );
}

#[test]
fn cross_origin_push_state_and_replace_state_throw_security_error() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  var out = [];
  try { history.pushState({}, "", "https://evil.test/x"); out.push("push:no-throw"); }
  catch (e) { out.push("push:" + String(e)); }
  try { history.replaceState({}, "", "http://js.test/x"); out.push("replace:no-throw"); }
  catch (e) { out.push("replace:" + String(e)); }
  try { history.pushState({}, "", "https://js.test:8443/x"); out.push("port:no-throw"); }
  catch (e) { out.push("port:" + String(e)); }
  document.body.setAttribute("data-out", out.join("|"));
  document.body.setAttribute("data-len", String(history.length));
  document.body.setAttribute("data-href", location.href);
</script></body>"#,
        )
        .unwrap();
    let out = body_attribute(&page, "data-out").unwrap();
    assert_eq!(out.matches("SecurityError").count(), 3, "{out}");
    assert!(out.starts_with("push:"), "{out}");
    assert!(out.contains("|replace:"), "{out}");
    assert!(out.contains("|port:"), "{out}");
    // Failed calls leave the stack and URL untouched.
    assert_eq!(body_attribute(&page, "data-len").as_deref(), Some("1"));
    assert_eq!(
        body_attribute(&page, "data-href").as_deref(),
        Some("https://js.test/")
    );
}

#[test]
fn onpopstate_onhashchange_and_href_assign_replace_setters() {
    let page = browser()
        .load_html(
            "https://js.test/",
            r#"<body><script>
  var seen = [];
  window.onpopstate = function (e) { seen.push("prop-pop:" + JSON.stringify(e.state)); };
  window.onhashchange = function () { seen.push("prop-hash:" + location.hash); };
  history.pushState({ x: 9 }, "", "/p9");
  history.back();
  history.forward();
  location.href = '#via-href';
  document.body.setAttribute("data-seen", seen.join("|"));
  document.body.setAttribute("data-len", String(history.length));
  document.body.setAttribute("data-hash", location.hash);
  document.body.setAttribute("data-state", JSON.stringify(history.state));
  location.assign('#assigned');
  document.body.setAttribute("data-hash2", location.hash);
  document.body.setAttribute("data-len2", String(history.length));
  location.replace('#replaced');
  document.body.setAttribute("data-hash3", location.hash);
  document.body.setAttribute("data-len3", String(history.length));
  document.body.setAttribute("data-seen2", seen.join("|"));
</script></body>"#,
        )
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    assert_eq!(
        body_attribute(&page, "data-seen").as_deref(),
        Some(r#"prop-pop:null|prop-pop:{"x":9}|prop-hash:#via-href"#)
    );
    assert_eq!(body_attribute(&page, "data-len").as_deref(), Some("3"));
    assert_eq!(
        body_attribute(&page, "data-hash").as_deref(),
        Some("#via-href")
    );
    // href (fragment-only) navigation preserved the entry state.
    assert_eq!(
        body_attribute(&page, "data-state").as_deref(),
        Some(r#"{"x":9}"#)
    );
    assert_eq!(
        body_attribute(&page, "data-hash2").as_deref(),
        Some("#assigned")
    );
    assert_eq!(body_attribute(&page, "data-len2").as_deref(), Some("4"));
    assert_eq!(
        body_attribute(&page, "data-hash3").as_deref(),
        Some("#replaced")
    );
    // replace() rewrites the current entry instead of pushing.
    assert_eq!(body_attribute(&page, "data-len3").as_deref(), Some("4"));
    assert_eq!(
        body_attribute(&page, "data-seen2").as_deref(),
        Some(
            r#"prop-pop:null|prop-pop:{"x":9}|prop-hash:#via-href|prop-hash:#assigned|prop-hash:#replaced"#
        )
    );
}

async fn spawn_recording_server() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&paths);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                recorded.lock().unwrap().push(path.clone());
                let (status, content_type, body) = match path.as_str() {
                    "/start/" => (
                        "200 OK",
                        "text/html",
                        "<html><body><script>\n\
                         history.pushState({ n: 1 }, \"\", \"/deep/nested/page\");\n\
                         fetch(\"data.txt\").then(function (r) { return r.text(); }).then(function (t) {\n\
                         \x20 document.body.setAttribute(\"data-fetch\", t);\n\
                         \x20 document.body.setAttribute(\"data-path\", location.pathname);\n\
                         });\n\
                         </script></body></html>",
                    ),
                    "/deep/nested/data.txt" => ("200 OK", "text/plain", "nested-data"),
                    "/start/data.txt" => ("200 OK", "text/plain", "start-data"),
                    _ => ("404 Not Found", "text/plain", "missing"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, paths)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relative_fetch_after_push_state_resolves_against_new_base() {
    let (addr, paths) = spawn_recording_server().await;
    let page = browser()
        .open(&format!("http://{addr}/start/"))
        .await
        .unwrap();
    assert_eq!(
        body_attribute(&page, "data-fetch").as_deref(),
        Some("nested-data")
    );
    assert_eq!(
        body_attribute(&page, "data-path").as_deref(),
        Some("/deep/nested/page")
    );
    let recorded = paths.lock().unwrap().clone();
    assert!(
        recorded.iter().any(|path| path == "/deep/nested/data.txt"),
        "{recorded:?}"
    );
    assert!(
        !recorded.iter().any(|path| path == "/start/data.txt"),
        "{recorded:?}"
    );
}
