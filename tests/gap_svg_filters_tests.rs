//! Pixel-level tests for basic SVG `<filter>` and `<mask>` painting.
//! All SVGs use a 200x200 viewBox laid out at the page origin (body margin
//! 0), so user units map 1:1 to pixels offset by the `<svg>` layout rect
//! (asserted through `node_rect`), mirroring `gap_svg_paint_tests.rs`.

use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page, RenderOptions, RenderedPage};

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

async fn render(html: &str) -> (Page, RenderedPage) {
    let browser = Browser::new(Config::default());
    let page = browser
        .load_html("https://render.test/", html)
        .expect("page");
    let rendered = browser
        .render(
            &page,
            RenderOptions {
                viewport: Viewport {
                    width: 260.0,
                    height: 260.0,
                },
                ..RenderOptions::default()
            },
        )
        .await
        .expect("render");
    (page, rendered)
}

fn svg_origin(page: &Page, rendered: &RenderedPage) -> (u32, u32) {
    let node = page.select("svg").expect("svg selector").expect("svg");
    let rect = rendered.layout.node_rect(node).expect("svg rect");
    (rect.x as u32, rect.y as u32)
}

fn px(rendered: &RenderedPage, origin: (u32, u32), x: u32, y: u32) -> [u8; 4] {
    rendered.image.get_pixel(origin.0 + x, origin.1 + y).0
}

fn svg_page(inner: &str) -> String {
    format!(
        "<style>body{{margin:0;background:#fff}}</style>\
         <svg width=\"200\" height=\"200\" viewBox=\"0 0 200 200\">{inner}</svg>"
    )
}

fn assert_grey_ish(pixel: [u8; 4], lo: u8, hi: u8, what: &str) {
    let (r, g, b) = (
        i32::from(pixel[0]),
        i32::from(pixel[1]),
        i32::from(pixel[2]),
    );
    assert!(
        (r - g).abs() <= 12 && (g - b).abs() <= 12,
        "{what}: channels not grey-ish: {pixel:?}"
    );
    assert!(
        pixel[0] >= lo && pixel[0] <= hi,
        "{what}: grey value {} outside {lo}..={hi}: {pixel:?}",
        pixel[0]
    );
}

#[tokio::test]
async fn gaussian_blur_softens_hard_edge() {
    // Black rect (20,80,80,40), right edge at x=100. A sigma=6 blur leaves
    // the interior black and the far exterior white, but the edge midpoint
    // becomes a mid grey (semi-transparent black over the white page).
    let html = svg_page(
        "<defs><filter id=\"blur\"><feGaussianBlur stdDeviation=\"6\"/></filter></defs>\
         <rect x=\"20\" y=\"80\" width=\"80\" height=\"40\" fill=\"#000000\" \
         filter=\"url(#blur)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    let inside = px(&rendered, origin, 35, 100);
    assert!(
        inside[0] < 40 && inside[1] < 40 && inside[2] < 40,
        "blurred interior preserved: {inside:?}"
    );
    // Midpoint of the hard edge (x=100): roughly half coverage -> grey.
    assert_grey_ish(px(&rendered, origin, 100, 100), 60, 200, "edge midpoint");
    assert_grey_ish(px(&rendered, origin, 99, 100), 40, 200, "just inside edge");
    // Well outside the edge (but note the default filter region already
    // ends at x=108): essentially white again.
    let outside = px(&rendered, origin, 115, 100);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "far outside edge preserved: {outside:?}"
    );
}

#[tokio::test]
async fn color_matrix_saturate_zero_greys_red() {
    let html = svg_page(
        "<defs><filter id=\"grey\"><feColorMatrix type=\"saturate\" values=\"0\"/></filter></defs>\
         <rect x=\"20\" y=\"20\" width=\"60\" height=\"60\" fill=\"#ff0000\" \
         filter=\"url(#grey)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    // Luminance of pure red is 0.2125 -> grey ~54, channels equal.
    assert_grey_ish(
        px(&rendered, origin, 50, 50),
        35,
        80,
        "saturated-to-grey centre",
    );
}

#[tokio::test]
async fn color_matrix_type_swaps_channels() {
    // Matrix swapping R and B: red (255,0,0) -> blue (0,0,255).
    let html = svg_page(
        "<defs><filter id=\"swap\"><feColorMatrix type=\"matrix\" \
         values=\"0 0 1 0 0  0 1 0 0 0  1 0 0 0 0  0 0 0 1 0\"/></filter></defs>\
         <rect x=\"20\" y=\"20\" width=\"60\" height=\"60\" fill=\"#ff0000\" \
         filter=\"url(#swap)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 50, 50), BLUE, "red swapped to blue");
}

#[tokio::test]
async fn color_matrix_hue_rotate_turns_red_greenish() {
    let html = svg_page(
        "<defs><filter id=\"hue\"><feColorMatrix type=\"hueRotate\" values=\"120\"/></filter></defs>\
         <rect x=\"20\" y=\"20\" width=\"60\" height=\"60\" fill=\"#ff0000\" \
         filter=\"url(#hue)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    let pixel = px(&rendered, origin, 50, 50);
    assert!(
        pixel[1] > pixel[0] + 30 && pixel[1] > pixel[2] + 30 && pixel[1] > 70,
        "hue-rotated red should be green-dominant: {pixel:?}"
    );
}

#[tokio::test]
async fn flood_then_composite_out_leaves_outside_shape() {
    // Flood fills the (default) filter region blue; composite `out` with
    // SourceAlpha removes the part inside the shape. Centre is left white,
    // just outside the rect (but inside the region) stays blue.
    let html = svg_page(
        "<defs><filter id=\"fc\">\
         <feFlood flood-color=\"#0000ff\" result=\"flood\"/>\
         <feComposite in=\"flood\" in2=\"SourceAlpha\" operator=\"out\"/>\
         </filter></defs>\
         <rect x=\"60\" y=\"60\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
         filter=\"url(#fc)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 80, 80),
        WHITE,
        "inside shape: flood composited out"
    );
    assert_eq!(
        px(&rendered, origin, 58, 80),
        BLUE,
        "just outside shape, inside region: flood remains"
    );
    assert_eq!(
        px(&rendered, origin, 20, 20),
        WHITE,
        "outside filter region: no flood"
    );
}

#[tokio::test]
async fn fe_offset_moves_rect() {
    // Enlarged filter region so the shifted rect is not clipped away.
    // Inline style exercises the style-attribute reference path.
    let html = svg_page(
        "<defs><filter id=\"off\" x=\"-200%\" y=\"-200%\" width=\"500%\" height=\"500%\">\
         <feOffset dx=\"30\" dy=\"20\"/></filter></defs>\
         <rect x=\"20\" y=\"20\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
         style=\"filter:url(#off)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 70, 60),
        RED,
        "offset centre (40+30, 40+20)"
    );
    assert_eq!(
        px(&rendered, origin, 40, 40),
        WHITE,
        "original centre vacated (x=40 < 50)"
    );
}

#[tokio::test]
async fn fe_merge_paints_both_offset_copies() {
    let html = svg_page(
        "<defs><filter id=\"merge\" x=\"-100%\" y=\"-100%\" width=\"400%\" height=\"400%\">\
         <feOffset in=\"SourceGraphic\" dx=\"0\" dy=\"0\" result=\"a\"/>\
         <feOffset in=\"SourceGraphic\" dx=\"60\" dy=\"30\" result=\"b\"/>\
         <feMerge><feMergeNode in=\"a\"/><feMergeNode in=\"b\"/></feMerge>\
         </filter></defs>\
         <rect x=\"20\" y=\"20\" width=\"30\" height=\"30\" fill=\"#0000ff\" \
         filter=\"url(#merge)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 35, 35), BLUE, "first copy centre");
    assert_eq!(px(&rendered, origin, 95, 65), BLUE, "second copy centre");
    assert_eq!(
        px(&rendered, origin, 35, 100),
        WHITE,
        "neither copy covers this point"
    );
}

#[tokio::test]
async fn filter_region_clips_large_blur() {
    // Rect (80,80,40,40): default region is -10%..120% of the bbox, i.e.
    // x/y in [76,124). A sigma=15 blur would halo well past x=124, but the
    // region cuts it: x=122 is a blurred grey, x=135 stays white.
    let html = svg_page(
        "<defs><filter id=\"bigblur\"><feGaussianBlur stdDeviation=\"15\"/></filter></defs>\
         <rect x=\"80\" y=\"80\" width=\"40\" height=\"40\" fill=\"#000000\" \
         filter=\"url(#bigblur)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    // Centre is 20px from each edge (~1.3 sigma), so it is dark grey
    // rather than pure black, but well below mid-grey.
    let centre = px(&rendered, origin, 100, 100);
    assert!(
        centre[0] < 150 && centre[1] < 150 && centre[2] < 150,
        "centre dark after blur: {centre:?}"
    );
    let near = px(&rendered, origin, 122, 100);
    assert!(near[0] < 210, "inside region: blurred grey, got {near:?}");
    assert_eq!(
        px(&rendered, origin, 135, 100),
        WHITE,
        "outside default filter region: blur clipped away"
    );
}

#[tokio::test]
async fn mask_luminance_white_shows_black_hides() {
    // Mask content: white top half (mask value 1), black bottom half (0).
    let html = svg_page(
        "<defs><mask id=\"m1\" maskUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" \
         width=\"200\" height=\"200\">\
         <rect x=\"0\" y=\"0\" width=\"200\" height=\"100\" fill=\"#ffffff\"/>\
         <rect x=\"0\" y=\"100\" width=\"200\" height=\"100\" fill=\"#000000\"/>\
         </mask></defs>\
         <rect x=\"20\" y=\"20\" width=\"160\" height=\"160\" fill=\"#ff0000\" \
         mask=\"url(#m1)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 100, 50),
        RED,
        "white mask half opaque"
    );
    assert_eq!(
        px(&rendered, origin, 100, 150),
        WHITE,
        "black mask half hides the rect"
    );
}

#[tokio::test]
async fn mask_alpha_type_uses_alpha_not_luminance() {
    // Mask content is a solid red rect on the left half. As an *alpha*
    // mask it is fully opaque there (the rect paints saturated blue);
    // as a luminance mask red's luminance (~0.21) would wash it out.
    let html = svg_page(
        "<defs><mask id=\"ma\" mask-type=\"alpha\" maskUnits=\"userSpaceOnUse\" \
         x=\"0\" y=\"0\" width=\"200\" height=\"200\">\
         <rect x=\"0\" y=\"0\" width=\"100\" height=\"200\" fill=\"#ff0000\"/>\
         </mask></defs>\
         <rect x=\"20\" y=\"20\" width=\"160\" height=\"80\" fill=\"#0000ff\" \
         mask=\"url(#ma)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 50, 60),
        BLUE,
        "alpha mask: red content is fully opaque"
    );
    assert_eq!(
        px(&rendered, origin, 150, 60),
        WHITE,
        "no mask content on the right: hidden"
    );
}

#[tokio::test]
async fn mask_on_group_applies_to_children() {
    // Circle mask (default units/region) on a group: only the part of the
    // big blue rect inside the mask circle (centre 100,100 r=40) shows.
    let html = svg_page(
        "<defs><mask id=\"mg\"><circle cx=\"100\" cy=\"100\" r=\"40\" fill=\"#ffffff\"/></mask></defs>\
         <g mask=\"url(#mg)\"><rect x=\"40\" y=\"40\" width=\"120\" height=\"120\" \
         fill=\"#0000ff\"/></g>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 100, 100),
        BLUE,
        "mask centre shows rect"
    );
    assert_eq!(
        px(&rendered, origin, 50, 50),
        WHITE,
        "rect corner outside mask circle hidden"
    );
}

#[tokio::test]
async fn no_filter_or_mask_paints_normally() {
    // Regression guard: elements without filter/mask are untouched, and a
    // filter reference to a missing element leaves the element painted.
    let html = svg_page(
        "<rect x=\"20\" y=\"20\" width=\"40\" height=\"40\" fill=\"#ff0000\"/>\
         <rect x=\"100\" y=\"20\" width=\"40\" height=\"40\" fill=\"#0000ff\" \
         filter=\"url(#missing)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 40, 40), RED, "plain rect");
    assert_eq!(
        px(&rendered, origin, 120, 40),
        BLUE,
        "unresolved filter reference paints unfiltered"
    );
}
