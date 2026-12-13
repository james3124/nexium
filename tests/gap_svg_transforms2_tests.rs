//! Pixel-level tests for the remaining SVG limits: `gradientTransform` /
//! `patternTransform`, percentage geometry, non-degree angle units in
//! transforms, and external `<image>` / `<use>` resources fetched through
//! the render image pipeline. All in-page SVGs use a 200x200 viewBox at
//! the page origin (body margin 0), so user units map 1:1 to pixels
//! offset by the `<svg>` layout rect, mirroring `gap_svg_paint_tests.rs`.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use image::{ImageFormat, Rgba, RgbaImage};
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page, RenderOptions, RenderedPage};

const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);
const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);

async fn render(html: &str) -> (Page, RenderedPage) {
    render_at("https://render.test/", html).await
}

async fn render_at(url: &str, html: &str) -> (Page, RenderedPage) {
    let browser = Browser::new(Config::default());
    let page = browser.load_html(url, html).expect("page");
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

fn solid_png(width: u32, height: u32, colour: Rgba<u8>) -> Vec<u8> {
    let mut source = RgbaImage::new(width, height);
    for pixel in source.pixels_mut() {
        *pixel = colour;
    }
    let mut png = Cursor::new(Vec::new());
    source.write_to(&mut png, ImageFormat::Png).unwrap();
    png.into_inner()
}

fn data_url(colour: Rgba<u8>) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(solid_png(2, 2, colour));
    format!("data:image/png;base64,{encoded}")
}

/// Serve `(content_type, body)` per path on a local port, recording paths.
fn spawn_server(
    routes: HashMap<String, (&'static str, Vec<u8>)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let paths = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&paths);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        request.extend_from_slice(&chunk[..count]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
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
                .unwrap_or("/")
                .to_owned();
            recorded.lock().unwrap().push(path.clone());
            let (status, content_type, body) = match routes.get(&path) {
                Some((content_type, body)) => ("200 OK", *content_type, body.clone()),
                None => ("404 Not Found", "text/plain", Vec::new()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/"), paths)
}

fn red_dominant(pixel: Rgba<u8>) -> bool {
    i32::from(pixel.0[0]) > i32::from(pixel.0[2]) + 40
}

fn blue_dominant(pixel: Rgba<u8>) -> bool {
    i32::from(pixel.0[2]) > i32::from(pixel.0[0]) + 40
}

#[tokio::test]
async fn gradient_transform_rotate_moves_colour_boundary() {
    // userSpaceOnUse linear gradient (0,0)->(100,0), red to blue.
    // Control: (100,10) is pure blue (t=1), (30,170) is red-ish (t=0.3).
    // With gradientTransform rotate(45 100 100) the axis runs diagonally:
    // (100,10) has t~=0.36 (red-dominant), (30,170) has t~=1 (blue).
    let defs = "<defs><linearGradient id=\"g\" gradientUnits=\"userSpaceOnUse\" \
                x1=\"0\" y1=\"0\" x2=\"100\" y2=\"0\"{gt}>\
                <stop offset=\"0\" stop-color=\"#ff0000\"/>\
                <stop offset=\"1\" stop-color=\"#0000ff\"/></linearGradient></defs>\
                <rect x=\"0\" y=\"0\" width=\"200\" height=\"200\" fill=\"url(#g)\"/>";
    let control = svg_page(&defs.replace("{gt}", ""));
    let rotated = svg_page(&defs.replace("{gt}", " gradientTransform=\"rotate(45 100 100)\""));

    let (page, rendered) = render(&control).await;
    let origin = svg_origin(&page, &rendered);
    assert!(
        blue_dominant(px(&rendered, origin, 100, 10)),
        "control top-centre blue: {:?}",
        px(&rendered, origin, 100, 10)
    );
    assert!(
        red_dominant(px(&rendered, origin, 30, 170)),
        "control bottom-left red: {:?}",
        px(&rendered, origin, 30, 170)
    );

    let (page, rendered) = render(&rotated).await;
    let origin = svg_origin(&page, &rendered);
    let top = px(&rendered, origin, 100, 10);
    assert!(
        red_dominant(top) && top.0[2] < 150,
        "rotated top-centre moved to red side (t~=0.36): {top:?}"
    );
    let bottom_left = px(&rendered, origin, 30, 170);
    assert!(
        blue_dominant(bottom_left),
        "rotated bottom-left moved to blue side (t~=1): {bottom_left:?}"
    );
    // The rotation centre (100,100) is the gradient-space point
    // (100,100), i.e. t~=1: pure blue, as in the control.
    let centre = px(&rendered, origin, 100, 100);
    assert!(
        blue_dominant(centre),
        "rotation centre stays blue (t~=1): {centre:?}"
    );
}

#[tokio::test]
async fn gradient_transform_applies_in_object_bounding_box_space() {
    // Default objectBoundingBox units: x1=0, x2=1 across the rect.
    // Control (100,10) is the mid-blend (t=0.5). Rotating the gradient
    // 45deg about the bbox centre (0.5,0.5) moves (100,10) to t~=0.18.
    let defs = "<defs><linearGradient id=\"g\" x1=\"0\" y1=\"0\" x2=\"1\" y2=\"0\"{gt}>\
                <stop offset=\"0\" stop-color=\"#ff0000\"/>\
                <stop offset=\"1\" stop-color=\"#0000ff\"/></linearGradient></defs>\
                <rect x=\"0\" y=\"0\" width=\"200\" height=\"200\" fill=\"url(#g)\"/>";
    let control = svg_page(&defs.replace("{gt}", ""));
    let rotated = svg_page(&defs.replace("{gt}", " gradientTransform=\"rotate(45 0.5 0.5)\""));

    let (page, rendered) = render(&control).await;
    let origin = svg_origin(&page, &rendered);
    let control_top = px(&rendered, origin, 100, 10);
    assert!(
        (i32::from(control_top.0[0]) - i32::from(control_top.0[2])).abs() < 30,
        "control top-centre mid-blend: {control_top:?}"
    );

    let (page, rendered) = render(&rotated).await;
    let origin = svg_origin(&page, &rendered);
    let rotated_top = px(&rendered, origin, 100, 10);
    assert!(
        red_dominant(rotated_top),
        "bbox-space rotated top-centre red side (t~=0.18): {rotated_top:?}"
    );
}

#[tokio::test]
async fn pattern_transform_rotate_changes_tile_orientation() {
    // 20x20 tile, left half red. Untransformed: (6,15) red, (16,15) white.
    // Rotating the tile 45deg about the origin: (16,15) lands in the red
    // half (tile-local ~= (2,0)), (6,15) lands in the white half (~(15,6)).
    let defs = "<defs><pattern id=\"p\" patternUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" \
                width=\"20\" height=\"20\"{pt}>\
                <rect x=\"0\" y=\"0\" width=\"10\" height=\"20\" fill=\"#ff0000\"/></pattern></defs>\
                <rect x=\"0\" y=\"0\" width=\"200\" height=\"200\" fill=\"url(#p)\"/>";
    let control = svg_page(&defs.replace("{pt}", ""));
    let rotated = svg_page(&defs.replace("{pt}", " patternTransform=\"rotate(45)\""));

    let (page, rendered) = render(&control).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 6, 15), RED, "control stripe red");
    assert_eq!(px(&rendered, origin, 16, 15), WHITE, "control gap white");

    let (page, rendered) = render(&rotated).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(
        px(&rendered, origin, 16, 15),
        RED,
        "rotated tile paints (16,15) red"
    );
    assert_eq!(
        px(&rendered, origin, 6, 15),
        WHITE,
        "rotated tile leaves (6,15) white"
    );
}

#[tokio::test]
async fn pattern_transform_skew_shears_tiles() {
    // skewX(45): tile-local x = (x - y) mod 20. (16,15) -> local 1 (red),
    // (6,15) -> local 11 (white); both flip versus the untransformed tile.
    let defs = "<defs><pattern id=\"p\" patternUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" \
                width=\"20\" height=\"20\" patternTransform=\"skewX(45)\">\
                <rect x=\"0\" y=\"0\" width=\"10\" height=\"20\" fill=\"#ff0000\"/></pattern></defs>\
                <rect x=\"0\" y=\"0\" width=\"200\" height=\"200\" fill=\"url(#p)\"/>";
    let (page, rendered) = render(&svg_page(defs)).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 16, 15), RED, "sheared tile red");
    assert_eq!(px(&rendered, origin, 6, 15), WHITE, "sheared tile white");
}

#[tokio::test]
async fn percentage_rect_and_circle_geometry() {
    // Viewport is 200x200 user units: rect x=25% (50), width=50% (100),
    // height=50% (100). Circle: cx=cy=50% (100), r=25% of the normalised
    // diagonal (200) = 50.
    let html = svg_page(
        "<rect x=\"25%\" y=\"0\" width=\"50%\" height=\"50%\" fill=\"#ff0000\"/>\
         <circle cx=\"50%\" cy=\"75%\" r=\"12.5%\" fill=\"#0000ff\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 75, 50), RED, "inside % rect");
    assert_eq!(px(&rendered, origin, 49, 50), WHITE, "left of % rect x");
    assert_eq!(
        px(&rendered, origin, 151, 50),
        WHITE,
        "right of % rect width"
    );
    assert_eq!(px(&rendered, origin, 75, 101), WHITE, "below % rect height");
    // Circle centre (100,150), r=25 (12.5% of diagonal 200... normalised
    // diagonal sqrt((200^2+200^2)/2) = 200, so r = 25).
    assert_eq!(px(&rendered, origin, 100, 150), BLUE, "% circle centre");
    assert_eq!(px(&rendered, origin, 124, 150), BLUE, "inside % circle r");
    assert_eq!(px(&rendered, origin, 126, 150), WHITE, "outside % circle r");
}

#[tokio::test]
async fn percentage_image_size() {
    // width=50% -> 100 user units, height=25% -> 50. (`none` alignment
    // stretches the 2x2 source to fill the viewport exactly.)
    let image = data_url(BLUE);
    let html = svg_page(&format!(
        "<image href=\"{image}\" x=\"0\" y=\"0\" width=\"50%\" height=\"25%\" \
         preserveAspectRatio=\"none\"/>"
    ));
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 75, 25), BLUE, "inside % image");
    assert_eq!(
        px(&rendered, origin, 125, 25),
        WHITE,
        "beyond % image width"
    );
    assert_eq!(
        px(&rendered, origin, 75, 75),
        WHITE,
        "beyond % image height"
    );
}

#[tokio::test]
async fn transform_angle_units_match_degrees() {
    // Rect (80,20,40,40) rotated 90deg about (100,100): centre -> (160,100).
    // Every unit spelling of a right angle must land identically.
    for angle in ["90", "90deg", "100grad", "1.57079632679rad", "0.25turn"] {
        let html = svg_page(&format!(
            "<rect x=\"80\" y=\"20\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
             transform=\"rotate({angle} 100 100)\"/>"
        ));
        let (page, rendered) = render(&html).await;
        let origin = svg_origin(&page, &rendered);
        assert_eq!(
            px(&rendered, origin, 160, 100),
            RED,
            "rotate({angle}) centre"
        );
        assert_eq!(
            px(&rendered, origin, 100, 40),
            WHITE,
            "rotate({angle}) vacates centre"
        );
    }
    // skewX in radians equals skewX(45): rect (20,80,40,40) centre (40,100)
    // shears to (140,100).
    let html = svg_page(
        "<rect x=\"20\" y=\"80\" width=\"40\" height=\"40\" fill=\"#ff0000\" \
         transform=\"skewX(0.78539816339rad)\"/>",
    );
    let (page, rendered) = render(&html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 140, 100), RED, "skewX rad centre");
    assert_eq!(
        px(&rendered, origin, 40, 100),
        WHITE,
        "skewX vacates centre"
    );
}

#[tokio::test]
async fn external_http_image_paints_via_render_pipeline() {
    let mut routes = HashMap::new();
    routes.insert("/pic.png".to_owned(), ("image/png", solid_png(2, 2, BLUE)));
    let (base, paths) = spawn_server(routes);
    let html = svg_page("<image href=\"pic.png\" x=\"20\" y=\"20\" width=\"60\" height=\"60\"/>");
    let (page, rendered) = render_at(&base, &html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 50, 50), BLUE, "external image centre");
    assert_eq!(px(&rendered, origin, 5, 5), WHITE, "outside external image");
    assert!(
        paths.lock().unwrap().iter().any(|p| p == "/pic.png"),
        "expected a fetch of /pic.png, got {:?}",
        paths.lock().unwrap()
    );
}

#[tokio::test]
async fn external_svg_image_paints_as_vector() {
    // The fetched bytes are SVG markup, not a raster: the image paints
    // the document's root <svg> scaled into the image viewport.
    let mut routes = HashMap::new();
    routes.insert(
        "/vector.svg".to_owned(),
        (
            "image/svg+xml",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\">\
             <rect x=\"10\" y=\"10\" width=\"80\" height=\"80\" fill=\"#0000ff\"/></svg>"
                .to_vec(),
        ),
    );
    let (base, paths) = spawn_server(routes);
    let html =
        svg_page("<image href=\"vector.svg\" x=\"0\" y=\"0\" width=\"200\" height=\"200\"/>");
    let (page, rendered) = render_at(&base, &html).await;
    let origin = svg_origin(&page, &rendered);
    // viewBox 100 scaled x2 into 200: rect (20,20)-(180,180) in page coords.
    assert_eq!(px(&rendered, origin, 100, 100), BLUE, "vector image centre");
    assert_eq!(px(&rendered, origin, 10, 10), WHITE, "outside vector rect");
    assert!(
        paths.lock().unwrap().iter().any(|p| p == "/vector.svg"),
        "expected a fetch of /vector.svg, got {:?}",
        paths.lock().unwrap()
    );
}

const ICONS_SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\">\
<rect id=\"r\" x=\"10\" y=\"10\" width=\"30\" height=\"30\" fill=\"#ff0000\"/></svg>";

#[tokio::test]
async fn external_use_with_fragment_paints_element() {
    let mut routes = HashMap::new();
    routes.insert(
        "/icons.svg".to_owned(),
        ("image/svg+xml", ICONS_SVG.to_vec()),
    );
    let (base, paths) = spawn_server(routes);
    let html = svg_page("<use href=\"icons.svg#r\" x=\"50\" y=\"60\"/>");
    let (page, rendered) = render_at(&base, &html).await;
    let origin = svg_origin(&page, &rendered);
    // Rect (10,10,30,30) cloned at +(50,60): centre (75,85).
    assert_eq!(
        px(&rendered, origin, 75, 85),
        RED,
        "external #fragment clone"
    );
    assert_eq!(
        px(&rendered, origin, 25, 25),
        WHITE,
        "uncloned position empty"
    );
    assert!(
        paths.lock().unwrap().iter().any(|p| p == "/icons.svg"),
        "expected a fetch of /icons.svg, got {:?}",
        paths.lock().unwrap()
    );
}

#[tokio::test]
async fn external_use_of_whole_document_paints_root_svg() {
    let mut routes = HashMap::new();
    routes.insert(
        "/icons.svg".to_owned(),
        ("image/svg+xml", ICONS_SVG.to_vec()),
    );
    let (base, _paths) = spawn_server(routes);
    // use viewport 100x100 at (50,50); viewBox 100 maps 1:1, rect centre
    // (25,25) lands at (75,75).
    let html = svg_page("<use href=\"icons.svg\" x=\"50\" y=\"50\" width=\"100\" height=\"100\"/>");
    let (page, rendered) = render_at(&base, &html).await;
    let origin = svg_origin(&page, &rendered);
    assert_eq!(px(&rendered, origin, 75, 75), RED, "whole-document clone");
    assert_eq!(
        px(&rendered, origin, 25, 25),
        WHITE,
        "outside clone viewport"
    );
}

#[tokio::test]
async fn external_use_nested_image_resolves_against_external_url() {
    // The fetched document's <image> (relative "dot.png") must be
    // collected recursively and resolved against the external URL.
    let combo: Vec<u8> = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\">\
<g id=\"combo\"><image href=\"dot.png\" x=\"10\" y=\"10\" width=\"60\" height=\"60\"/></g></svg>"
        .to_vec();
    let mut routes = HashMap::new();
    routes.insert("/icons.svg".to_owned(), ("image/svg+xml", combo));
    routes.insert("/dot.png".to_owned(), ("image/png", solid_png(2, 2, BLUE)));
    let (base, paths) = spawn_server(routes);
    let html = svg_page("<use href=\"icons.svg#combo\" x=\"50\" y=\"60\"/>");
    let (page, rendered) = render_at(&base, &html).await;
    let origin = svg_origin(&page, &rendered);
    // Image (10,10,60,60) cloned at +(50,60): centre (90,100).
    assert_eq!(
        px(&rendered, origin, 90, 100),
        BLUE,
        "nested external image centre"
    );
    assert!(
        paths.lock().unwrap().iter().any(|p| p == "/dot.png"),
        "expected a recursive fetch of /dot.png, got {:?}",
        paths.lock().unwrap()
    );
}
