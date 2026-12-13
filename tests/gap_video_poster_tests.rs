//! `<video poster>` painting: the poster still is collected by
//! `load_images` (data: and http(s): URLs, resolved against the page
//! URL) and painted into the video content box. Real video decoding is
//! out of scope: no poster means the documented neutral-dark fallback
//! (`Color::BLACK`, i.e. `[0, 0, 0, 255]`) inside the content box, and
//! the video `src` itself is never painted.

use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use image::{ImageFormat, Rgba, RgbaImage};
use nexium::engine::css::Viewport;
use nexium::{Browser, Config, Page, RenderOptions, RenderedPage};

const FALLBACK: Rgba<u8> = Rgba([0, 0, 0, 255]);
const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);

async fn render(html: &str, width: f32, height: f32) -> (Page, RenderedPage) {
    render_at("https://render.test/", html, width, height).await
}

async fn render_at(url: &str, html: &str, width: f32, height: f32) -> (Page, RenderedPage) {
    let browser = Browser::new(Config::default());
    let page = browser.load_html(url, html).expect("page");
    let rendered = browser
        .render(
            &page,
            RenderOptions {
                viewport: Viewport { width, height },
                ..RenderOptions::default()
            },
        )
        .await
        .expect("render");
    (page, rendered)
}

fn pixel(image: &RgbaImage, x: u32, y: u32) -> Rgba<u8> {
    *image.get_pixel(x.min(image.width() - 1), y.min(image.height() - 1))
}

fn centre_pixel(rendered: &RenderedPage, rect: &nexium::engine::layout::Rect) -> Rgba<u8> {
    pixel(
        &rendered.image,
        (rect.x + rect.width / 2.0) as u32,
        (rect.y + rect.height / 2.0) as u32,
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

fn data_url(width: u32, height: u32, colour: Rgba<u8>) -> String {
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(solid_png(width, height, colour));
    format!("data:image/png;base64,{encoded}")
}

#[tokio::test]
async fn video_with_data_poster_paints_poster_colour() {
    let poster = data_url(4, 4, RED);
    let html = format!(
        "<style>body{{margin:0}} video{{width:40px;height:20px}}</style>\
         <video id=v poster=\"{poster}\"></video>"
    );
    let (page, rendered) = render(&html, 200.0, 100.0).await;
    let node = page.select("#v").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(centre_pixel(&rendered, &rect), RED, "video rect {rect:?}");
    // Default fit is `fill` (like `<img>`): the corners are poster too.
    assert_eq!(
        pixel(
            &rendered.image,
            (rect.x + 2.0) as u32,
            (rect.y + 2.0) as u32
        ),
        RED
    );
}

#[tokio::test]
async fn video_without_poster_paints_fallback_rect_and_ignores_src() {
    // A (bogus) blue `src` must not be painted: there is no decoder.
    let src = data_url(4, 4, BLUE);
    let html = format!(
        "<style>body{{margin:0}} video{{width:40px;height:20px}}</style>\
         <video id=v src=\"{src}\"></video>"
    );
    let (page, rendered) = render(&html, 200.0, 100.0).await;
    let node = page.select("#v").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    let centre = centre_pixel(&rendered, &rect);
    assert_eq!(centre, FALLBACK, "video rect {rect:?}");
    assert_ne!(centre, Rgba([255, 255, 255, 255]), "must not be page bg");
    assert_ne!(centre, BLUE, "video src must be ignored");
}

#[tokio::test]
async fn video_with_empty_or_invalid_poster_falls_back_without_crashing() {
    for poster in ["", "data:image/png;base64,!!!not-base64!!!"] {
        let html = format!(
            "<style>body{{margin:0}} video{{width:40px;height:20px}}</style>\
             <video id=v poster=\"{poster}\"></video>"
        );
        let (page, rendered) = render(&html, 200.0, 100.0).await;
        let node = page.select("#v").unwrap().unwrap();
        let rect = rendered.layout.node_rect(node).unwrap();
        assert_eq!(
            centre_pixel(&rendered, &rect),
            FALLBACK,
            "poster={poster:?} video rect {rect:?}"
        );
    }
}

#[tokio::test]
async fn video_object_fit_contain_letterboxes_inline_style() {
    // 20x10 poster in a 40x40 box: `contain` fits it to 40x20 centred,
    // leaving the top strip as the fallback colour.
    let poster = data_url(20, 10, RED);
    let html = format!(
        "<style>body{{margin:0;background:#ffffff}} video{{width:40px;height:40px}}</style>\
         <video id=v style=\"object-fit:contain\" poster=\"{poster}\"></video>"
    );
    let (page, rendered) = render(&html, 200.0, 100.0).await;
    let node = page.select("#v").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(centre_pixel(&rendered, &rect), RED, "video rect {rect:?}");
    assert_eq!(
        pixel(
            &rendered.image,
            (rect.x + 2.0) as u32,
            (rect.y + 2.0) as u32
        ),
        FALLBACK,
        "letterbox corner must be the fallback, not the poster or page"
    );
}

#[tokio::test]
async fn video_object_fit_contain_letterboxes_stylesheet_rule() {
    let poster = data_url(20, 10, RED);
    let html = format!(
        "<style>body{{margin:0}} video{{width:40px;height:40px;object-fit:contain}}</style>\
         <video id=v poster=\"{poster}\"></video>"
    );
    let (page, rendered) = render(&html, 200.0, 100.0).await;
    let node = page.select("#v").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(centre_pixel(&rendered, &rect), RED, "video rect {rect:?}");
    assert_eq!(
        pixel(
            &rendered.image,
            (rect.x + 2.0) as u32,
            (rect.y + 2.0) as u32
        ),
        FALLBACK
    );
}

#[tokio::test]
async fn video_object_fit_cover_crops_to_fill_the_box() {
    let poster = data_url(20, 10, RED);
    let html = format!(
        "<style>body{{margin:0}} video{{width:40px;height:40px;object-fit:cover}}</style>\
         <video id=v poster=\"{poster}\"></video>"
    );
    let (page, rendered) = render(&html, 200.0, 100.0).await;
    let node = page.select("#v").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(centre_pixel(&rendered, &rect), RED, "video rect {rect:?}");
    assert_eq!(
        pixel(
            &rendered.image,
            (rect.x + 2.0) as u32,
            (rect.y + 2.0) as u32
        ),
        RED,
        "cover must reach the corners"
    );
}

/// Serve `body` (a PNG) for every request on a local port, recording paths.
fn spawn_png_server(body: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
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
            recorded.lock().unwrap().push(path);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/"), paths)
}

#[tokio::test]
async fn video_with_relative_poster_resolves_against_page_url() {
    let (base, paths) = spawn_png_server(solid_png(4, 4, RED));
    let html = "<style>body{margin:0} video{width:40px;height:20px}</style>\
                <video id=v poster=\"poster.png\"></video>";
    let (page, rendered) = render_at(&base, html, 200.0, 100.0).await;
    let node = page.select("#v").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(centre_pixel(&rendered, &rect), RED, "video rect {rect:?}");
    assert!(
        paths.lock().unwrap().iter().any(|p| p == "/poster.png"),
        "expected a fetch of /poster.png, got {:?}",
        paths.lock().unwrap()
    );
}

#[tokio::test]
async fn plain_img_rendering_is_unchanged() {
    let src = data_url(2, 2, RED);
    let html = format!(
        "<style>body{{margin:0}} img{{width:20px;height:20px}}</style>\
         <img id=i src=\"{src}\">"
    );
    let (page, rendered) = render(&html, 100.0, 100.0).await;
    let node = page.select("#i").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(centre_pixel(&rendered, &rect), RED, "img rect {rect:?}");
}

#[tokio::test]
async fn svg_rendering_is_unchanged() {
    let html = "<style>body{margin:0}</style>\
                <svg id=s width=100 height=100 viewBox=\"0 0 100 100\">\
                <rect x=10 y=10 width=40 height=40 fill=\"#ff0000\"/></svg>";
    let (page, rendered) = render(html, 200.0, 120.0).await;
    let node = page.select("#s").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(
        pixel(
            &rendered.image,
            (rect.x + 20.0) as u32,
            (rect.y + 20.0) as u32
        ),
        RED
    );
}

#[tokio::test]
async fn canvas_rendering_is_unchanged() {
    let html = "<style>body{margin:0}</style>\
                <canvas id=c width=100 height=50></canvas>\
                <script>var ctx=document.getElementById('c').getContext('2d');\
                ctx.fillStyle='red';ctx.fillRect(10,10,30,20);</script>";
    let (page, rendered) = render(html, 200.0, 100.0).await;
    let node = page.select("#c").unwrap().unwrap();
    let rect = rendered.layout.node_rect(node).unwrap();
    assert_eq!(
        pixel(
            &rendered.image,
            (rect.x + 15.0) as u32,
            (rect.y + 15.0) as u32
        ),
        RED
    );
}
