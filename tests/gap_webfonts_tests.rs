//! Web fonts: `@font-face` parsing, fetching during rendering (data: URLs
//! and http(s): sources, including from a linked stylesheet), per-render
//! registration in `FontSet`, and family/weight/style selection in text
//! layout and paint. Undecodable or unreachable sources fall back to the
//! embedded DejaVu faces.
//!
//! Format support is whatever fontdue decodes (TrueType/OpenType);
//! WOFF/WOFF2 bytes fail registration and fall back gracefully.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use nexium::engine::css::parser::{FontFaceSource, Rule};
use nexium::engine::css::{Viewport, parse_stylesheet};
use nexium::{Browser, Config, Page, RenderOptions, RenderedPage};

const MONO_TTF: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono.ttf");
const SANS_TTF: &[u8] = include_bytes!("../assets/fonts/DejaVuSans.ttf");
const SANS_BOLD_TTF: &[u8] = include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf");

fn font_data_url(bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:font/ttf;base64,{encoded}")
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

async fn render(html: &str) -> (Page, RenderedPage) {
    render_at("https://render.test/", html, 400.0, 140.0).await
}

/// Width of `#t`'s laid-out box.
fn text_width(page: &Page, rendered: &RenderedPage) -> f32 {
    let node = page.select("#t").unwrap().unwrap();
    rendered.layout.node_rect(node).unwrap().width
}

fn pixel_diff(a: &RenderedPage, b: &RenderedPage) -> f32 {
    let mut differing = 0u32;
    assert_eq!(a.image.dimensions(), b.image.dimensions());
    for (pa, pb) in a.image.pixels().zip(b.image.pixels()) {
        if pa != pb {
            differing += 1;
        }
    }
    differing as f32 / (a.image.width() * a.image.height()) as f32
}

#[test]
fn font_face_rule_parses_descriptors_and_srcs() {
    let css = r#"
        @font-face {
            font-family: 'My Custom Font';
            src: local("My Custom Font"), url(fonts/my.woff2) format("woff2"),
                 url("https://cdn.test/my.ttf") format('truetype');
            font-weight: 100 900;
            font-style: italic;
            font-stretch: expanded;
        }
        p { color: red; }
    "#;
    let sheet = parse_stylesheet(css);
    assert_eq!(
        sheet.rules.len(),
        2,
        "font-face plus following rule: {sheet:?}"
    );
    let Rule::FontFace(face) = &sheet.rules[0] else {
        panic!("first rule must be @font-face: {:?}", sheet.rules[0]);
    };
    assert_eq!(face.family, "My Custom Font");
    assert_eq!(face.weight, 100);
    assert_eq!(face.weight_max, Some(900));
    assert_eq!(face.style, "italic");
    assert!(face.is_italic());
    assert_eq!(face.stretch.as_deref(), Some("expanded"));
    assert_eq!(
        face.srcs,
        vec![
            FontFaceSource::Local("My Custom Font".to_owned()),
            FontFaceSource::Url {
                url: "fonts/my.woff2".to_owned(),
                format: Some("woff2".to_owned()),
            },
            FontFaceSource::Url {
                url: "https://cdn.test/my.ttf".to_owned(),
                format: Some("truetype".to_owned()),
            },
        ]
    );
    assert!(
        matches!(sheet.rules[1], Rule::Style(_)),
        "following rule survives"
    );
}

#[test]
fn malformed_font_face_is_skipped_without_breaking_following_rules() {
    let css = "@font-face { font-family: ; src: ; } \
               @font-face { total nonsense } \
               @font-face; \
               p { color: red; }";
    let sheet = parse_stylesheet(css);
    assert!(
        sheet
            .rules
            .iter()
            .all(|rule| !matches!(rule, Rule::FontFace(_))),
        "malformed faces dropped: {sheet:?}"
    );
    assert!(
        matches!(sheet.rules.last(), Some(Rule::Style(_))),
        "following style rule survives: {sheet:?}"
    );
}

#[tokio::test]
async fn data_url_font_face_paints_with_custom_family() {
    // A monospace font registered under a custom family name: the narrow
    // glyphs of "iiiii" become wide mono advances, measurably changing
    // both layout width and painted pixels vs the sans fallback.
    let font = font_data_url(MONO_TTF);
    let text = "iiiiiiiiiiWWiiiiiiiiii";
    let web_html = format!(
        "<style>body{{margin:0}} \
         @font-face{{font-family:'WebMonoTest';src:url(\"{font}\") format(\"truetype\");font-weight:400}} \
         #t{{display:inline-block;font-family:'WebMonoTest',sans-serif;font-size:40px}}</style>\
         <span id=t>{text}</span>"
    );
    let fallback_html = format!(
        "<style>body{{margin:0}} \
         #t{{display:inline-block;font-family:sans-serif;font-size:40px}}</style>\
         <span id=t>{text}</span>"
    );
    let (web_page, web) = render(&web_html).await;
    let (fb_page, fb) = render(&fallback_html).await;
    let web_width = text_width(&web_page, &web);
    let fb_width = text_width(&fb_page, &fb);
    assert!(
        web_width > fb_width * 1.25,
        "webfont width {web_width} must exceed fallback width {fb_width}"
    );
    assert!(
        pixel_diff(&web, &fb) > 0.005,
        "webfont pixels must differ from fallback sans pixels"
    );
}

#[tokio::test]
async fn broken_font_url_falls_back_to_embedded_without_panic() {
    let text = "Hello webfont";
    let cases = [
        // Unreachable host/path.
        "@font-face{font-family:'BrokenTest';src:url(https://render.test/missing.ttf)}",
        // Reachable data: URL whose bytes are not a font ("hello").
        "@font-face{font-family:'BrokenTest';src:url(data:font/ttf;base64,aGVsbG8=)}",
        // Invalid base64 payload.
        "@font-face{font-family:'BrokenTest';src:url(data:font/ttf;base64,!!!nope!!!)}",
    ];
    let fallback_html = format!(
        "<style>body{{margin:0}} \
         #t{{display:inline-block;font-family:sans-serif;font-size:40px}}</style>\
         <span id=t>{text}</span>"
    );
    let (_, fallback) = render(&fallback_html).await;
    for face in cases {
        let html = format!(
            "<style>body{{margin:0}} {face} \
             #t{{display:inline-block;font-family:'BrokenTest',sans-serif;font-size:40px}}</style>\
             <span id=t>{text}</span>"
        );
        let (page, rendered) = render(&html).await;
        assert!(
            text_width(&page, &rendered) > 0.0,
            "text still laid out for {face}"
        );
        assert_eq!(
            pixel_diff(&rendered, &fallback),
            0.0,
            "unusable font for {face} must render exactly like the fallback"
        );
    }
}

#[tokio::test]
async fn bold_face_selected_for_bold_weight() {
    // Regular and bold registered under one family; font-weight:700 must
    // paint with the bold face (pixel difference vs the regular face).
    let regular = font_data_url(SANS_TTF);
    let bold = font_data_url(SANS_BOLD_TTF);
    let faces = format!(
        "@font-face{{font-family:'WTest';src:url(\"{regular}\");font-weight:400}} \
         @font-face{{font-family:'WTest';src:url(\"{bold}\");font-weight:700}}"
    );
    let page_for = |weight: u16| {
        format!(
            "<style>body{{margin:0}} {faces} \
             #t{{display:inline-block;font-family:'WTest';font-weight:{weight};font-size:40px}}</style>\
             <span id=t>Boldness matters</span>"
        )
    };
    let (_, regular_render) = render(&page_for(400)).await;
    let (_, bold_render) = render(&page_for(700)).await;
    assert!(
        pixel_diff(&regular_render, &bold_render) > 0.002,
        "font-weight:700 must select the registered bold face"
    );
}

#[tokio::test]
async fn italic_face_preferred_when_registered() {
    // The italic descriptor face is a monospace font; italic text using
    // the family must take the wide mono advances, while upright text
    // takes the registered sans face.
    let regular = font_data_url(SANS_TTF);
    let italic = font_data_url(MONO_TTF);
    let faces = format!(
        "@font-face{{font-family:'ITest';src:url(\"{regular}\");font-weight:400;font-style:normal}} \
         @font-face{{font-family:'ITest';src:url(\"{italic}\");font-weight:400;font-style:italic}}"
    );
    let html_for = |style_kw: &str| {
        format!(
            "<style>body{{margin:0}} {faces} \
             #t{{display:inline-block;font-family:'ITest';font-style:{style_kw};font-size:40px}}</style>\
             <span id=t>iiiiiiiiiiWWiiiiiiiiii</span>"
        )
    };
    let (normal_page, normal) = render(&html_for("normal")).await;
    let (italic_page, italic) = render(&html_for("italic")).await;
    assert!(
        text_width(&italic_page, &italic) > text_width(&normal_page, &normal) * 1.25,
        "italic must select the registered italic (mono) face"
    );
}

/// Serve fixed routes `(path, content-type, body)` on a local port,
/// recording requested paths.
fn spawn_server(
    routes: Vec<(&'static str, &'static str, Vec<u8>)>,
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
            let (status, ctype, body): (&str, &str, Vec<u8>) =
                match routes.iter().find(|(p, _, _)| *p == path) {
                    Some((_, ctype, body)) => ("200 OK", ctype, body.clone()),
                    None => ("404 Not Found", "text/plain", b"nope".to_vec()),
                };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
async fn http_font_src_in_inline_style_is_fetched_during_render() {
    let (base, paths) = spawn_server(vec![("/font.ttf", "font/ttf", MONO_TTF.to_vec())]);
    let text = "iiiiiiiiiiWWiiiiiiiiii";
    let html = format!(
        "<style>body{{margin:0}} \
         @font-face{{font-family:'HttpMono';src:url(/font.ttf) format(\"truetype\")}} \
         #t{{display:inline-block;font-family:'HttpMono';font-size:40px}}</style>\
         <span id=t>{text}</span>"
    );
    let (page, web) = render_at(&base, &html, 400.0, 140.0).await;
    let fallback_html = format!(
        "<style>body{{margin:0}} \
         #t{{display:inline-block;font-family:sans-serif;font-size:40px}}</style>\
         <span id=t>{text}</span>"
    );
    let (fb_page, fb) = render_at(&base, &fallback_html, 400.0, 140.0).await;
    assert!(
        paths.lock().unwrap().iter().any(|p| p == "/font.ttf"),
        "expected a fetch of /font.ttf, got {:?}",
        paths.lock().unwrap()
    );
    assert!(
        text_width(&page, &web) > text_width(&fb_page, &fb) * 1.25,
        "http webfont must change text width"
    );
    assert!(
        pixel_diff(&web, &fb) > 0.005,
        "http webfont must change pixels"
    );
}

#[tokio::test]
async fn font_face_in_linked_stylesheet_applies() {
    // Full load path: HTML -> <link rel=stylesheet> -> @font-face -> font.
    let css = "@font-face{font-family:'LinkedMono';src:url(/font.ttf) format('truetype')} \
               body{margin:0} \
               #t{display:inline-block;font-family:'LinkedMono';font-size:40px}";
    let html = "<html><head><link rel=\"stylesheet\" href=\"/style.css\"></head>\
                <body><span id=t>iiiiiiiiiiWWiiiiiiiiii</span></body></html>";
    let (base, paths) = spawn_server(vec![
        ("/", "text/html", html.as_bytes().to_vec()),
        ("/style.css", "text/css", css.as_bytes().to_vec()),
        ("/font.ttf", "font/ttf", MONO_TTF.to_vec()),
    ]);
    let browser = Browser::new(Config::default());
    let page = browser.open(&base).await.expect("open");
    let rendered = browser
        .render(
            &page,
            RenderOptions {
                viewport: Viewport {
                    width: 400.0,
                    height: 140.0,
                },
                ..RenderOptions::default()
            },
        )
        .await
        .expect("render");
    let fetched = paths.lock().unwrap().clone();
    assert!(
        fetched.iter().any(|p| p == "/style.css"),
        "stylesheet fetched: {fetched:?}"
    );
    assert!(
        fetched.iter().any(|p| p == "/font.ttf"),
        "font fetched: {fetched:?}"
    );

    let fallback_html = "<style>body{margin:0} \
         #t{display:inline-block;font-family:sans-serif;font-size:40px}</style>\
         <span id=t>iiiiiiiiiiWWiiiiiiiiii</span>";
    let (fb_page, fb) = render_at(&base, fallback_html, 400.0, 140.0).await;
    assert!(
        text_width(&page, &rendered) > text_width(&fb_page, &fb) * 1.25,
        "linked-stylesheet webfont must change text width"
    );
}

#[tokio::test]
async fn malformed_font_face_block_does_not_break_following_rules() {
    // A broken @font-face block must not swallow the next style rule:
    // the red colour still applies to the text.
    let html = "<style>body{margin:0} \
        @font-face{font-family:;src:url();}
        #t{display:inline-block;color:#ff0000;font-size:40px;font-weight:bold}</style>\
        <span id=t>Still red</span>";
    let (_, rendered) = render(html).await;
    let reddish = rendered
        .image
        .pixels()
        .filter(|p| p[0] > 200 && p[1] < 80 && p[2] < 80)
        .count();
    assert!(
        reddish > 0,
        "style rule after malformed @font-face must apply"
    );
}
