//! Pixel-level tests for the SVG painting slice: full affine transforms
//! (rotate/matrix/skew), `<rect rx/ry>`, `<use>`, `<image>`, and basic
//! `<clipPath>` clipping. All SVGs use a 200x200 viewBox laid out at the
//! page origin (body margin 0), so user units map 1:1 to pixels offset by
//! the `<svg>` layout rect (asserted through `node_rect`).

use std::io::Cursor;

use base64::Engine as _;
use image::{ImageFormat, Rgba, RgbaImage};
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page, RenderOptions, RenderedPage};

const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);
const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);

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

fn px(rendered: &RenderedPage, origin: (u32, u32), x: u32, y: u32) -> Rgba<u8> {
    *rendered.image.get_pixel(origin.0 + x, origin.1 + y)
}

fn svg_page(inner: &str) -> String {
    format!(
        "<style>body{{margin:0;background:#fff}}</style>\
         <svg width=\"200\" height=\"200\" viewBox=\"0 0 200 200\">{inner}</svg>"
    )
}

fn is_red(pixel: Rgba<u8>) -> bool {
    pixel.0[0] > 150 && pixel.0[1] < 100 && pixel.0[2] < 100
}

#[tokio::test]
async fn rotate45_moves_rect_to_diagonal_quadrant() {
    // Rect centre (100,40) rotated 45deg about (100,100) lands near
    // (142,58); the unrotated centre must be left blank.
    let html = svg_page(
        "<rect x=\"80\" y=\"20\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
         transform=\"rotate(45 100 100)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 142, 58), RED, "rotated centre");
    assert_ne!(px(&rendered, origin, 100, 40), RED, "unrotated centre");
    assert_eq!(px(&rendered, origin, 100, 40), WHITE, "unrotated centre");
}

#[tokio::test]
async fn matrix_matches_rotate_for_square() {
    // rotate(45 100 100) == matrix(cos45, sin45, -sin45, cos45, 100, 100-100*sqrt2)
    let rotated = svg_page(
        "<rect x=\"70\" y=\"70\" width=\"60\" height=\"60\" fill=\"#ff0000\" \
         transform=\"rotate(45 100 100)\"/>",
    );
    let matrixed = svg_page(
        "<rect x=\"70\" y=\"70\" width=\"60\" height=\"60\" fill=\"#ff0000\" \
         transform=\"matrix(0.70710678 0.70710678 -0.70710678 0.70710678 100 -41.421356)\"/>",
    );
    let (page_a, rendered_a) = render(&rotated).await;
    let origin_a = svg_origin(&page_a, &rendered_a);
    let (page_b, rendered_b) = render(&matrixed).await;
    let origin_b = svg_origin(&page_b, &rendered_b);

    // The rotated square is a diamond with cardinal points ~42px out.
    for (x, y) in [(100u32, 100u32), (135, 100), (100, 135)] {
        assert_eq!(
            px(&rendered_a, origin_a, x, y),
            RED,
            "rotate inside {x},{y}"
        );
        assert_eq!(
            px(&rendered_b, origin_b, x, y),
            RED,
            "matrix inside {x},{y}"
        );
    }
    for (x, y) in [(145u32, 100u32), (100, 145), (70, 70)] {
        assert_eq!(
            px(&rendered_a, origin_a, x, y),
            WHITE,
            "rotate outside {x},{y}"
        );
        assert_eq!(
            px(&rendered_b, origin_b, x, y),
            WHITE,
            "matrix outside {x},{y}"
        );
    }
    // Broad agreement across the square region (edge pixels may differ by
    // rounding of the matrix constants, so allow a small mismatch budget).
    let mut compared = 0u32;
    let mut mismatched = 0u32;
    for y in (50..150).step_by(3) {
        for x in (50..150).step_by(3) {
            compared += 1;
            if px(&rendered_a, origin_a, x, y) != px(&rendered_b, origin_b, x, y) {
                mismatched += 1;
            }
        }
    }
    assert!(
        mismatched * 20 <= compared,
        "rotate/matrix mismatch {mismatched}/{compared}"
    );
}

#[tokio::test]
async fn skewx_shears_rect() {
    // skewX(45): x' = x + y. The rect (20,80,40,40) centre (40,100) moves
    // to (140,100); its old centre is vacated.
    let html = svg_page(
        "<rect x=\"20\" y=\"80\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
         transform=\"skewX(45)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 138, 100), RED, "sheared centre");
    assert_eq!(px(&rendered, origin, 110, 82), RED, "sheared top area");
    assert_eq!(
        px(&rendered, origin, 40, 100),
        WHITE,
        "unskewed centre vacated"
    );
}

#[tokio::test]
async fn skewy_shears_rect_downwards() {
    // skewY(45): y' = y + x. Rect (80,20,40,40) centre (100,40) -> (100,140).
    let html = svg_page(
        "<rect x=\"80\" y=\"20\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
         transform=\"skewY(45)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 100, 138), RED, "sheared centre");
    assert_eq!(
        px(&rendered, origin, 100, 40),
        WHITE,
        "unskewed centre vacated"
    );
}

#[tokio::test]
async fn rect_rx_ry_rounds_corners() {
    // rx given alone: ry defaults to rx. Corner (22,22) is outside the
    // corner circle centred (50,50) r=30; centre and mid-edge are painted.
    // Second rect: ry given alone on a wide rect, rx defaults to ry=25
    // (clamped to height/2=20).
    let html = svg_page(
        "<rect x=\"20\" y=\"20\" width=\"80\" height=\"80\" rx=\"30\" fill=\"#ff0000\"/>\
         <rect x=\"120\" y=\"130\" width=\"60\" height=\"40\" ry=\"25\" fill=\"#ff0000\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 60, 60), RED, "centre painted");
    assert_eq!(px(&rendered, origin, 22, 50), RED, "mid edge painted");
    assert_eq!(px(&rendered, origin, 22, 22), WHITE, "rounded corner empty");
    assert_eq!(px(&rendered, origin, 150, 150), RED, "second rect centre");
    assert_eq!(
        px(&rendered, origin, 122, 132),
        WHITE,
        "second rect corner empty"
    );
}

#[tokio::test]
async fn use_clones_rect_at_offset() {
    let html = svg_page(
        "<defs><rect id=\"r1\" x=\"10\" y=\"10\" width=\"30\" height=\"30\" \
         fill=\"#ff0000\"/></defs><use href=\"#r1\" x=\"50\" y=\"60\"/>\
         <use xlink:href=\"#r1\" x=\"120\" y=\"120\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 75, 85), RED, "clone centre");
    assert_eq!(
        px(&rendered, origin, 145, 145),
        RED,
        "xlink:href clone centre"
    );
    assert_eq!(
        px(&rendered, origin, 25, 25),
        WHITE,
        "defs original not painted"
    );
}

#[tokio::test]
async fn nested_use_chains_resolve() {
    // (a) use -> g -> use -> rect, offsets accumulate: centre =
    // (15+20+50, 15+20+60) = (85,95).
    // (b) use -> use -> rect: rect at (120+0, 100) size 30, centre (135,115).
    let html = svg_page(
        "<defs>\
         <rect id=\"nr\" x=\"0\" y=\"0\" width=\"30\" height=\"30\" fill=\"#0000ff\"/>\
         <g id=\"ng\"><use href=\"#nr\" x=\"20\" y=\"20\"/></g>\
         <use id=\"innerU\" href=\"#nr\" x=\"0\" y=\"100\"/>\
         </defs>\
         <use href=\"#ng\" x=\"50\" y=\"60\"/>\
         <use href=\"#innerU\" x=\"120\" y=\"0\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 85, 95), BLUE, "use-of-use via g");
    assert_eq!(px(&rendered, origin, 135, 115), BLUE, "direct use-of-use");
}

#[tokio::test]
async fn cyclic_use_terminates_and_paints_other_content() {
    // A self-referencing group and a self-referencing use must terminate
    // (depth-capped) while unrelated content still paints.
    let html = svg_page(
        "<defs><g id=\"cyc\"><use href=\"#cyc\" x=\"10\" y=\"10\"/>\
         <rect x=\"150\" y=\"150\" width=\"30\" height=\"30\" fill=\"#00ff00\"/></g></defs>\
         <use href=\"#cyc\"/>\
         <use id=\"selfu\" href=\"#selfu\"/>\
         <rect x=\"10\" y=\"10\" width=\"20\" height=\"20\" fill=\"#ff0000\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 15, 15), RED, "sibling rect painted");
    assert_eq!(
        px(&rendered, origin, 165, 165),
        Rgba([0, 255, 0, 255]),
        "cyclic group rect painted (bounded repetitions)"
    );
}

#[tokio::test]
async fn use_of_symbol_establishes_viewport() {
    // Symbol viewBox 0 0 50 50 shown in a 100x100 viewport at (50,50):
    // its rect (10,10,30,30) maps to (70,70)-(130,130), centre (100,100).
    let html = svg_page(
        "<defs><symbol id=\"sym\" viewBox=\"0 0 50 50\">\
         <rect x=\"10\" y=\"10\" width=\"30\" height=\"30\" fill=\"#ff0000\"/>\
         </symbol></defs>\
         <use href=\"#sym\" x=\"50\" y=\"50\" width=\"100\" height=\"100\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 100, 100),
        RED,
        "symbol viewport centre"
    );
    assert_eq!(px(&rendered, origin, 55, 55), WHITE, "outside symbol rect");
    assert_eq!(
        px(&rendered, origin, 25, 25),
        WHITE,
        "symbol not painted directly"
    );
}

#[tokio::test]
async fn image_paints_from_data_url_and_respects_transform() {
    let mut source = RgbaImage::new(2, 2);
    for pixel in source.pixels_mut() {
        *pixel = Rgba([0, 0, 255, 255]);
    }
    let mut png = Cursor::new(Vec::new());
    source.write_to(&mut png, ImageFormat::Png).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(png.into_inner());

    // First image plain at (20,20,60,60). Second image at (120,20,60,60)
    // rotated 45deg about its centre (150,50): centre stays painted, the
    // axis-aligned corner (125,25) falls outside the rotated diamond.
    let html = svg_page(&format!(
        "<image href=\"data:image/png;base64,{encoded}\" x=\"20\" y=\"20\" \
         width=\"60\" height=\"60\"/>\
         <image href=\"data:image/png;base64,{encoded}\" x=\"120\" y=\"20\" \
         width=\"60\" height=\"60\" transform=\"rotate(45 150 50)\"/>"
    ));
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 50, 50), BLUE, "plain image centre");
    assert_eq!(px(&rendered, origin, 5, 5), WHITE, "outside image");
    assert_eq!(px(&rendered, origin, 150, 50), BLUE, "rotated image centre");
    assert_eq!(
        px(&rendered, origin, 125, 25),
        WHITE,
        "rotated image corner vacated"
    );
}

#[tokio::test]
async fn clip_path_circle_restricts_rect() {
    let html = svg_page(
        "<defs><clipPath id=\"clip1\"><circle cx=\"100\" cy=\"100\" r=\"40\"/></clipPath></defs>\
         <rect x=\"40\" y=\"40\" width=\"120\" height=\"120\" fill=\"#ff0000\" \
         clip-path=\"url(#clip1)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 100, 100),
        RED,
        "circle centre painted"
    );
    assert_eq!(px(&rendered, origin, 100, 70), RED, "inside circle");
    assert_eq!(
        px(&rendered, origin, 50, 50),
        WHITE,
        "rect corner outside circle"
    );
    assert_eq!(px(&rendered, origin, 100, 55), WHITE, "above circle edge");
}

#[tokio::test]
async fn clip_path_on_group_restricts_children() {
    // Clip rect (20,140,40,40) applied to a group whose child rect is far
    // larger: only the overlap paints.
    let html = svg_page(
        "<defs><clipPath id=\"clip2\"><rect x=\"20\" y=\"140\" width=\"40\" height=\"40\"/></clipPath></defs>\
         <g clip-path=\"url(#clip2)\">\
         <rect x=\"0\" y=\"120\" width=\"100\" height=\"80\" fill=\"#0000ff\"/>\
         </g>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 40, 160), BLUE, "inside clip rect");
    assert_eq!(px(&rendered, origin, 80, 160), WHITE, "right of clip rect");
    assert_eq!(px(&rendered, origin, 40, 130), WHITE, "above clip rect");
}

#[tokio::test]
async fn rotated_text_lands_in_rotated_position() {
    // Text anchored middle at (100,100), rotated 90deg about that point:
    // glyphs extend from the centre toward +x (up to ~cap height past
    // x=120 at 40px), where unrotated text (width ~28px centred on 100)
    // would never reach.
    let html = svg_page(
        "<text x=\"100\" y=\"100\" font-size=\"40\" fill=\"#ff0000\" \
         text-anchor=\"middle\" transform=\"rotate(90 100 100)\">H</text>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    let mut found_right = false;
    let mut found_any = false;
    for y in 40..170u32 {
        for x in 40..180u32 {
            if is_red(px(&rendered, origin, x, y)) {
                found_any = true;
                if x >= 122 {
                    found_right = true;
                }
            }
        }
    }
    assert!(found_any, "rotated text produced glyph pixels");
    assert!(
        found_right,
        "rotated text reaches x>=122 (past unrotated width)"
    );
}

#[tokio::test]
async fn transform_list_composes_left_to_right() {
    // transform="translate(100 0) rotate(45 0 0)" on a rect at (0,80,20,20):
    // per spec the rotation applies to local points first, then the
    // translation. Rect centre (10,90) -> rotate45 -> (10c-90s, 10s+90c)
    // ~= (-56.6, 70.7) -> translate -> (43.4, 70.7).
    let html = svg_page(
        "<rect x=\"0\" y=\"80\" width=\"20\" height=\"20\" fill=\"#ff0000\" \
         transform=\"translate(100 0) rotate(45)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 43, 71),
        RED,
        "composed transform centre"
    );
    assert_eq!(
        px(&rendered, origin, 10, 90),
        WHITE,
        "original centre vacated"
    );
}

#[tokio::test]
async fn clip_path_may_contain_use() {
    // The clip shape itself comes from <use> referencing a defs rect at
    // (140,140,40,40); the clipped rect covers (120,120)-(200,200).
    let html = svg_page(
        "<defs>\
         <rect id=\"csh\" x=\"140\" y=\"140\" width=\"40\" height=\"40\"/>\
         <clipPath id=\"clip3\"><use href=\"#csh\"/></clipPath>\
         </defs>\
         <rect x=\"120\" y=\"120\" width=\"80\" height=\"80\" fill=\"#ff0000\" \
         clip-path=\"url(#clip3)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 160, 160),
        RED,
        "inside use clip shape"
    );
    assert_eq!(
        px(&rendered, origin, 130, 130),
        WHITE,
        "outside use clip shape"
    );
}
