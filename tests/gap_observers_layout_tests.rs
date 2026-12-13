//! Layout-backed observer geometry (scoping slice 6): `IntersectionObserver`
//! and `ResizeObserver` consume the document-space layout rects and scroll
//! offset published by `PageSession`, instead of only approximating geometry
//! from inline styles. Also covers the follow-ups: reactive getter-only
//! `window.scrollX/scrollY` globals and scroll-correct (viewport-relative)
//! `getBoundingClientRect`/`getClientRects`.
//!
//! Observers here are installed via `evaluate` *after* `PageSession::new`
//! has published the first layout (the channel preserves publish-before-
//! evaluate ordering). Observers installed by inline scripts during the
//! initial load still start from the inline-style fallback until the
//! Browser-side pre-script layout seeding follow-up lands; see the
//! slice report.

use nexium::engine::css::Viewport;
use nexium::{Browser, Config, PageSession};
use serde_json::json;

const VIEWPORT_WIDTH: f32 = 800.0;
const VIEWPORT_HEIGHT: f32 = 600.0;

fn session_for(html: &str) -> PageSession {
    // Align the JS viewport (`window.innerWidth`/`innerHeight`, from the
    // browser config) with the `PageSession` viewport so observer roots
    // and host layout use the same 800x600 box.
    let browser = Browser::new(Config {
        viewport_width: VIEWPORT_WIDTH as u32,
        viewport_height: VIEWPORT_HEIGHT as u32,
        ..Config::default()
    });
    let page = browser
        .load_html("https://js.test/", html)
        .expect("page loads");
    PageSession::new(
        page,
        Viewport {
            width: VIEWPORT_WIDTH,
            height: VIEWPORT_HEIGHT,
        },
    )
}

fn layout_rect(session: &PageSession, id: &str) -> (f32, f32, f32, f32) {
    let node = session
        .page()
        .document
        .get_element_by_id(id)
        .expect("element exists in document");
    let rect = session
        .layout()
        .node_rect(node)
        .expect("element has a layout rect");
    (rect.x, rect.y, rect.width, rect.height)
}

fn number(value: &serde_json::Value, field: &str) -> f64 {
    value[field]
        .as_f64()
        .unwrap_or_else(|| panic!("{field} is a number in {value}"))
}

fn assert_close(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 0.01,
        "{what}: actual {actual}, expected {expected}"
    );
}

/// Visible fraction of a document-space rect inside an 800x600 viewport
/// at the given scroll offset.
fn visible_ratio(y: f64, height: f64, scroll_y: f64) -> f64 {
    let top = (y - scroll_y).max(0.0);
    let bottom = (y + height - scroll_y).min(f64::from(VIEWPORT_HEIGHT));
    ((bottom - top).max(0.0) / height).clamp(0.0, 1.0)
}

const FLOW_PAGE: &str = r##"<style>body{margin:0;padding:0}</style>
<div id="first" style="width:200px;height:500px"></div>
<div id="second" style="width:200px;height:120px"></div>
<div style="height:900px"></div>"##;

#[test]
fn intersection_observer_uses_flow_positioned_layout_rect() {
    let mut session = session_for(FLOW_PAGE);
    let (_, doc_y, doc_width, doc_height) = layout_rect(&session, "second");
    assert!(
        doc_y > 100.0,
        "second block is flow-positioned below the first: y={doc_y}"
    );

    session
        .evaluate(
            r##"var ioResult = null;
var io = new IntersectionObserver(function (entries) {
  var entry = entries[0];
  ioResult = {
    isIntersecting: entry.isIntersecting,
    ratio: entry.intersectionRatio,
    x: entry.boundingClientRect.x,
    y: entry.boundingClientRect.y,
    width: entry.boundingClientRect.width,
    height: entry.boundingClientRect.height,
    rootHeight: entry.rootBounds.height
  };
});
io.observe(document.getElementById("second"));"##,
        )
        .expect("install observer");

    let result = session.evaluate("ioResult").expect("evaluate");
    assert_eq!(result["isIntersecting"], json!(true));
    assert_close(number(&result, "rootHeight"), 600.0, "root height");
    // Entry rect matches the laid-out box (scroll is still 0), not the
    // fallback approximation (y=0, default height).
    assert_close(number(&result, "y"), f64::from(doc_y), "bounding y");
    assert_close(
        number(&result, "width"),
        f64::from(doc_width),
        "bounding width",
    );
    assert_close(
        number(&result, "height"),
        f64::from(doc_height),
        "bounding height",
    );
    assert_close(
        number(&result, "ratio"),
        visible_ratio(f64::from(doc_y), f64::from(doc_height), 0.0),
        "intersection ratio",
    );
}

#[test]
fn intersection_observer_tracks_host_scroll_without_style_changes() {
    let html = r##"<style>body{margin:0;padding:0}</style>
<div style="height:500px"></div>
<div id="target" style="width:200px;height:100px"></div>
<div style="height:900px"></div>"##;
    let mut session = session_for(html);
    let (_, doc_y, _, doc_height) = layout_rect(&session, "target");

    session
        .evaluate(
            r##"var scrollHits = [];
var scrollIo = new IntersectionObserver(function (entries) {
  var entry = entries[0];
  scrollHits.push({
    isIntersecting: entry.isIntersecting,
    ratio: entry.intersectionRatio,
    y: entry.boundingClientRect.y,
    height: entry.boundingClientRect.height
  });
});
scrollIo.observe(document.getElementById("target"));"##,
        )
        .expect("install observer");

    let hits = session.evaluate("scrollHits").expect("evaluate");
    assert_eq!(hits.as_array().expect("hits array").len(), 1);
    assert_eq!(hits[0]["isIntersecting"], json!(true));
    assert_close(number(&hits[0], "y"), f64::from(doc_y), "initial y");
    assert_close(
        number(&hits[0], "ratio"),
        visible_ratio(f64::from(doc_y), f64::from(doc_height), 0.0),
        "initial ratio",
    );

    // Scroll the target fully out of the viewport. No script or style
    // changes are involved; the host scroll publish alone must move the
    // observer geometry.
    session.scroll_to(0.0, 700.0);
    assert_eq!(session.scroll(), (0.0, 700.0));
    let hits = session.evaluate("scrollHits").expect("evaluate");
    assert_eq!(hits.as_array().expect("hits array").len(), 2);
    assert_eq!(hits[1]["isIntersecting"], json!(false));
    assert_close(number(&hits[1], "ratio"), 0.0, "scrolled-out ratio");
    assert_close(
        number(&hits[1], "y"),
        f64::from(doc_y) - 700.0,
        "scrolled-out y is document y minus scroll",
    );
    assert_eq!(
        session.evaluate("window.scrollY").expect("evaluate"),
        json!(700.0)
    );
    assert_eq!(
        session.evaluate("window.pageYOffset").expect("evaluate"),
        json!(700.0)
    );

    // Scrolling back brings the target back into view.
    session.scroll_to(0.0, 0.0);
    let hits = session.evaluate("scrollHits").expect("evaluate");
    assert_eq!(hits.as_array().expect("hits array").len(), 3);
    assert_eq!(hits[2]["isIntersecting"], json!(true));
    assert_close(number(&hits[2], "y"), f64::from(doc_y), "scrolled-back y");
    assert_eq!(
        session.evaluate("window.scrollY").expect("evaluate"),
        json!(0.0)
    );
}

#[test]
fn resize_observer_fires_on_class_driven_size_change_after_relayout() {
    // All sizing comes from stylesheet rules; the element has no inline
    // width/height for the fallback approximation to read.
    let html = r##"<style>body{margin:0;padding:0}
#box{width:200px;height:100px}
#box.big{width:340px;height:160px}</style>
<div id="box"></div>"##;
    let mut session = session_for(html);

    session
        .evaluate(
            r##"var resizeSizes = [];
var boxEl = document.getElementById("box");
var resizeObserver = new ResizeObserver(function (entries) {
  for (var i = 0; i < entries.length; i++) {
    resizeSizes.push(entries[i].contentRect.width + "x" + entries[i].contentRect.height);
  }
});
resizeObserver.observe(boxEl);"##,
        )
        .expect("install observer");

    let sizes = session.evaluate("resizeSizes").expect("evaluate");
    assert_eq!(sizes, json!(["200x100"]));

    // Class change only: the new size reaches the observer via the host
    // relayout + republish that follows `evaluate`.
    session
        .evaluate("boxEl.className = 'big'")
        .expect("evaluate");
    let sizes = session.evaluate("resizeSizes").expect("evaluate");
    assert_eq!(sizes, json!(["200x100", "340x160"]));

    let (_, _, width, height) = layout_rect(&session, "box");
    assert_close(f64::from(width), 340.0, "relayout width");
    assert_close(f64::from(height), 160.0, "relayout height");
}

#[test]
fn get_bounding_client_rect_still_matches_published_layout() {
    let mut session = session_for(FLOW_PAGE);
    let (doc_x, doc_y, doc_width, doc_height) = layout_rect(&session, "second");

    let rect = session
        .evaluate("document.getElementById('second').getBoundingClientRect()")
        .expect("evaluate");
    assert_close(number(&rect, "x"), f64::from(doc_x), "rect x");
    assert_close(number(&rect, "y"), f64::from(doc_y), "rect y");
    assert_close(number(&rect, "width"), f64::from(doc_width), "rect width");
    assert_close(
        number(&rect, "height"),
        f64::from(doc_height),
        "rect height",
    );
    assert_close(number(&rect, "left"), f64::from(doc_x), "rect left");
    assert_close(number(&rect, "top"), f64::from(doc_y), "rect top");
    assert_close(
        number(&rect, "right"),
        f64::from(doc_x + doc_width),
        "rect right",
    );
    assert_close(
        number(&rect, "bottom"),
        f64::from(doc_y + doc_height),
        "rect bottom",
    );

    // After host scroll the client rect is viewport-relative: shifted by
    // -scroll, size (and the x-axis at scroll_x = 0) unchanged.
    session.scroll_to(0.0, 300.0);
    let rect = session
        .evaluate("document.getElementById('second').getBoundingClientRect()")
        .expect("evaluate after scroll");
    assert_close(number(&rect, "x"), f64::from(doc_x), "scrolled rect x");
    assert_close(
        number(&rect, "y"),
        f64::from(doc_y - 300.0),
        "scrolled rect y is doc y minus scroll",
    );
    assert_close(
        number(&rect, "top"),
        f64::from(doc_y - 300.0),
        "scrolled top",
    );
    assert_close(
        number(&rect, "left"),
        f64::from(doc_x),
        "scrolled rect left",
    );
    assert_close(
        number(&rect, "width"),
        f64::from(doc_width),
        "scrolled rect width unchanged",
    );
    assert_close(
        number(&rect, "height"),
        f64::from(doc_height),
        "scrolled rect height unchanged",
    );
    assert_close(
        number(&rect, "bottom"),
        f64::from(doc_y + doc_height - 300.0),
        "scrolled rect bottom",
    );
    assert_close(
        number(&rect, "right"),
        f64::from(doc_x + doc_width),
        "scrolled rect right unchanged",
    );

    let client_rects = session
        .evaluate("document.getElementById('second').getClientRects()")
        .expect("evaluate getClientRects after scroll");
    assert_close(
        number(&client_rects[0], "y"),
        f64::from(doc_y - 300.0),
        "getClientRects y after scroll",
    );
    assert_close(
        number(&client_rects[0], "height"),
        f64::from(doc_height),
        "getClientRects height after scroll",
    );

    // Back at scroll 0 the rect matches the published layout again.
    session.scroll_to(0.0, 0.0);
    let rect = session
        .evaluate("document.getElementById('second').getBoundingClientRect()")
        .expect("evaluate after scroll back");
    assert_close(
        number(&rect, "y"),
        f64::from(doc_y),
        "rect y after scroll back",
    );
    assert_close(
        number(&rect, "top"),
        f64::from(doc_y),
        "rect top after scroll back",
    );
}

#[test]
fn window_scroll_globals_are_reactive_getters() {
    let mut session = session_for(FLOW_PAGE);

    for (expression, expected) in [
        ("window.scrollX", 0.0),
        ("window.pageXOffset", 0.0),
        ("window.scrollY", 0.0),
        ("window.pageYOffset", 0.0),
    ] {
        assert_eq!(
            session
                .evaluate(expression)
                .expect("evaluate initial scroll"),
            json!(expected),
            "{expression} at scroll 0"
        );
    }

    session.scroll_to(0.0, 700.0);
    assert_eq!(session.scroll(), (0.0, 700.0));

    // Getters read host scroll state directly, on every evaluate.
    for (expression, expected) in [
        ("window.scrollX", 0.0),
        ("window.pageXOffset", 0.0),
        ("window.scrollY", 700.0),
        ("window.pageYOffset", 700.0),
        ("window.scrollY", 700.0),
    ] {
        assert_eq!(
            session.evaluate(expression).expect("evaluate scrolled"),
            json!(expected),
            "{expression} after scroll_to(0, 700) (repeated reads included)"
        );
    }

    // Getter-only: assignment attempts (caught in case the script runs
    // in strict mode, where they throw) never stick.
    let after_assignment = session
        .evaluate(
            "(function(){try{window.scrollY=123;}catch(e){}try{window.pageYOffset=5;}catch(e){}try{window.scrollX=9;}catch(e){}return [window.scrollY,window.pageYOffset,window.scrollX];})()",
        )
        .expect("evaluate assignment attempt");
    assert_eq!(after_assignment, json!([700.0, 700.0, 0.0]));
    assert_eq!(
        session
            .evaluate("window.scrollY")
            .expect("evaluate after assignment"),
        json!(700.0),
        "assignment does not stick across evaluates"
    );

    let descriptor = session
        .evaluate(
            "(function(){var d=Object.getOwnPropertyDescriptor(window,'scrollY');return [typeof d.get,typeof d.set,d.enumerable,d.configurable];})()",
        )
        .expect("evaluate descriptor");
    assert_eq!(descriptor, json!(["function", "undefined", true, true]));

    session.scroll_to(0.0, 0.0);
    assert_eq!(
        session
            .evaluate("window.scrollY")
            .expect("evaluate scroll back"),
        json!(0.0)
    );
}

#[test]
fn get_bounding_client_rect_fixed_does_not_drift_with_scroll() {
    let html = r##"<style>body{margin:0;padding:0}</style>
<div id="fixed" style="position:fixed;top:20px;left:30px;width:200px;height:100px"><div id="fixedchild" style="width:50px;height:40px"></div></div>
<div style="height:1500px"></div>"##;
    let mut session = session_for(html);
    let (fixed_x, fixed_y, fixed_width, fixed_height) = layout_rect(&session, "fixed");
    let (child_x, child_y, child_width, child_height) = layout_rect(&session, "fixedchild");

    session.scroll_to(0.0, 700.0);

    // Fixed boxes (and their descendants) are anchored to the viewport:
    // the published scroll-0 rect is already viewport-relative, so the
    // client rect does not shift with host scroll.
    let rect = session
        .evaluate("document.getElementById('fixed').getBoundingClientRect()")
        .expect("evaluate fixed rect after scroll");
    assert_close(
        number(&rect, "x"),
        f64::from(fixed_x),
        "fixed rect x after scroll",
    );
    assert_close(
        number(&rect, "y"),
        f64::from(fixed_y),
        "fixed rect y after scroll",
    );
    assert_close(
        number(&rect, "width"),
        f64::from(fixed_width),
        "fixed rect width after scroll",
    );
    assert_close(
        number(&rect, "height"),
        f64::from(fixed_height),
        "fixed rect height after scroll",
    );

    let rect = session
        .evaluate("document.getElementById('fixedchild').getBoundingClientRect()")
        .expect("evaluate fixed child rect after scroll");
    assert_close(
        number(&rect, "x"),
        f64::from(child_x),
        "fixed child rect x after scroll",
    );
    assert_close(
        number(&rect, "y"),
        f64::from(child_y),
        "fixed child rect y after scroll",
    );
    assert_close(
        number(&rect, "width"),
        f64::from(child_width),
        "fixed child rect width after scroll",
    );
    assert_close(
        number(&rect, "height"),
        f64::from(child_height),
        "fixed child rect height after scroll",
    );
}
