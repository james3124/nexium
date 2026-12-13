//! Page rendering and screenshot API (headless, no window system).

pub(crate) mod screenshots;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use image::RgbaImage;
use std::time::Instant;

use tracing::debug;

use crate::browser::Page;
use crate::engine::css::parser::{FontFaceRule, FontFaceSource};
use crate::engine::css::{
    ComponentValue, Rule, Viewport, parse_declaration_list, user_agent_stylesheet,
};
use crate::engine::dom::NodeId;
use crate::engine::html::parse_html;
use crate::engine::layout::{LayoutResult, layout_document};
use crate::engine::paint::paint_document_with_external_svgs;
use crate::engine::text::FontSet;
use crate::networking::{HttpClient, Request};
use crate::utils::Result;
use url::Url;

const MAX_IMAGES: usize = 64;

/// Web-font budgets for one render: at most this many `@font-face` rules
/// are fetched, each source is capped at `MAX_FONT_BYTES`, and faces
/// that actually register share `MAX_FONT_TOTAL_BYTES` in total.
const MAX_FONT_FACES: usize = 16;
const MAX_FONT_BYTES: usize = 4 * 1024 * 1024;
const MAX_FONT_TOTAL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct RenderOptions {
    pub viewport: Viewport,
    pub max_height: u32,
    pub load_images: bool,
    /// Vertical document offset the viewport is scrolled to. Fixed and sticky
    /// boxes are laid out relative to this offset.
    pub scroll_x: f32,
    pub scroll_y: f32,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            viewport: Viewport {
                width: 1280.0,
                height: 720.0,
            },
            max_height: 20_000,
            load_images: true,
            scroll_x: 0.0,
            scroll_y: 0.0,
        }
    }
}

pub struct RenderedPage {
    pub image: RgbaImage,
    pub layout: LayoutResult,
    pub viewport: Viewport,
}

/// Save an RGBA image using the format implied by the path extension
/// (PNG default, JPEG quality 90, lossless WebP).
pub fn save_image(image: &RgbaImage, path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    match extension.as_str() {
        "jpg" | "jpeg" => screenshots::save_jpeg(image, path, 90),
        "webp" => screenshots::save_webp(image, path),
        _ => screenshots::save_png(image, path),
    }
}

impl RenderedPage {
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        save_image(&self.image, path)
    }

    pub fn save_png(&self, path: impl AsRef<Path>) -> Result<()> {
        screenshots::save_png(&self.image, path.as_ref())
    }

    pub fn save_webp(&self, path: impl AsRef<Path>) -> Result<()> {
        screenshots::save_webp(&self.image, path.as_ref())
    }

    pub fn save_jpeg(&self, path: impl AsRef<Path>, quality: u8) -> Result<()> {
        screenshots::save_jpeg(&self.image, path.as_ref(), quality)
    }

    pub fn png_bytes(&self) -> Result<Vec<u8>> {
        screenshots::png_bytes(&self.image)
    }

    pub fn webp_bytes(&self) -> Result<Vec<u8>> {
        screenshots::webp_bytes(&self.image)
    }

    pub fn jpeg_bytes(&self, quality: u8) -> Result<Vec<u8>> {
        screenshots::jpeg_bytes(&self.image, quality)
    }

    /// Crop to the configured viewport (top of the page).
    pub fn viewport_image(&self) -> RgbaImage {
        self.viewport_image_at(0.0, 0.0)
    }

    /// Crop to the viewport at a scroll offset. The offset is clamped to the
    /// scrollable range so a stale scroll position cannot turn a viewport
    /// capture into the whole page or a zero-height strip.
    pub fn viewport_image_at(&self, scroll_x: f32, scroll_y: f32) -> RgbaImage {
        let image_width = self.image.width() as f32;
        let image_height = self.image.height() as f32;
        let x = scroll_x
            .max(0.0)
            .min((image_width - self.viewport.width).max(0.0));
        let y = scroll_y
            .max(0.0)
            .min((image_height - self.viewport.height).max(0.0));
        let rect = crate::engine::layout::Rect {
            x,
            y,
            width: self.viewport.width.min(image_width - x).max(1.0),
            height: self.viewport.height.min(image_height - y).max(1.0),
        };
        screenshots::crop(&self.image, rect).unwrap_or_else(|| self.image.clone())
    }

    /// Crop to an element's border box, if it was laid out.
    pub fn element_image(&self, node: NodeId) -> Option<RgbaImage> {
        let rect = self.layout.node_rect(node)?;
        screenshots::crop(&self.image, rect)
    }

    pub fn resized(&self, width: u32, height: u32) -> RgbaImage {
        screenshots::resize(&self.image, width, height)
    }

    /// Fraction of pixels that differ from `other` (0.0 = identical).
    pub fn diff(&self, other: &RgbaImage) -> f32 {
        screenshots::diff(&self.image, other)
    }
}

/// Lay out a page without loading images or rasterizing. Used for hit testing
/// and element detection.
pub fn layout_page(page: &Page, viewport: Viewport) -> LayoutResult {
    let fonts = FontSet::embedded();
    let images = HashMap::new();
    let resolver = crate::engine::css::StyleResolver::new(
        &page.document,
        user_agent_stylesheet(),
        &page.stylesheets,
        viewport,
    );
    layout_document(&page.document, &resolver, fonts, &images, Some(&page.url))
}

/// Render a loaded page: fetch referenced images, compute styles, lay out and
/// rasterize into an RGBA image.
pub async fn render_page(
    page: &Page,
    client: &HttpClient,
    options: RenderOptions,
) -> Result<RenderedPage> {
    let started = Instant::now();
    let (images, external_svgs) = if options.load_images {
        load_images(page, client).await
    } else {
        (HashMap::new(), HashMap::new())
    };
    debug!("images: {} loaded in {:?}", images.len(), started.elapsed());

    let started = Instant::now();
    // Web fonts are fetched in the same phase as images (gated by
    // `load_images`); without them this is the embedded set with identical
    // behaviour. The per-render set is threaded to both layout and paint.
    // Canvas text is not covered: canvas measurement/painting uses
    // `FontSet::embedded()` in the JS thread, so `@font-face` families do
    // not apply to `<canvas>` text (documented gap).
    let fonts = if options.load_images {
        load_fonts(page, client, options.viewport).await
    } else {
        FontSet::default()
    };
    let resolver = crate::engine::css::StyleResolver::new(
        &page.document,
        user_agent_stylesheet(),
        &page.stylesheets,
        options.viewport,
    );
    let layout = crate::engine::layout::layout_document_with_scroll(
        &page.document,
        &resolver,
        &fonts,
        &images,
        Some(&page.url),
        (options.scroll_x, options.scroll_y),
    );
    debug!("fonts+layout in {:?}", started.elapsed());

    let width = options.viewport.width.max(1.0).round() as u32;
    let height = layout
        .document_height
        .max(options.viewport.height)
        .max(options.scroll_y.max(0.0) + options.viewport.height)
        .min(options.max_height as f32)
        .max(1.0)
        .ceil() as u32;

    let started = Instant::now();
    let image = paint_document_with_external_svgs(
        &layout,
        &fonts,
        &images,
        &page.canvases,
        &page.document,
        Some(&page.url),
        width,
        height,
        &external_svgs,
    );
    debug!("paint in {:?}", started.elapsed());

    Ok(RenderedPage {
        image,
        layout,
        viewport: options.viewport,
    })
}

/// Enqueue `raw` (resolved against `base`) for fetching, deduped by the
/// fragment-less fetch URL. Queue items are `(fetch_url, store_key)`;
/// the store key keeps any fragment so painter lookups by the full
/// resolved URL hit, while fetching never sends one.
fn enqueue_fetch(
    queue: &mut VecDeque<(Url, String)>,
    seen: &mut HashSet<String>,
    base: &Url,
    raw: &str,
) {
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    let Ok(url) = base.join(raw) else {
        return;
    };
    let mut fetch_url = url.clone();
    let _ = fetch_url.set_fragment(None);
    if !seen.insert(fetch_url.as_str().to_owned()) {
        return;
    }
    queue.push_back((fetch_url, url.as_str().to_owned()));
}

/// Collect external SVG resource hrefs (`<image>`, `<use>`, `<feImage>`)
/// from a fetched SVG document, for recursive collection against that
/// document's own URL. Fragment-only references are skipped: they
/// resolve inside the fetched document, which the painter handles.
fn collect_svg_resource_hrefs(document: &crate::engine::dom::Document) -> Vec<String> {
    let mut hrefs = Vec::new();
    for id in document.descendants(document.document_node()) {
        let Some(tag) = document.tag_name(id) else {
            continue;
        };
        if !matches!(
            tag.to_ascii_lowercase().as_str(),
            "image" | "use" | "feimage"
        ) {
            continue;
        }
        let Some(href) = document
            .get_attribute(id, "href")
            .or_else(|| document.get_attribute(id, "xlink:href"))
        else {
            continue;
        };
        let href = href.trim();
        if href.split('#').next().is_some_and(|part| !part.is_empty()) {
            hrefs.push(href.to_owned());
        }
    }
    hrefs
}

/// Fetch referenced images and external SVG documents. Returns decoded
/// rasters keyed by resolved URL (the painter's lookup keys) and SVG
/// markup keyed by resolved URL without fragment (for external
/// `<use>`/`<image>` painting). Both share the `MAX_IMAGES` cap.
/// Sources: `<img src>`, `<video poster>`, CSS `url()`s, and SVG
/// `<image>`/`<use>`/`<feImage>` hrefs with a non-empty external part
/// (resolved against the page URL), plus nested resources found inside
/// fetched SVG documents (resolved against each document's URL).
async fn load_images(
    page: &Page,
    client: &HttpClient,
) -> (HashMap<String, Arc<RgbaImage>>, HashMap<String, Arc<str>>) {
    let mut queue: VecDeque<(Url, String)> = VecDeque::new();
    let mut seen: HashSet<String> = HashSet::new();

    for id in page.document.descendants(page.document.document_node()) {
        let tag = page.document.tag_name(id).map(str::to_ascii_lowercase);
        match tag.as_deref() {
            Some("img") => {
                if let Some(src) = page.document.get_attribute(id, "src") {
                    enqueue_fetch(&mut queue, &mut seen, &page.url, src);
                }
            }
            // `<video poster>` stills are collected through the same pipeline
            // (resolved against the page URL, deduped, capped by MAX_IMAGES)
            // so the painter can look them up by the same resolved key.
            // The video `src` itself is ignored: there is no decoder.
            Some("video") => {
                if let Some(poster) = page.document.get_attribute(id, "poster") {
                    enqueue_fetch(&mut queue, &mut seen, &page.url, poster);
                }
            }
            // SVG raster/vector resources: `<image>`, `<use>` (external
            // part non-empty; `#id` resolves in-document), and
            // `<feImage>` (painted through the `<image>` path).
            Some("image" | "use" | "feimage") => {
                if let Some(href) = page
                    .document
                    .get_attribute(id, "href")
                    .or_else(|| page.document.get_attribute(id, "xlink:href"))
                    && href
                        .trim()
                        .split('#')
                        .next()
                        .is_some_and(|part| !part.trim().is_empty())
                {
                    enqueue_fetch(&mut queue, &mut seen, &page.url, href);
                }
            }
            _ => {}
        }
        if let Some(style) = page.document.get_attribute(id, "style") {
            let mut urls = Vec::new();
            for declaration in parse_declaration_list(style) {
                collect_value_urls(&declaration.value, &mut urls);
            }
            for url in &urls {
                enqueue_fetch(&mut queue, &mut seen, &page.url, url);
            }
        }
    }
    let mut sheet_urls = Vec::new();
    for sheet in &page.stylesheets {
        collect_rule_urls(&sheet.rules, &mut sheet_urls);
    }
    for url in &sheet_urls {
        enqueue_fetch(&mut queue, &mut seen, &page.url, url);
    }

    let mut images: HashMap<String, Arc<RgbaImage>> = HashMap::new();
    let mut external_svgs: HashMap<String, Arc<str>> = HashMap::new();
    while let Some((fetch_url, store_key)) = queue.pop_front() {
        if images.len() + external_svgs.len() >= MAX_IMAGES {
            break;
        }
        let bytes = if fetch_url.scheme() == "data" {
            decode_data_url(fetch_url.as_str())
        } else if matches!(fetch_url.scheme(), "http" | "https") {
            match Request::get(fetch_url.clone()).header("Accept", "image/*,*/*;q=0.1") {
                Ok(request) => match client.fetch(request).await {
                    Ok(response) if response.status.is_success() => Some(response.body.to_vec()),
                    Ok(response) => {
                        debug!("image {fetch_url}: HTTP {}", response.status.as_u16());
                        None
                    }
                    Err(error) => {
                        debug!("image {fetch_url}: {error}");
                        None
                    }
                },
                Err(_) => None,
            }
        } else {
            None
        };
        let Some(bytes) = bytes else {
            continue;
        };
        if let Ok(decoded) = image::load_from_memory(&bytes) {
            let decoded = Arc::new(decoded.to_rgba8());
            images
                .entry(store_key.clone())
                .or_insert_with(|| Arc::clone(&decoded));
            // Fragment-less alias for fragment-stripped painter lookups.
            let fetch_key = fetch_url.as_str().to_owned();
            if fetch_key != store_key {
                images.entry(fetch_key).or_insert(decoded);
            }
            continue;
        }
        // Not a raster: SVG markup is stored for the painter's external
        // `<use>`/`<image>` path, and its own external resources are
        // collected recursively (against this document's URL).
        if let Ok(text) = std::str::from_utf8(&bytes)
            && text.to_ascii_lowercase().contains("<svg")
        {
            let fetch_key = fetch_url.as_str().to_owned();
            external_svgs
                .entry(fetch_key)
                .or_insert_with(|| Arc::<str>::from(text));
            let parsed = parse_html(text);
            for href in collect_svg_resource_hrefs(&parsed) {
                enqueue_fetch(&mut queue, &mut seen, &fetch_url, &href);
            }
        }
    }
    (images, external_svgs)
}

fn collect_rule_urls(rules: &[Rule], out: &mut Vec<String>) {
    for rule in rules {
        match rule {
            Rule::Style(style_rule) => {
                for declaration in &style_rule.declarations {
                    collect_value_urls(&declaration.value, out);
                }
            }
            Rule::Media(media) => collect_rule_urls(&media.rules, out),
            Rule::Supports(supports) => collect_rule_urls(&supports.rules, out),
            Rule::Import(_) => {}
            // Font sources are fetched by `load_fonts`, never as images.
            Rule::FontFace(_) => {}
        }
    }
}

/// Fetch `@font-face` fonts declared in the page's stylesheets (inline
/// `<style>` blocks and linked sheets already carried in
/// `page.stylesheets`) and register the first usable source of each face
/// (`200`, within the byte budgets, decodable by fontdue) into a
/// per-render [`FontSet`] on top of the embedded fallback faces.
///
/// Sources resolve against the page URL. Limitation: a font URL inside
/// an external linked stylesheet should resolve against that sheet's URL;
/// stylesheets carry no base URL, so page-level plumbing would be needed
/// (see the report). `local(...)` sources are skipped (no local-font
/// store), formats fontdue cannot decode (e.g. WOFF2) fail registration
/// and the next source / the embedded faces are used.
async fn load_fonts(page: &Page, client: &HttpClient, viewport: Viewport) -> FontSet {
    let mut rules: Vec<FontFaceRule> = Vec::new();
    for sheet in &page.stylesheets {
        collect_font_face_rules(&sheet.rules, viewport, &mut rules);
    }

    let mut fonts = FontSet::default();
    let mut total_bytes = 0usize;
    'faces: for rule in rules.iter().take(MAX_FONT_FACES) {
        for src in &rule.srcs {
            let FontFaceSource::Url { url, .. } = src else {
                continue;
            };
            let raw = url.trim();
            if raw.is_empty() {
                continue;
            }
            let resolved = if raw.to_ascii_lowercase().starts_with("data:") {
                Url::parse(raw).ok()
            } else {
                page.url.join(raw).ok()
            };
            let Some(mut fetch_url) = resolved else {
                continue;
            };
            let _ = fetch_url.set_fragment(None);
            let bytes = if fetch_url.scheme() == "data" {
                decode_data_url(fetch_url.as_str())
            } else if matches!(fetch_url.scheme(), "http" | "https") {
                match Request::get(fetch_url.clone()).header("Accept", "font/*,*/*;q=0.1") {
                    Ok(request) => match client.fetch(request).await {
                        Ok(response) if response.status.is_success() => {
                            Some(response.body.to_vec())
                        }
                        Ok(response) => {
                            debug!("font {fetch_url}: HTTP {}", response.status.as_u16());
                            None
                        }
                        Err(error) => {
                            debug!("font {fetch_url}: {error}");
                            None
                        }
                    },
                    Err(_) => None,
                }
            } else {
                None
            };
            let Some(bytes) = bytes else {
                continue;
            };
            if bytes.len() > MAX_FONT_BYTES {
                debug!(
                    "font {} for {}: {} bytes exceeds per-face cap",
                    fetch_url,
                    rule.family,
                    bytes.len()
                );
                continue;
            }
            if total_bytes + bytes.len() > MAX_FONT_TOTAL_BYTES {
                debug!(
                    "font budget exhausted at {} ({} bytes)",
                    rule.family, total_bytes
                );
                break 'faces;
            }
            if fonts.register_face(&rule.family, rule.weight, rule.is_italic(), &bytes) {
                total_bytes += bytes.len();
                break; // first usable source wins for this face
            }
            debug!(
                "font {} for {}: undecodable, trying next source",
                fetch_url, rule.family
            );
        }
    }
    fonts
}

fn collect_font_face_rules(rules: &[Rule], viewport: Viewport, out: &mut Vec<FontFaceRule>) {
    for rule in rules {
        match rule {
            Rule::FontFace(face) => out.push(face.clone()),
            Rule::Media(media) => {
                if media.matches(viewport.width, viewport.height) {
                    collect_font_face_rules(&media.rules, viewport, out);
                }
            }
            // `@supports` gating is not evaluated for fonts (the cascade's
            // supports check is private); inner faces are collected.
            Rule::Supports(supports) => collect_font_face_rules(&supports.rules, viewport, out),
            Rule::Style(_) | Rule::Import(_) => {}
        }
    }
}

fn collect_value_urls(values: &[ComponentValue], out: &mut Vec<String>) {
    for value in values {
        if let Some(url) = crate::engine::css::values::parse_url(value) {
            out.push(url);
            continue;
        }
        if let ComponentValue::Function { args, .. } = value {
            collect_value_urls(args, out);
        }
    }
}

fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let comma = url.find(',')?;
    let meta = &url[..comma];
    let payload = &url[comma + 1..];
    if meta.to_ascii_lowercase().ends_with(";base64") {
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .ok()
    } else {
        Some(percent_decode(payload))
    }
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}
