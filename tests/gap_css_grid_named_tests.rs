//! CSS Grid named lines and named areas tests: bracket line names in
//! track templates, placement by name / area, `grid-template-areas`
//! validation, and `grid-area` (by name and by line).
//!
//! Fixtures use 100px columns and 20px rows with no gaps, so grid
//! positions map directly onto `(x, y)` rect coordinates.

use std::collections::HashMap;
use std::sync::Arc;

use image::RgbaImage;
use nexium::Page;
use nexium::engine::css::{StyleResolver, Viewport, user_agent_stylesheet};
use nexium::engine::layout::{LayoutResult, Rect, layout_document};
use nexium::engine::text::FontSet;

fn layout(html: &str) -> LayoutResult {
    let page = Page::from_html(url::Url::parse("https://grid-named.test/").unwrap(), html);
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
    let page = Page::from_html(url::Url::parse("https://grid-named.test/").unwrap(), html);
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

#[test]
fn named_lines_place_item_between_first_and_last() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:[first] 100px [mid] 100px [last] 100px;\
        grid-template-rows:20px}\
        #a{grid-column:first/last;grid-row:1}\
        #b{grid-column:mid/last;grid-row:1}</style>\
        <div id=g><div id=a></div><div id=b></div></div>";
    let result = layout(html);
    // `first` is line 1, `last` is line 3: two tracks wide.
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 200.0, 20.0);
    assert_rect(rect(&result, html, "#b"), 100.0, 0.0, 100.0, 20.0);
}

#[test]
fn multiple_names_on_one_line_and_span_from_named_line() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:[first alias] 100px [mid] 100px [last] 100px;\
        grid-template-rows:[top] 20px [bottom] 20px}\
        #a{grid-column:alias/last;grid-row:1}\
        #b{grid-column:mid/span 2;grid-row:1}\
        #c{grid-row:top/bottom;grid-column:1}</style>\
        <div id=g><div id=a></div><div id=b></div><div id=c></div></div>";
    let result = layout(html);
    // `alias` shares line 1 with `first`.
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 200.0, 20.0);
    // Definite named start plus a plain span end.
    assert_rect(rect(&result, html, "#b"), 100.0, 0.0, 200.0, 20.0);
    // Named row lines.
    assert_rect(rect(&result, html, "#c"), 0.0, 0.0, 100.0, 40.0);
}

#[test]
fn named_row_longhands() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:200px;\
        grid-template-columns:100px 100px;\
        grid-template-rows:[top] 20px [midrow] 20px [bottom] 20px}\
        #a{grid-row-start:top;grid-row-end:bottom;grid-column:1}\
        #b{grid-row:midrow/bottom;grid-column:2}</style>\
        <div id=g><div id=a></div><div id=b></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 100.0, 40.0);
    assert_rect(rect(&result, html, "#b"), 100.0, 20.0, 100.0, 20.0);
}

#[test]
fn negative_and_counted_named_lines() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:[first] 100px [mid] 100px [first] 100px [last];\
        grid-auto-rows:20px}\
        #firstone{grid-column:first/mid;grid-row:1}\
        #second{grid-column:2 first/last;grid-row:2}\
        #neg{grid-column:-first/last;grid-row:3}\
        #negint{grid-column:-1 first/last;grid-row:4}</style>\
        <div id=g><div id=firstone></div><div id=second></div><div id=neg></div>\
        <div id=negint></div></div>";
    let result = layout(html);
    // First `first` (line 1) to `mid` (line 2).
    assert_rect(rect(&result, html, "#firstone"), 0.0, 0.0, 100.0, 20.0);
    // Second `first` (line 3) to `last` (line 4).
    assert_rect(rect(&result, html, "#second"), 200.0, 20.0, 100.0, 20.0);
    // `-first` counts the name from the end: also line 3.
    assert_rect(rect(&result, html, "#neg"), 200.0, 40.0, 100.0, 20.0);
    // `-1 first` is the spec spelling of the same thing.
    assert_rect(rect(&result, html, "#negint"), 200.0, 60.0, 100.0, 20.0);
}

#[test]
fn unknown_named_line_falls_back_to_auto() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:[first] 100px [mid] 100px [last] 100px;\
        grid-auto-rows:20px}\
        #a{grid-column:nosuch/last;grid-row:1}\
        #b{grid-column:mid/nosuch;grid-row:1}\
        #c{grid-column:nope;grid-row:2}</style>\
        <div id=g><div id=a></div><div id=b></div><div id=c></div></div>";
    let result = layout(html);
    // Unknown start: auto-placed in the first free cell of row 1.
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 100.0, 20.0);
    // Known start, unknown end: definite column, span 1.
    assert_rect(rect(&result, html, "#b"), 100.0, 0.0, 100.0, 20.0);
    // Unknown column with a definite row: locked to row 2, first free column.
    assert_rect(rect(&result, html, "#c"), 0.0, 20.0, 100.0, 20.0);
}

#[test]
fn template_areas_matrix_places_items() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:100px 100px 100px;\
        grid-template-rows:20px 20px 20px;\
        grid-template-areas:\"header header header\" \"nav main main\" \"nav footer footer\"}\
        #header{grid-area:header}\
        #nav{grid-area:nav}\
        #main{grid-area:main}\
        #footer{grid-area:footer}</style>\
        <div id=g><div id=header></div><div id=nav></div><div id=main></div>\
        <div id=footer></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#header"), 0.0, 0.0, 300.0, 20.0);
    assert_rect(rect(&result, html, "#nav"), 0.0, 20.0, 100.0, 40.0);
    assert_rect(rect(&result, html, "#main"), 100.0, 20.0, 200.0, 20.0);
    assert_rect(rect(&result, html, "#footer"), 100.0, 40.0, 200.0, 20.0);
}

#[test]
fn grid_area_by_lines_and_implicit_area_lines() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:100px 100px 100px;\
        grid-template-rows:20px 20px 20px;\
        grid-template-areas:\"header header header\" \"nav main main\" \"nav footer footer\"}\
        #cell{grid-area:2/2/3/3}\
        #navbox{grid-row:nav-start/nav-end;grid-column:nav-start/nav-end}\
        #mainbox{grid-row:main-start/main-end;grid-column:main-start/main-end}\
        #mixed{grid-area:footer-start/footer-start/main-end/main-end}</style>\
        <div id=g><div id=cell></div><div id=navbox></div><div id=mainbox></div>\
        <div id=mixed></div></div>";
    let result = layout(html);
    // grid-area: row-start / col-start / row-end / col-end, all numeric.
    assert_rect(rect(&result, html, "#cell"), 100.0, 20.0, 100.0, 20.0);
    // Implicit `<area>-start` / `<area>-end` lines from the areas.
    assert_rect(rect(&result, html, "#navbox"), 0.0, 20.0, 100.0, 40.0);
    assert_rect(rect(&result, html, "#mainbox"), 100.0, 20.0, 200.0, 20.0);
    // grid-area with named values: row-start/col-start = footer-start
    // (row line index 2, col line index 1), row-end = main-end's row
    // end (also line index 2), col-end = main-end's column end (line
    // index 3). An end line at or before the start keeps span 1.
    assert_rect(rect(&result, html, "#mixed"), 100.0, 40.0, 200.0, 20.0);
}

#[test]
fn template_areas_create_implicit_tracks() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:200px;grid-auto-columns:100px;grid-auto-rows:20px;\
        grid-template-areas:\"left right\" \"left bottom\"}\
        #a{grid-area:left}\
        #b{grid-area:right}\
        #c{grid-area:bottom}</style>\
        <div id=g><div id=a></div><div id=b></div><div id=c></div></div>";
    let result = layout(html);
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 100.0, 40.0);
    assert_rect(rect(&result, html, "#b"), 100.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#c"), 100.0, 20.0, 100.0, 20.0);
}

#[test]
fn invalid_ragged_areas_are_ignored() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:200px;\
        grid-template-columns:100px 100px;grid-auto-rows:20px;\
        grid-template-areas:\"a a\" \"b\"}\
        #a{grid-area:a}\
        #b{grid-area:b}</style>\
        <div id=g><div id=a></div><div id=b></div></div>";
    let result = layout(html);
    // Declaration invalid: items fall back to auto placement.
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#b"), 100.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#g"), 0.0, 0.0, 200.0, 20.0);
}

#[test]
fn invalid_non_rectangular_areas_are_ignored() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:200px;\
        grid-template-columns:100px 100px;grid-auto-rows:20px;\
        grid-template-areas:\"a b\" \"b b\"}\
        #a{grid-area:a}\
        #b{grid-area:b}</style>\
        <div id=g><div id=a></div><div id=b></div></div>";
    let result = layout(html);
    // `b` is L-shaped, so the whole declaration is invalid.
    assert_rect(rect(&result, html, "#a"), 0.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#b"), 100.0, 0.0, 100.0, 20.0);
}

#[test]
fn span_named_lines() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:[first] 100px [a] 100px [b] 100px [last];\
        grid-auto-rows:20px}\
        #fwd{grid-column:first/span 1 b;grid-row:1}\
        #back{grid-column:span 1 b/last;grid-row:2}</style>\
        <div id=g><div id=fwd></div><div id=back></div></div>";
    let result = layout(html);
    // End at the first `b` line after `first`: two tracks.
    assert_rect(rect(&result, html, "#fwd"), 0.0, 0.0, 200.0, 20.0);
    // Start at the first `b` line before `last`: one track.
    assert_rect(rect(&result, html, "#back"), 200.0, 20.0, 100.0, 20.0);
}

#[test]
fn repeat_with_named_lines() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:200px;\
        grid-template-columns:repeat(2,[rep] 100px) [tail];\
        grid-auto-rows:20px}\
        #a{grid-column:2 rep/tail;grid-row:1}\
        #b{grid-column:rep/tail;grid-row:2}</style>\
        <div id=g><div id=a></div><div id=b></div></div>";
    let result = layout(html);
    // The second repetition's `rep` line is line 2.
    assert_rect(rect(&result, html, "#a"), 100.0, 0.0, 100.0, 20.0);
    assert_rect(rect(&result, html, "#b"), 0.0, 20.0, 200.0, 20.0);
}

#[test]
fn unnamed_grid_regression() {
    let html = "<style>body{margin:0}\
        #g{display:grid;width:300px;\
        grid-template-columns:repeat(3,100px);grid-auto-rows:20px}\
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
}
