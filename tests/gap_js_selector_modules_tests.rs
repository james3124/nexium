//! Gap tests: `Element.matches()` / `Element.closest()` and import-map
//! `scopes` (including dynamically added import maps).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::thread;

use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page};

fn browser() -> Browser {
    Browser::new(Config::default())
}

fn session(page: Page) -> nexium::PageSession {
    nexium::PageSession::new(
        page,
        Viewport {
            width: 640.0,
            height: 480.0,
        },
    )
}

fn attr(page: &Page, selector: &str, name: &str) -> Option<String> {
    let node = page.select(selector).expect("selector").expect("node");
    page.document.get_attribute(node, name).map(str::to_owned)
}

/// A dependency served from a `data:` URL (no network needed), mirroring
/// the helper in `javascript_tests.rs`.
fn data_module(source: &str) -> String {
    let mut url = String::from("data:text/javascript,");
    for byte in source.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

const SELECTOR_HTML: &str = r#"<body>
  <div id="outer" class="wrap">
    <section id="mid" class="panel">
      <span id="leaf" class="item active">x</span><em id="sib">y</em>
    </section>
  </div>
</body>"#;

#[test]
fn matches_handles_tag_class_id_combinators_and_pseudo_classes() {
    let page = browser()
        .load_html("https://js.test/", SELECTOR_HTML)
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let mut session = session(page);
    let value = session
        .evaluate(
            r#"(function () {
  var leaf = document.getElementById('leaf');
  var sib = document.getElementById('sib');
  return {
    tag: leaf.matches('span'),
    wrongTag: leaf.matches('div'),
    className: leaf.matches('.item'),
    compound: leaf.matches('span.item.active'),
    id: leaf.matches('#leaf'),
    descendant: leaf.matches('.panel .item'),
    descendantChain: leaf.matches('div section span'),
    childCombinator: leaf.matches('section > span'),
    notChildCombinator: leaf.matches('div > span'),
    deepChild: leaf.matches('#outer > section > span.item'),
    firstChild: leaf.matches(':first-child'),
    nthChild: leaf.matches('span:nth-child(1)'),
    notLastChild: leaf.matches(':last-child'),
    root: document.documentElement.matches(':root'),
    adjacentSibling: sib.matches('span + em'),
    generalSibling: sib.matches('span ~ em'),
    wrongSiblingOrder: leaf.matches('em + span'),
    selectorList: leaf.matches('article, span.item'),
    attribute: leaf.matches('[class~="active"]')
  };
})()"#,
        )
        .unwrap();
    for (field, expected) in [
        ("tag", true),
        ("wrongTag", false),
        ("className", true),
        ("compound", true),
        ("id", true),
        ("descendant", true),
        ("descendantChain", true),
        ("childCombinator", true),
        ("notChildCombinator", false),
        ("deepChild", true),
        ("firstChild", true),
        ("nthChild", true),
        ("notLastChild", false),
        ("root", true),
        ("adjacentSibling", true),
        ("generalSibling", true),
        ("wrongSiblingOrder", false),
        ("selectorList", true),
        ("attribute", true),
    ] {
        assert_eq!(value[field].as_bool(), Some(expected), "{field}: {value}");
    }
}

#[test]
fn closest_walks_self_then_ancestors() {
    let page = browser()
        .load_html("https://js.test/", SELECTOR_HTML)
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let mut session = session(page);
    let value = session
        .evaluate(
            r#"(function () {
  var leaf = document.getElementById('leaf');
  function idOf(element) { return element ? element.id : null; }
  return {
    selfByTag: idOf(leaf.closest('span')),
    selfByClass: idOf(leaf.closest('.item')),
    parentPanel: idOf(leaf.closest('.panel')),
    grandparentWrap: idOf(leaf.closest('.wrap')),
    combinator: idOf(leaf.closest('div > section')),
    universal: idOf(leaf.closest('*')),
    missing: leaf.closest('.missing'),
    combinatorMissing: leaf.closest('div > span'),
    fromMid: idOf(document.getElementById('mid').closest('.wrap'))
  };
})()"#,
        )
        .unwrap();
    assert_eq!(value["selfByTag"].as_str(), Some("leaf"), "{value}");
    assert_eq!(value["selfByClass"].as_str(), Some("leaf"), "{value}");
    assert_eq!(value["parentPanel"].as_str(), Some("mid"), "{value}");
    assert_eq!(value["grandparentWrap"].as_str(), Some("outer"), "{value}");
    assert_eq!(value["combinator"].as_str(), Some("mid"), "{value}");
    assert_eq!(value["universal"].as_str(), Some("leaf"), "{value}");
    assert_eq!(value["missing"], serde_json::Value::Null, "{value}");
    assert_eq!(
        value["combinatorMissing"],
        serde_json::Value::Null,
        "{value}"
    );
    assert_eq!(value["fromMid"].as_str(), Some("outer"), "{value}");
}

#[test]
fn matches_and_closest_reject_invalid_selectors_like_query_selector_all() {
    let page = browser()
        .load_html("https://js.test/", SELECTOR_HTML)
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let mut session = session(page);
    let value = session
        .evaluate(
            r#"(function () {
  var leaf = document.getElementById('leaf');
  var text = leaf.firstChild;
  function attempt(fn) {
    try { fn(); return 'no-throw'; } catch (error) { return 'threw'; }
  }
  return {
    matches: attempt(function () { return leaf.matches('>>>'); }),
    closest: attempt(function () { return leaf.closest('>>>'); }),
    querySelectorAll: attempt(function () { return document.querySelectorAll('>>>'); }),
    querySelector: attempt(function () { return document.querySelector('>>>'); }),
    matchesBadAttribute: attempt(function () { return leaf.matches('[unclosed'); }),
    textMatchesInvalid: attempt(function () { return text.matches('>>>'); }),
    badReceiver: attempt(function () { return leaf.matches.call({}, 'span'); })
  };
})()"#,
        )
        .unwrap();
    for field in [
        "matches",
        "closest",
        "querySelectorAll",
        "querySelector",
        "matchesBadAttribute",
        "textMatchesInvalid",
        "badReceiver",
    ] {
        assert_eq!(value[field].as_str(), Some("threw"), "{field}: {value}");
    }
}

#[test]
fn matches_and_closest_handle_detached_and_non_element_receivers() {
    let page = browser()
        .load_html("https://js.test/", SELECTOR_HTML)
        .unwrap();
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    let mut session = session(page);
    let value = session
        .evaluate(
            r#"(function () {
  var leaf = document.getElementById('leaf');
  var text = leaf.firstChild;
  var detached = document.createElement('div');
  detached.className = 'detached';
  return {
    textMatchesTag: text.matches('span'),
    textMatchesParentSelector: text.matches('section'),
    textClosest: text.closest('section') ? text.closest('section').id : null,
    detachedMatchesTag: detached.matches('div'),
    detachedMatchesClass: detached.matches('.detached'),
    detachedClosestTag: detached.closest('div'),
    detachedClosestClass: detached.closest('.detached')
  };
})()"#,
        )
        .unwrap();
    // Non-element and detached receivers are never in the document-wide
    // `select_all` result, so `matches` is false for them. `closest`
    // still walks ancestors for an in-document text node, but a detached
    // subtree has no ancestors in that result and yields null.
    assert_eq!(value["textMatchesTag"].as_bool(), Some(false), "{value}");
    assert_eq!(
        value["textMatchesParentSelector"].as_bool(),
        Some(false),
        "{value}"
    );
    assert_eq!(value["textClosest"].as_str(), Some("mid"), "{value}");
    assert_eq!(
        value["detachedMatchesTag"].as_bool(),
        Some(false),
        "{value}"
    );
    assert_eq!(
        value["detachedMatchesClass"].as_bool(),
        Some(false),
        "{value}"
    );
    assert_eq!(
        value["detachedClosestTag"],
        serde_json::Value::Null,
        "{value}"
    );
    assert_eq!(
        value["detachedClosestClass"],
        serde_json::Value::Null,
        "{value}"
    );
}

#[test]
fn import_map_scopes_prefer_longest_scope_then_top_level_imports() {
    let top = data_module("export const value = 'top';");
    let scoped = data_module("export const value = 'scoped';");
    let deep = data_module("export const value = 'deep';");
    let importmap = format!(
        r#"{{"imports":{{"shared":"{top}"}},
"scopes":{{"/app/":{{"shared":"{scoped}"}},"/app/deep/":{{"shared":"{deep}"}}}}}}"#
    );
    let load = |url: &str| {
        let html = format!(
            r#"<p id="out"></p><script type="importmap">{importmap}</script>
<script type="module">
  import {{ value }} from "shared";
  document.getElementById("out").textContent = value;
</script>"#
        );
        browser().load_html(url, &html).unwrap()
    };

    let inside = load("https://js.test/app/page.html");
    let node = inside.select("#out").unwrap().unwrap();
    assert_eq!(inside.document.text_content(node), "scoped");
    assert!(
        inside.script_errors.is_empty(),
        "{:?}",
        inside.script_errors
    );

    let deep_page = load("https://js.test/app/deep/page.html");
    let node = deep_page.select("#out").unwrap().unwrap();
    assert_eq!(deep_page.document.text_content(node), "deep");
    assert!(
        deep_page.script_errors.is_empty(),
        "{:?}",
        deep_page.script_errors
    );

    let outside = load("https://js.test/other/page.html");
    let node = outside.select("#out").unwrap().unwrap();
    assert_eq!(outside.document.text_content(node), "top");
    assert!(
        outside.script_errors.is_empty(),
        "{:?}",
        outside.script_errors
    );
}

#[test]
fn import_map_scopes_are_only_visible_inside_the_scope() {
    let only = data_module("export const value = 'only-inside';");
    let importmap = format!(r#"{{"scopes":{{"/app/":{{"scoped-only":"{only}"}}}}}}"#);

    // The inline module itself lives under /app/, so the scoped-only
    // bare specifier resolves there.
    let inside = browser()
        .load_html(
            "https://js.test/app/page.html",
            &format!(
                r#"<p id="out"></p><script type="importmap">{importmap}</script>
<script type="module">
  import {{ value }} from "scoped-only";
  document.getElementById("out").textContent = value;
</script>"#
            ),
        )
        .unwrap();
    let node = inside.select("#out").unwrap().unwrap();
    assert_eq!(inside.document.text_content(node), "only-inside");
    assert!(
        inside.script_errors.is_empty(),
        "{:?}",
        inside.script_errors
    );

    // Outside the scope the same specifier has no mapping (there is no
    // top-level entry either), so the dynamic import rejects.
    let outside = browser()
        .load_html(
            "https://js.test/other/page.html",
            &format!(
                r#"<p id="out"></p><script type="importmap">{importmap}</script>
<script>
  import("scoped-only").then(
    function (module) {{ document.getElementById("out").textContent = "resolved:" + module.value; }},
    function () {{ document.getElementById("out").textContent = "rejected"; }}
  );
</script>"#
            ),
        )
        .unwrap();
    let node = outside.select("#out").unwrap().unwrap();
    assert_eq!(outside.document.text_content(node), "rejected");
    assert!(
        outside.script_errors.is_empty(),
        "{:?}",
        outside.script_errors
    );
}

#[test]
fn import_map_scope_supports_trailing_slash_prefix_mappings() {
    // Prefix targets are spliced like top-level ones: importing
    // `pkg/2` appends `2` to the target URL, here turning the exported
    // literal `4` into `42`.
    let prefix = data_module("export const value = 4");
    let importmap = format!(r#"{{"scopes":{{"/app/":{{"pkg/":"{prefix}"}}}}}}"#);
    let page = browser()
        .load_html(
            "https://js.test/app/page.html",
            &format!(
                r#"<p id="out"></p><script type="importmap">{importmap}</script>
<script type="module">
  import {{ value }} from "pkg/2";
  document.getElementById("out").textContent = String(value);
</script>"#
            ),
        )
        .unwrap();
    let node = page.select("#out").unwrap().unwrap();
    assert_eq!(page.document.text_content(node), "42");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

#[test]
fn dynamically_added_import_map_takes_effect_for_subsequent_imports() {
    let dynamic = data_module("export const value = 42;");
    let static_dep = data_module("export const value = 'static-after-dynamic';");
    let page = browser()
        .load_html(
            "https://js.test/",
            &format!(
                r#"<p id="out"></p><p id="status"></p><script>
  var map = document.createElement("script");
  map.setAttribute("type", "importmap");
  map.textContent = '{{"imports":{{"dyn":"{dynamic}","dyn-static":"{static_dep}"}}}}';
  document.body.appendChild(map);
  import("dyn").then(
    function (module) {{ document.getElementById("out").textContent = String(module.value); }},
    function () {{ document.getElementById("out").textContent = "rejected"; }}
  );
</script>
<script type="module">
  import {{ value }} from "dyn-static";
  document.getElementById("status").textContent = value;
</script>"#
            ),
        )
        .unwrap();
    let out = page.select("#out").unwrap().unwrap();
    assert_eq!(page.document.text_content(out), "42");
    let status = page.select("#status").unwrap().unwrap();
    assert_eq!(page.document.text_content(status), "static-after-dynamic");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
}

fn spawn_scoped_module_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = Vec::new();
            let mut chunk = [0u8; 8192];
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
            let path = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (content_type, body) = scoped_module_response(path);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    addr
}

fn scoped_module_response(path: &str) -> (&'static str, String) {
    match path {
        "/app/page.html" => (
            "text/html",
            r#"<!doctype html><body><p id="out"></p>
<script type="importmap">
{"imports":{"shared":"/top/shared.js"},
 "scopes":{"/app/":{"shared":"/app/shared.js","only-app":"/app/only.js","lib/":"./vendor/"}}}
</script>
<script type="module">
import { value as shared } from 'shared';
import { innerValue } from '/app/inner.js';
import { outerValue, onlyVisibility } from '/outside/inner.js';
import { only } from 'only-app';
import { util } from 'lib/util.js';
var out = document.getElementById('out');
out.setAttribute('data-shared', shared);
out.setAttribute('data-inner', innerValue);
out.setAttribute('data-outer', outerValue);
out.setAttribute('data-only-visibility', onlyVisibility);
out.setAttribute('data-only', only);
out.setAttribute('data-util', util);
</script>
</body>"#
            .to_owned(),
        ),
        "/top/shared.js" => (
            "text/javascript",
            "export const value = 'top';".to_owned(),
        ),
        "/app/shared.js" => (
            "text/javascript",
            "export const value = 'app-scoped';".to_owned(),
        ),
        "/app/only.js" => (
            "text/javascript",
            "export const only = 'only-value';".to_owned(),
        ),
        "/app/inner.js" => (
            "text/javascript",
            "import { value } from 'shared'; export const innerValue = value;".to_owned(),
        ),
        "/outside/inner.js" => (
            "text/javascript",
            "import { value } from 'shared'; \
             export const outerValue = value; \
             export const onlyVisibility = await import('only-app').then(() => 'visible', () => 'hidden');"
                .to_owned(),
        ),
        "/app/vendor/util.js" => (
            "text/javascript",
            "export const util = 'util-value';".to_owned(),
        ),
        _ => ("text/plain", "missing".to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_map_scopes_apply_per_referrer_with_relative_prefix_targets() {
    let addr = spawn_scoped_module_server();
    let page = browser()
        .open(&format!("http://{addr}/app/page.html"))
        .await
        .expect("page");
    assert!(page.script_errors.is_empty(), "{:?}", page.script_errors);
    // The inline module (referrer under /app/) sees the scoped mapping.
    assert_eq!(
        attr(&page, "#out", "data-shared").as_deref(),
        Some("app-scoped")
    );
    // A module under /app/ also resolves through the scope...
    assert_eq!(
        attr(&page, "#out", "data-inner").as_deref(),
        Some("app-scoped")
    );
    // ...while a module outside /app/ falls back to top-level `imports`.
    assert_eq!(attr(&page, "#out", "data-outer").as_deref(), Some("top"));
    // Scoped-only specifiers are invisible outside the scope.
    assert_eq!(
        attr(&page, "#out", "data-only-visibility").as_deref(),
        Some("hidden")
    );
    assert_eq!(
        attr(&page, "#out", "data-only").as_deref(),
        Some("only-value")
    );
    // Trailing-slash scope mapping with a target (`./vendor/`) resolved
    // against the import-map base URL (the page URL).
    assert_eq!(
        attr(&page, "#out", "data-util").as_deref(),
        Some("util-value")
    );
}
