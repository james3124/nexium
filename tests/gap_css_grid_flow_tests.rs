//! CSS Grid `grid-auto-flow` placement tests: column-major flow and
//! sparse (cursor never backs up) versus dense (restart at the origin)
//! packing.
//!
//! Fixtures use 100px tracks and 20px rows with no gaps, so grid
//! positions map directly onto `(x, y)` rect coordinates.

use std::collections::HashMap;
use std::sync::Arc;

use image::RgbaImage;
use nexium::Page;
use nexium::engine::css::{StyleResolver, Viewport, user_agent_stylesheet};
use nexium::engine::layout::{LayoutResult, Rect, layout_document};
use nexium::engine::text::FontSet;

fn layout(html: &str) -> LayoutResult {
    let page = Page::from_html(url::Url::parse("https://grid-flow.test/").unwrap(), html);
    let viewport = Viewport {
        width: 800.0,
        height: 600.0,
    };
    let resolver = StyleResolver::new(
        &page.document,
        user_agent_stylesheet(),
        &page.stylesheets,
        viewport,
    );
    let fonts = FontSet::embedded();
    let images: HashMap<String, Arc<RgbaImage>> = HashMap::new();
    layout_document(&page.document, &resolver, fonts, &images, None)
}

fn rect(result: &LayoutResult, html: &str, selector: &str) -> Rect {
    let page = Page::from_html(url::Url::parse("https://grid-flow.test/").unwrap(), html);
    let node = page.select(selector).unwrap().unwrap();
    result.node_rects.get(&node).copied().expect("node rect")
}

fn assert_rect(rect: Rect, x: f32, y: f32, width: f32, height: f32) {
    assert_eq!(
        (rect.x, rect.y, rect.width, rect.height),
        (x, y, width, height),
        "rect {rect:?}"
    );
}

/// Three-column fixture where `#pin` (definite column 3) and the
/// two-column-wide auto item `#wide` leave cell (row 0, column 1) empty
/// behind the placement cursor, then `#c` is placed.
fn row_hole_fixture(flow: &str) -> String {
    format!(
        "<style>body{{margin:0}}\
         #g{{display:grid;grid-template-columns:100px 100px 100px;\
         grid-auto-rows:20px;width:300px;grid-auto-flow:{flow}}}\
         #pin{{grid-column:3}}\
         #wide{{grid-column:span 2}}\
         </style>\
         <div id=g><div id=a></div><div id=pin></div><div id=wide></div><div id=c></div></div>"
    )
}

/// Transposed fixture: `#pin` (definite row 3) and the two-row-tall
/// auto item `#wide` leave cell (row 1, column 0) empty behind the
/// column-flow cursor, then `#c` is placed.
fn column_hole_fixture(flow: &str) -> String {
    format!(
        "<style>body{{margin:0}}\
         #g{{display:grid;grid-template-rows:20px 20px 20px;\
         grid-auto-columns:100px;width:300px;grid-auto-flow:{flow}}}\
         #pin{{grid-row:3}}\
         #wide{{grid-row:span 2}}\
         </style>\
         <div id=g><div id=a></div><div id=pin></div><div id=wide></div><div id=c></div></div>"
    )
}

#[test]
fn row_sparse_does_not_backfill_hole() {
    let html = row_hole_fixture("row");
    let result = layout(&html);
    assert_rect(rect(&result, &html, "#a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#pin"), 200.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#wide"), 0.0, 20.0, 200.0, 20.0);
    // Sparse: #c continues after #wide instead of backfilling the
    // hole at (100, 0).
    assert_rect(rect(&result, &html, "#c"), 200.0, 20.0, 100.0, 20.0);
}

#[test]
fn row_dense_backfills_hole() {
    let html = row_hole_fixture("row dense");
    let result = layout(&html);
    assert_rect(rect(&result, &html, "#a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#pin"), 200.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#wide"), 0.0, 20.0, 200.0, 20.0);
    // Dense: #c restarts at the origin and fills the hole at (100, 0).
    assert_rect(rect(&result, &html, "#c"), 100.0, 0.0, 100.0, 20.0);
}

#[test]
fn column_flow_fills_down_first_column() {
    let html = "<style>body{margin:0}\
        #g{display:grid;grid-template-rows:20px 20px;grid-auto-columns:100px;\
        width:400px;grid-auto-flow:column}</style>\
        <div id=g><div id=i0></div><div id=i1></div><div id=i2></div><div id=i3></div></div>";
    let result = layout(html);
    // (col 0, row 0), (col 0, row 1), (col 1, row 0), (col 1, row 1);
    // implicit columns take their 100px from `grid-auto-columns`.
    assert_rect(rect(&result, html, "#i0"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#i1"), 0.0, 20.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#i2"), 100.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#i3"), 100.0, 20.0, 100.0, 20.0);
}

#[test]
fn column_sparse_does_not_backfill_hole() {
    let html = column_hole_fixture("column");
    let result = layout(&html);
    assert_rect(rect(&result, &html, "#a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#pin"), 0.0, 40.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#wide"), 100.0, 0.0, 100.0, 40.0);
    // Sparse: #c continues after #wide instead of backfilling the
    // hole at (0, 20).
    assert_rect(rect(&result, &html, "#c"), 100.0, 40.0, 100.0, 20.0);
}

#[test]
fn column_dense_backfills_hole() {
    let html = column_hole_fixture("column dense");
    let result = layout(&html);
    assert_rect(rect(&result, &html, "#a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#pin"), 0.0, 40.0, 100.0, 20.0);
    assert_rect(rect(&result, &html, "#wide"), 100.0, 0.0, 100.0, 40.0);
    // Dense: #c restarts at the origin and fills the hole at (0, 20).
    assert_rect(rect(&result, &html, "#c"), 0.0, 20.0, 100.0, 20.0);
}

#[test]
fn column_flow_span_two_item_occupies_both_rows() {
    let html = "<style>body{margin:0}\
        #g{display:grid;grid-template-rows:20px 20px;grid-auto-columns:100px;\
        width:400px;grid-auto-flow:column}\
        #tall{grid-row:span 2}</style>\
        <div id=g><div id=tall></div><div id=a></div><div id=b></div><div id=c></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#tall"), 0.0, 0.0, 100.0, 40.0);
    assert_rect(rect(&result, html, "#a"), 100.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#b"), 100.0, 20.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#c"), 200.0, 0.0, 100.0, 20.0);
}

#[test]
fn column_flow_without_explicit_rows_uses_a_single_row() {
    // No `grid-template-rows`: the row extent falls back to one track
    // (mirroring row flow with no explicit columns), so items advance
    // across implicit columns sized by `grid-auto-columns`.
    let html = "<style>body{margin:0}\
        #g{display:grid;grid-auto-flow:column;grid-auto-columns:100px;\
        grid-auto-rows:20px;width:300px}</style>\
        <div id=g><div id=i0></div><div id=i1></div><div id=i2></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#i0"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#i1"), 100.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#i2"), 200.0, 0.0, 100.0, 20.0);
}

#[test]
fn explicit_placement_spans_and_negative_lines_regression() {
    let html = "<style>body{margin:0}\
        #g{display:grid;grid-template-columns:repeat(3,100px);\
        grid-auto-rows:20px;width:300px}\
        #neg{grid-column:-2/-1;grid-row:1}\
        #fixed{grid-column:2;grid-row:2}\
        #wide{grid-column:span 2}</style>\
        <div id=g><div id=neg></div><div id=fixed></div><div id=wide></div>\
        <div id=a></div><div id=b></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#neg"), 200.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#fixed"), 100.0, 20.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#wide"), 0.0, 0.0, 200.0, 20.0);
    assert_rect(rect(&result, html, "#a"), 0.0, 20.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#b"), 200.0, 20.0, 100.0, 20.0);

    // A definite-column item spanning two tracks keeps the existing
    // placement with following auto items wrapping to the next row.
    let html = "<style>body{margin:0}\
        #g{display:grid;grid-template-columns:repeat(3,100px);grid-auto-rows:20px}\
        #wide{grid-column:1/3}</style>\
        <div id=g><div id=wide></div><div id=one></div><div id=two></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#wide"), 0.0, 0.0, 200.0, 20.0);
    assert_rect(rect(&result, html, "#one"), 200.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#two"), 0.0, 20.0, 100.0, 20.0);
}

#[test]
fn empty_grid_with_column_flow_places_no_items() {
    let html = "<style>body{margin:0}\
        #g{display:grid;grid-template-columns:100px 100px;\
        grid-template-rows:20px 20px;width:200px;grid-auto-flow:column}</style>\
        <div id=g></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#g"), 0.0, 0.0, 200.0, 40.0);
}
