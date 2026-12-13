//! Display-list-free painter that rasterizes the layout tree into an RGBA
//! canvas using fontdue for glyphs and the `image` crate for decoded images.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use image::{Rgba, RgbaImage, imageops};
use url::Url;

use crate::engine::css::values::BoxShadow;
use crate::engine::css::{
    BackgroundRepeat, BackgroundSizeMode, BorderStyle, Color, ComponentValue, ComputedStyle,
    FontStyle, Length, Overflow, Position, Rule, TextDecoration, Viewport, Visibility,
    parse_declaration_list, parse_stylesheet,
};
use crate::engine::dom::{Document, NodeData, NodeId, Specificity, matches_complex};
use crate::engine::html::parse_html;
use crate::engine::layout::{FragmentKind, LayoutBox, LayoutResult, LineBox, Rect};
use crate::engine::text::FontSet;

pub struct Painter<'a> {
    canvas: RgbaImage,
    fonts: &'a FontSet,
    images: &'a HashMap<String, Arc<RgbaImage>>,
    canvases: &'a HashMap<NodeId, RgbaImage>,
    document: &'a Document,
    base_url: Option<&'a Url>,
    viewport: Viewport,
    clip: Vec<Rect>,
    /// Depth in the box tree (0 for the root), used to skip rotating the
    /// root box itself.
    paint_depth: u32,
    /// Set while painting the offscreen clone of a rotated box so the clone
    /// root is not rotated a second time. Consumed by the next `paint_box`.
    suppress_rotation: bool,
    /// Set while painting `<clipPath>` contents into a clip mask: SVG
    /// shapes then fill solid white (their fill is ignored) and strokes
    /// are skipped, because only the filled geometry clips.
    svg_mask_mode: bool,
    /// Lazily-built `object-fit` values for `<video>` elements (see
    /// `video_object_fit`); `None` until the first video is painted.
    video_object_fits: Option<HashMap<NodeId, VideoObjectFit>>,
    /// Stack of current SVG viewport sizes in user units
    /// (`(width, height)`), pushed by `<svg>` roots and `<use>`-instantiated
    /// `<svg>`/`<symbol>` viewports. Percentage geometry resolves against
    /// the top entry (see `svg_number_pct` call sites).
    svg_viewports: Vec<(f32, f32)>,
    /// Fetched external SVG documents (for external `<use>`/`<image>`
    /// references), parsed once per render and keyed by resolved URL
    /// without fragment. Owned by the painter so `doc()` can return
    /// references into it while an external document is active.
    external_documents: Vec<ExternalSvgDocument>,
    /// Index into `external_documents` of the document currently being
    /// painted (external `<use>`/`<image>` content), or `None` for the
    /// main page document. A `Cell` so `&self` paint resolution can read
    /// the active document (`doc()`).
    active_external: Cell<Option<usize>>,
}

/// A fetched external SVG document plus the base URL its relative
/// references resolve against (its own fetch URL).
struct ExternalSvgDocument {
    /// Resolved URL without fragment; the lookup key.
    key: String,
    base_url: Option<Url>,
    document: Document,
}

/// Neutral dark colour painted inside a `<video>` content box when no
/// poster image is available, and behind a poster fitted with
/// `contain`/`none`/`scale-down` (the letterbox area). Real video
/// decoding (and hence controls/transport UI) is out of scope.
const VIDEO_FALLBACK: Color = Color::BLACK;

/// `object-fit` for a `<video>` poster. `ComputedStyle` has no
/// `object-fit` field (images paint stretched to their content box,
/// i.e. `fill`), so the painter resolves this itself from embedded
/// `<style>` rules and the inline `style` attribute; see
/// `video_object_fit`. The default is `Fill`, matching `<img>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VideoObjectFit {
    #[default]
    Fill,
    Contain,
    Cover,
    /// `object-fit: none`: intrinsic size, centred.
    Natural,
    /// `object-fit: scale-down`: like `none`, but never upscaled
    /// (equivalently the smaller of `none` and `contain`).
    ScaleDown,
}

impl VideoObjectFit {
    fn parse(keyword: &str) -> Option<Self> {
        match keyword.trim().to_ascii_lowercase().as_str() {
            "fill" => Some(Self::Fill),
            "contain" => Some(Self::Contain),
            "cover" => Some(Self::Cover),
            "none" => Some(Self::Natural),
            "scale-down" => Some(Self::ScaleDown),
            _ => None,
        }
    }

    fn from_values(values: &[ComponentValue]) -> Option<Self> {
        values.iter().find_map(|value| match value {
            ComponentValue::Ident(ident) => Self::parse(ident),
            _ => None,
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub fn paint_document(
    layout: &LayoutResult,
    fonts: &FontSet,
    images: &HashMap<String, Arc<RgbaImage>>,
    canvases: &HashMap<NodeId, RgbaImage>,
    document: &Document,
    base_url: Option<&Url>,
    width: u32,
    height: u32,
) -> RgbaImage {
    paint_document_with_external_svgs(
        layout,
        fonts,
        images,
        canvases,
        document,
        base_url,
        width,
        height,
        &HashMap::new(),
    )
}

/// Like [`paint_document`], plus fetched external SVG documents keyed by
/// resolved URL without fragment (collected by the render image pipeline
/// for external `<use>`/`<image>` references). Each document is parsed
/// once here and painted (synchronously, through the normal SVG painter)
/// when an external reference resolves to it.
#[allow(clippy::too_many_arguments)]
pub fn paint_document_with_external_svgs(
    layout: &LayoutResult,
    fonts: &FontSet,
    images: &HashMap<String, Arc<RgbaImage>>,
    canvases: &HashMap<NodeId, RgbaImage>,
    document: &Document,
    base_url: Option<&Url>,
    width: u32,
    height: u32,
    external_svgs: &HashMap<String, Arc<str>>,
) -> RgbaImage {
    let viewport = layout.viewport;
    let mut external_documents: Vec<ExternalSvgDocument> = external_svgs
        .iter()
        .map(|(key, text)| ExternalSvgDocument {
            key: key.clone(),
            base_url: Url::parse(key).ok(),
            document: parse_html(text),
        })
        .collect();
    // Deterministic order (hash-map iteration is not); lookups are by key.
    external_documents.sort_by(|a, b| a.key.cmp(&b.key));
    let mut painter = Painter {
        canvas: RgbaImage::from_pixel(width.max(1), height.max(1), Rgba([255, 255, 255, 255])),
        fonts,
        images,
        canvases,
        document,
        base_url,
        viewport,
        clip: Vec::new(),
        paint_depth: 0,
        suppress_rotation: false,
        svg_mask_mode: false,
        video_object_fits: None,
        svg_viewports: Vec::new(),
        external_documents,
        active_external: Cell::new(None),
    };

    painter.paint_page_background(&layout.root, viewport.width);
    painter.paint_box(&layout.root, 1.0);
    painter.canvas
}

impl<'a> Painter<'a> {
    /// The document whose elements are currently being painted: the main
    /// page document, or a fetched external SVG document while an
    /// external `<use>`/`<image>` reference to it is being painted.
    /// References resolved inside external content (gradients, clips,
    /// nested `<use>`/`<image>`) therefore scope to that document.
    fn doc(&self) -> &Document {
        match self.active_external.get() {
            Some(index) => &self.external_documents[index].document,
            None => self.document,
        }
    }

    /// Base URL for resolving references in the active document: an
    /// external document's own fetch URL, else the page URL.
    fn active_base_url(&self) -> Option<&Url> {
        match self.active_external.get() {
            Some(index) => self.external_documents[index]
                .base_url
                .as_ref()
                .or(self.base_url),
            None => self.base_url,
        }
    }

    /// Current SVG viewport size in user units (top of stack), falling
    /// back to the page viewport when no SVG viewport is active.
    fn svg_viewport_width(&self) -> f32 {
        self.svg_viewports
            .last()
            .map(|size| size.0)
            .unwrap_or(self.viewport.width)
    }

    fn svg_viewport_height(&self) -> f32 {
        self.svg_viewports
            .last()
            .map(|size| size.1)
            .unwrap_or(self.viewport.height)
    }

    /// Normalised diagonal viewport size, the percentage base for
    /// `<circle r>` per spec: `sqrt((w^2 + h^2) / 2)`.
    fn svg_viewport_diagonal(&self) -> f32 {
        let width = self.svg_viewport_width();
        let height = self.svg_viewport_height();
        ((width * width + height * height) / 2.0).sqrt()
    }

    /// Resolve an external reference (`url`, optionally with `#fragment`)
    /// to a fetched SVG document. Returns the document index and the
    /// fragment id, if any. The URL part is matched against stored keys
    /// as-is, then resolved against the active document's base URL
    /// (mirroring `lookup_image`).
    fn external_document_index(&self, url: &str) -> Option<(usize, Option<String>)> {
        let url = url.trim();
        let (url_part, fragment) = match url.split_once('#') {
            Some((part, frag)) => (
                part,
                if frag.trim().is_empty() {
                    None
                } else {
                    Some(frag.trim().to_owned())
                },
            ),
            None => (url, None),
        };
        if url_part.is_empty() {
            return None;
        }
        let mut candidates: Vec<String> = vec![url_part.to_owned()];
        if let Some(base) = self.active_base_url()
            && let Ok(resolved) = base.join(url_part)
        {
            candidates.push(resolved.as_str().to_owned());
        }
        for candidate in &candidates {
            if let Some(index) = self
                .external_documents
                .iter()
                .position(|doc| &doc.key == candidate)
            {
                return Some((index, fragment));
            }
        }
        None
    }

    fn paint_page_background(&mut self, root: &LayoutBox, width: f32) {
        let mut background = Color::WHITE;
        if root.style.background_color.a > 0 {
            background = root.style.background_color;
        }
        // CSS background propagation: the body background is used for the
        // canvas when the root background is transparent.
        if root.style.background_color.a == 0
            && let Some(body) = root
                .children
                .iter()
                .find(|child| child.style.display == crate::engine::css::Display::Block)
            && body.style.background_color.a > 0
        {
            background = body.style.background_color;
        }
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: width.max(self.canvas.width() as f32),
            height: self.canvas.height() as f32,
        };
        self.fill_rect(rect, background, 1.0);
    }

    fn paint_box(&mut self, box_: &LayoutBox, opacity: f32) {
        let depth = self.paint_depth;
        self.paint_depth += 1;
        self.paint_box_inner(box_, opacity, depth);
        self.paint_depth -= 1;
    }

    fn paint_box_inner(&mut self, box_: &LayoutBox, inherited_opacity: f32, depth: u32) {
        // Consumed unconditionally so a hidden/transparent offscreen clone
        // cannot leak suppression into the next sibling.
        let suppressed = std::mem::take(&mut self.suppress_rotation);
        if box_.style.visibility == Visibility::Hidden {
            return;
        }
        let opacity = inherited_opacity * box_.style.opacity;
        if opacity <= 0.001 {
            return;
        }

        // `rotate()` is a paint-time effect (it must not affect layout):
        // paint the whole subtree into an offscreen buffer and blit it
        // rotated about the box centre. Translate/scale from the same
        // transform were already applied to layout rects in
        // `apply_transforms`, so rotation is about the translated centre.
        // The root box is never rotated.
        if !suppressed
            && depth > 0
            && let Some(angle_deg) = rotation_degrees(box_)
            && self.paint_rotated_box(box_, inherited_opacity, angle_deg)
        {
            return;
        }

        self.paint_box_contents(box_, opacity);
    }

    fn paint_box_contents(&mut self, box_: &LayoutBox, opacity: f32) {
        let radius = resolve_radius(box_, self.viewport);

        // Outer box shadows are painted below the element's own background,
        // outside its overflow clip (ancestor clips still apply).
        self.paint_box_shadows(box_.rect, radius, &box_.style, opacity, false);

        let clipped = box_.style.overflow == Overflow::Hidden
            || box_.style.overflow == Overflow::Scroll
            || box_.style.overflow == Overflow::Auto;
        if clipped {
            let clip = self.effective_clip().unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                width: self.canvas.width() as f32,
                height: self.canvas.height() as f32,
            });
            self.clip.push(clip.intersection(&box_.padding_box()));
        }

        if radius > 0.5 {
            if box_.style.background_color.a > 0 {
                self.fill_rounded_rect(box_.rect, radius, box_.style.background_color, opacity);
            }
            self.paint_background_image(box_, opacity);
            self.paint_rounded_borders(box_, radius, opacity);
        } else {
            if box_.style.background_color.a > 0 {
                self.fill_rect(box_.rect, box_.style.background_color, opacity);
            }
            self.paint_background_image(box_, opacity);
            self.paint_borders(box_, opacity);
        }

        // Inset shadows are clipped inside the border box and painted above
        // the background/borders but below content.
        self.paint_box_shadows(box_.rect, radius, &box_.style, opacity, true);

        if box_.kind == crate::engine::layout::BoxKind::Replaced {
            let tag = box_
                .node
                .and_then(|node| self.doc().tag_name(node))
                .unwrap_or("");
            if tag == "svg" {
                if let Some(node) = box_.node {
                    self.paint_svg(node, box_, opacity);
                }
            } else if tag == "canvas" {
                if let Some(node) = box_.node
                    && let Some(image) = self.canvases.get(&node)
                {
                    let dest = Rect {
                        x: box_.content_x(),
                        y: box_.content_y(),
                        width: box_.content_width(),
                        height: box_.content_height,
                    };
                    self.draw_image(image, dest, opacity);
                }
            } else if tag == "video" {
                self.paint_video(box_, opacity);
            } else if let Some(image_url) = &box_.image
                && let Some(image) = self.lookup_image(image_url)
            {
                let dest = Rect {
                    x: box_.content_x(),
                    y: box_.content_y(),
                    width: box_.content_width(),
                    height: box_.content_height,
                };
                self.draw_image(&image, dest, opacity);
            } else if let Some(text) = &box_.text
                && !text.is_empty()
            {
                self.paint_replaced_text(box_, text, opacity);
            }
        }

        for line in &box_.lines {
            self.paint_line(line, &box_.atomics, opacity);
        }

        let mut children: Vec<&LayoutBox> = box_.children.iter().collect();
        children.sort_by_key(|child| {
            let positioned = matches!(
                child.style.position,
                Position::Relative | Position::Absolute | Position::Fixed | Position::Sticky
            );
            let group = if !positioned {
                0
            } else if child.style.z_index < 0 {
                -1
            } else {
                1
            };
            (group, child.style.z_index)
        });
        for child in children {
            self.paint_box(child, opacity);
        }

        if clipped {
            self.clip.pop();
        }
    }

    /// Paint one class (outer or inset) of `box-shadow` layers for a rect.
    /// Layers are painted in reverse declaration order so the first layer
    /// ends up on top, per CSS.
    fn paint_box_shadows(
        &mut self,
        rect: Rect,
        radius: f32,
        style: &ComputedStyle,
        opacity: f32,
        inset_pass: bool,
    ) {
        if style.box_shadows.is_empty() || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        for shadow in style.box_shadows.iter().rev() {
            if shadow.inset != inset_pass {
                continue;
            }
            self.paint_one_shadow(rect, radius, shadow, style, opacity);
        }
    }

    /// Paint a single shadow layer using a signed-distance falloff around
    /// the (rounded) shadow shape. This approximates the Gaussian blur with
    /// a smoothstep over the blur radius: coverage is 1 well inside the
    /// shape, 0 well outside it, and transitions across the shape edge.
    /// Blur radii are clamped to 256px (a conservative approximation).
    fn paint_one_shadow(
        &mut self,
        rect: Rect,
        radius: f32,
        shadow: &BoxShadow,
        style: &ComputedStyle,
        opacity: f32,
    ) {
        let offset_x = shadow_length_px(shadow.offset_x, style, self.viewport);
        let offset_y = shadow_length_px(shadow.offset_y, style, self.viewport);
        let blur = shadow_length_px(shadow.blur_radius, style, self.viewport)
            .max(0.0)
            .min(256.0);
        let spread = shadow_length_px(shadow.spread_radius, style, self.viewport);
        let color = shadow.color.resolve(style.color);
        let base_alpha = (color.a as f32 / 255.0) * opacity;
        if base_alpha <= 0.001 {
            return;
        }
        let inset = shadow.inset;
        // For an inset shadow the shape is the border box shrunk by a
        // positive spread (so `inset 0 0 0 10px` frames the inside edges);
        // for an outer shadow it is expanded by the spread. The corner
        // radius grows/shrinks with the spread in both cases.
        let (shape, shape_radius) = if inset {
            (
                Rect {
                    x: rect.x + offset_x + spread,
                    y: rect.y + offset_y + spread,
                    width: rect.width - 2.0 * spread,
                    height: rect.height - 2.0 * spread,
                },
                (radius - spread).max(0.0),
            )
        } else {
            (
                Rect {
                    x: rect.x + offset_x - spread,
                    y: rect.y + offset_y - spread,
                    width: rect.width + 2.0 * spread,
                    height: rect.height + 2.0 * spread,
                },
                (radius + spread).max(0.0),
            )
        };
        if shape.width <= 0.0 || shape.height <= 0.0 {
            return;
        }
        let canvas_rect = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        };
        let clip = self.effective_clip().unwrap_or(canvas_rect);
        let mut region = if inset {
            rect.intersection(&clip)
        } else {
            Rect {
                x: shape.x - blur,
                y: shape.y - blur,
                width: shape.width + 2.0 * blur,
                height: shape.height + 2.0 * blur,
            }
            .intersection(&clip)
        };
        region = region.intersection(&canvas_rect);
        if region.width <= 0.0 || region.height <= 0.0 {
            return;
        }
        let x0 = region.x.floor().max(0.0) as u32;
        let y0 = region.y.floor().max(0.0) as u32;
        let x1 = region.right().ceil().min(canvas_rect.width) as u32;
        let y1 = region.bottom().ceil().min(canvas_rect.height) as u32;
        let src = [color.r, color.g, color.b];
        for y in y0..y1 {
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                let border_sd = rounded_rect_sdf(px, py, rect, radius);
                let coverage = shadow_coverage(rounded_rect_sdf(px, py, shape, shape_radius), blur);
                let factor = if inset {
                    // Visible only inside the border box, and only where the
                    // (blurred) shadow shape does not cover.
                    if border_sd > 0.0 {
                        continue;
                    }
                    1.0 - coverage
                } else {
                    // Outer shadows are clipped away under the border box
                    // (the element's own background paints over this area
                    // when opaque; transparent backgrounds must not show it).
                    if border_sd <= 0.0 {
                        continue;
                    }
                    coverage
                };
                let alpha = base_alpha * factor;
                if alpha <= 0.001 {
                    continue;
                }
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(pixel, src, alpha);
            }
        }
    }

    /// Paint a rotated box by rendering its (cloned, shifted) subtree into
    /// an offscreen buffer and blitting it with an inverse rotation about
    /// the box centre (nearest neighbour). Returns `false` without painting
    /// when the offscreen buffer would be unreasonably large, so the caller
    /// falls back to unrotated painting.
    fn paint_rotated_box(
        &mut self,
        box_: &LayoutBox,
        inherited_opacity: f32,
        angle_deg: f32,
    ) -> bool {
        let rect = box_.rect;
        // Reserve room in the buffer for outer shadows, which paint outside
        // the border box but rotate together with the element.
        let (pad_left, pad_top, pad_right, pad_bottom) = self.shadow_padding(box_);
        let temp_width = (rect.width + pad_left + pad_right).ceil().max(1.0) as u32;
        let temp_height = (rect.height + pad_top + pad_bottom).ceil().max(1.0) as u32;
        const MAX_TEMP_PIXELS: u64 = 24_000_000;
        if (temp_width as u64) * (temp_height as u64) > MAX_TEMP_PIXELS {
            return false;
        }
        let mut clone = box_.clone();
        shift_layout_box(&mut clone, pad_left - rect.x, pad_top - rect.y);

        let saved_clip = std::mem::take(&mut self.clip);
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(temp_width, temp_height, Rgba([0, 0, 0, 0])),
        );
        self.suppress_rotation = true;
        self.paint_box(&clone, inherited_opacity);
        let temp = std::mem::replace(&mut self.canvas, saved_canvas);
        self.clip = saved_clip;

        let theta = angle_deg.to_radians();
        let (sin, cos) = theta.sin_cos();
        let centre = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        // Axis-aligned bounds of the rotated rect.
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for corner_x in [-rect.width / 2.0, rect.width / 2.0] {
            for corner_y in [-rect.height / 2.0, rect.height / 2.0] {
                let x = centre.0 + corner_x * cos - corner_y * sin;
                let y = centre.1 + corner_x * sin + corner_y * cos;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
        let canvas_rect = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        };
        let bounds = Rect {
            x: min_x,
            y: min_y,
            width: max_x - min_x,
            height: max_y - min_y,
        }
        .intersection(&self.effective_clip().unwrap_or(canvas_rect))
        .intersection(&canvas_rect);
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return true;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(canvas_rect.width) as u32;
        let y1 = bounds.bottom().ceil().min(canvas_rect.height) as u32;
        let temp_centre = (pad_left + rect.width / 2.0, pad_top + rect.height / 2.0);
        for y in y0..y1 {
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - centre.0;
                let dy = y as f32 + 0.5 - centre.1;
                // Inverse rotation into the unrotated buffer.
                let src_x = temp_centre.0 + dx * cos + dy * sin;
                let src_y = temp_centre.1 - dx * sin + dy * cos;
                let ix = src_x.floor();
                let iy = src_y.floor();
                if ix < 0.0 || iy < 0.0 || ix >= temp_width as f32 || iy >= temp_height as f32 {
                    continue;
                }
                let source = temp.get_pixel(ix as u32, iy as u32);
                if source[3] == 0 {
                    continue;
                }
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(
                    pixel,
                    [source[0], source[1], source[2]],
                    source[3] as f32 / 255.0,
                );
            }
        }
        true
    }

    /// How far outer shadow layers extend beyond each side of the border
    /// box; used to size the rotation offscreen buffer.
    fn shadow_padding(&self, box_: &LayoutBox) -> (f32, f32, f32, f32) {
        let (mut left, mut top, mut right, mut bottom): (f32, f32, f32, f32) = (0.0, 0.0, 0.0, 0.0);
        for shadow in &box_.style.box_shadows {
            if shadow.inset {
                continue;
            }
            let style = &box_.style;
            let offset_x = shadow_length_px(shadow.offset_x, style, self.viewport);
            let offset_y = shadow_length_px(shadow.offset_y, style, self.viewport);
            let blur = shadow_length_px(shadow.blur_radius, style, self.viewport)
                .max(0.0)
                .min(256.0);
            let spread = shadow_length_px(shadow.spread_radius, style, self.viewport);
            right = right.max(offset_x + spread + blur);
            left = left.max(-offset_x + spread + blur);
            bottom = bottom.max(offset_y + spread + blur);
            top = top.max(-offset_y + spread + blur);
        }
        (left.max(0.0), top.max(0.0), right.max(0.0), bottom.max(0.0))
    }

    fn paint_line(&mut self, line: &LineBox, atomics: &[LayoutBox], opacity: f32) {
        for fragment in &line.fragments {
            match &fragment.kind {
                FragmentKind::Space => {}
                FragmentKind::Atomic(index) => {
                    if let Some(atomic) = atomics.get(*index) {
                        self.paint_box(atomic, opacity);
                    }
                }
                FragmentKind::Text(text) => {
                    let style = &fragment.style;
                    // Inline elements are fragments rather than boxes; paint
                    // their box shadows around the fragment rect.
                    let fragment_rect = Rect {
                        x: fragment.x,
                        y: line.y,
                        width: fragment.width,
                        height: line.height,
                    };
                    let fragment_radius = radius_for_style(style, fragment_rect, self.viewport);
                    self.paint_box_shadows(fragment_rect, fragment_radius, style, opacity, false);
                    if style.background_color.a > 0 {
                        self.fill_rect(fragment_rect, style.background_color, opacity);
                    }
                    self.paint_box_shadows(fragment_rect, fragment_radius, style, opacity, true);
                    self.draw_text(text, fragment.x, line.baseline, style, opacity);
                    match style.text_decoration {
                        TextDecoration::Underline => {
                            self.fill_rect(
                                Rect {
                                    x: fragment.x,
                                    y: line.baseline + 2.0,
                                    width: fragment.width,
                                    height: (style.font_size * 0.06).max(1.0),
                                },
                                style.color,
                                opacity,
                            );
                        }
                        TextDecoration::LineThrough => {
                            self.fill_rect(
                                Rect {
                                    x: fragment.x,
                                    y: line.baseline - style.font_size * 0.32,
                                    width: fragment.width,
                                    height: (style.font_size * 0.06).max(1.0),
                                },
                                style.color,
                                opacity,
                            );
                        }
                        TextDecoration::None => {}
                    }
                }
            }
        }
    }

    fn paint_background_image(&mut self, box_: &LayoutBox, opacity: f32) {
        let Some(url) = &box_.style.background_image else {
            return;
        };
        let Some(image) = self.lookup_image(url) else {
            return;
        };
        let origin = box_.padding_box();
        if origin.width <= 0.0 || origin.height <= 0.0 {
            return;
        }
        let intrinsic_width = image.width() as f32;
        let intrinsic_height = image.height() as f32;
        if intrinsic_width <= 0.0 || intrinsic_height <= 0.0 {
            return;
        }
        let style = &box_.style;
        let size = style.background_size;
        let (tile_width, tile_height) = match size.mode {
            BackgroundSizeMode::Cover | BackgroundSizeMode::Contain => {
                let scale_x = origin.width / intrinsic_width;
                let scale_y = origin.height / intrinsic_height;
                let scale = if size.mode == BackgroundSizeMode::Cover {
                    scale_x.max(scale_y)
                } else {
                    scale_x.min(scale_y)
                };
                (intrinsic_width * scale, intrinsic_height * scale)
            }
            BackgroundSizeMode::Auto => (intrinsic_width, intrinsic_height),
            BackgroundSizeMode::Explicit => {
                let width = if size.width.is_auto() {
                    None
                } else {
                    size.width.resolve(
                        style.font_size,
                        style.font_size,
                        self.viewport,
                        origin.width,
                    )
                };
                let height = if size.height.is_auto() {
                    None
                } else {
                    size.height.resolve(
                        style.font_size,
                        style.font_size,
                        self.viewport,
                        origin.height,
                    )
                };
                match (width, height) {
                    (Some(width), Some(height)) => (width, height),
                    (Some(width), None) => (width, width * intrinsic_height / intrinsic_width),
                    (None, Some(height)) => (height * intrinsic_width / intrinsic_height, height),
                    (None, None) => (intrinsic_width, intrinsic_height),
                }
            }
        };
        if tile_width <= 0.0 || tile_height <= 0.0 {
            return;
        }

        let position_x = style
            .background_position
            .0
            .resolve(
                style.font_size,
                style.font_size,
                self.viewport,
                origin.width - tile_width,
            )
            .unwrap_or(0.0);
        let position_y = style
            .background_position
            .1
            .resolve(
                style.font_size,
                style.font_size,
                self.viewport,
                origin.height - tile_height,
            )
            .unwrap_or(0.0);
        let base_x = origin.x + position_x;
        let base_y = origin.y + position_y;

        let clip = self
            .effective_clip()
            .map(|clip| clip.intersection(&box_.rect))
            .unwrap_or(box_.rect);
        if clip.width <= 0.0 || clip.height <= 0.0 {
            return;
        }

        let repeat_x = matches!(
            style.background_repeat,
            BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX
        );
        let repeat_y = matches!(
            style.background_repeat,
            BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY
        );

        let tile_px_width = tile_width.round().max(1.0) as u32;
        let tile_px_height = tile_height.round().max(1.0) as u32;
        let scaled = if image.width() == tile_px_width && image.height() == tile_px_height {
            (*image).clone()
        } else {
            imageops::resize(
                image.as_ref(),
                tile_px_width,
                tile_px_height,
                imageops::FilterType::Triangle,
            )
        };

        let mut start_x = base_x;
        let mut start_y = base_y;
        if repeat_x && tile_width > 0.0 {
            let shift = ((start_x - clip.x) / tile_width).ceil();
            start_x -= shift * tile_width;
        }
        if repeat_y && tile_height > 0.0 {
            let shift = ((start_y - clip.y) / tile_height).ceil();
            start_y -= shift * tile_height;
        }

        let max_tiles = 4096usize;
        let mut drawn = 0usize;
        let mut y = start_y;
        loop {
            if y >= clip.bottom() || drawn >= max_tiles {
                break;
            }
            let mut x = start_x;
            loop {
                if x >= clip.right() || drawn >= max_tiles {
                    break;
                }
                if x + tile_width > clip.x && y + tile_height > clip.y {
                    self.blit_image(&scaled, x, y, opacity);
                    drawn += 1;
                }
                if !repeat_x {
                    break;
                }
                x += tile_width;
            }
            if !repeat_y {
                break;
            }
            y += tile_height;
        }
    }

    fn fill_rounded_rect(&mut self, rect: Rect, radius: f32, color: Color, opacity: f32) {
        let alpha = (color.a as f32 / 255.0) * opacity;
        if alpha <= 0.0 || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let clip = self.effective_clip().unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        let bounds = rect.intersection(&clip).intersection(&Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(self.canvas.width() as f32) as u32;
        let y1 = bounds.bottom().ceil().min(self.canvas.height() as f32) as u32;
        let src = [color.r, color.g, color.b];
        for y in y0..y1 {
            for x in x0..x1 {
                if !rounded_contains(rect, radius, x as f32 + 0.5, y as f32 + 0.5) {
                    continue;
                }
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(pixel, src, alpha);
            }
        }
    }

    fn paint_rounded_borders(&mut self, box_: &LayoutBox, radius: f32, opacity: f32) {
        let b = box_.border;
        let styles = [
            box_.style.border_style.top,
            box_.style.border_style.right,
            box_.style.border_style.bottom,
            box_.style.border_style.left,
        ];
        if styles.iter().all(|style| *style == BorderStyle::None)
            || (b.top <= 0.0 && b.right <= 0.0 && b.bottom <= 0.0 && b.left <= 0.0)
        {
            return;
        }
        let rect = box_.rect;
        let inner = Rect {
            x: rect.x + b.left,
            y: rect.y + b.top,
            width: (rect.width - b.left - b.right).max(0.0),
            height: (rect.height - b.top - b.bottom).max(0.0),
        };
        let inner_radius = (radius - b.top.max(b.right).max(b.bottom).max(b.left)).max(0.0);
        let colors = [
            box_.style.border_color.top,
            box_.style.border_color.right,
            box_.style.border_color.bottom,
            box_.style.border_color.left,
        ];
        let uniform_color = colors.iter().all(|color| *color == colors[0]);
        let clip = self.effective_clip().unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        let bounds = rect.intersection(&clip).intersection(&Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(self.canvas.width() as f32) as u32;
        let y1 = bounds.bottom().ceil().min(self.canvas.height() as f32) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                if !rounded_contains(rect, radius, px, py)
                    || rounded_contains(inner, inner_radius, px, py)
                {
                    continue;
                }
                let color = if uniform_color {
                    colors[0]
                } else {
                    let distances = [
                        py - rect.y,
                        rect.right() - px,
                        rect.bottom() - py,
                        px - rect.x,
                    ];
                    let mut nearest = 0usize;
                    for (index, distance) in distances.iter().enumerate() {
                        if *distance < distances[nearest] {
                            nearest = index;
                        }
                    }
                    colors[nearest]
                };
                let alpha = (color.a as f32 / 255.0) * opacity;
                if alpha <= 0.0 {
                    continue;
                }
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(pixel, [color.r, color.g, color.b], alpha);
            }
        }
    }

    fn paint_replaced_text(&mut self, box_: &LayoutBox, text: &str, opacity: f32) {
        let content = Rect {
            x: box_.content_x(),
            y: box_.content_y(),
            width: box_.content_width(),
            height: box_.content_height,
        };
        if content.width <= 0.0 || content.height <= 0.0 {
            return;
        }
        let previous = self.effective_clip();
        let clip = previous.unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        self.clip.push(clip.intersection(&content));
        let ascent = self.fonts.ascent(&box_.style);
        let descent = self.fonts.descent(&box_.style);
        let line_height = box_.style.line_height.max(ascent + descent);
        let offset = ((line_height - (ascent + descent)) / 2.0).max(0.0);
        for (index, line) in text.split('\n').enumerate() {
            let baseline = content.y + index as f32 * line_height + offset + ascent;
            if baseline - ascent > content.bottom() {
                break;
            }
            self.draw_text(line, content.x, baseline, &box_.style, opacity);
        }
        self.clip.pop();
    }

    /// Paint a `<video>` replaced box. Real video decoding is out of
    /// scope (the `src` is ignored and no controls are fabricated):
    /// the `poster` still, when it was collected by `load_images` and
    /// decoded, is painted into the content box; otherwise the whole
    /// content box is the neutral dark `VIDEO_FALLBACK` colour. The
    /// fallback is also painted behind a fitted poster, so the
    /// letterbox area of `contain`/`none`/`scale-down` is that colour
    /// rather than whatever happens to be underneath the element.
    /// An empty/missing/invalid `poster` simply leaves the fallback;
    /// `object-position` is not honoured (fitting is centred).
    fn paint_video(&mut self, box_: &LayoutBox, opacity: f32) {
        let content = Rect {
            x: box_.content_x(),
            y: box_.content_y(),
            width: box_.content_width(),
            height: box_.content_height,
        };
        if content.width <= 0.0 || content.height <= 0.0 {
            return;
        }
        self.fill_rect(content, VIDEO_FALLBACK, opacity);

        // `lookup_image` resolves a relative poster against the page
        // URL exactly as `load_images` did when it stored the decoded
        // image, so the resolved keys line up. `box_.image` is only a
        // defensive fallback (layout does not set it for video today).
        let poster = box_
            .node
            .and_then(|node| self.doc().get_attribute(node, "poster"))
            .map(str::to_owned)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| box_.image.clone());
        let Some(image) = poster.as_deref().and_then(|url| self.lookup_image(url)) else {
            return;
        };
        if image.width() == 0 || image.height() == 0 {
            return;
        }
        let fit = match box_.node {
            Some(node) => self.video_object_fit(node),
            None => VideoObjectFit::Fill,
        };
        let dest =
            Self::video_fitted_rect(content, image.width() as f32, image.height() as f32, fit);
        // Clip `cover` (and oversized `none`) overflow to the content
        // box; `draw_image`/`blit_image` only honour `effective_clip`.
        let clip = self
            .effective_clip()
            .unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                width: self.canvas.width() as f32,
                height: self.canvas.height() as f32,
            })
            .intersection(&content);
        self.clip.push(clip);
        self.draw_image(&image, dest, opacity);
        self.clip.pop();
    }

    fn video_fitted_rect(
        content: Rect,
        intrinsic_width: f32,
        intrinsic_height: f32,
        fit: VideoObjectFit,
    ) -> Rect {
        let (width, height) = match fit {
            // Same stretched-to-content-box behaviour as `<img>`.
            VideoObjectFit::Fill => (content.width, content.height),
            VideoObjectFit::Contain => {
                let scale =
                    (content.width / intrinsic_width).min(content.height / intrinsic_height);
                (intrinsic_width * scale, intrinsic_height * scale)
            }
            VideoObjectFit::Cover => {
                let scale =
                    (content.width / intrinsic_width).max(content.height / intrinsic_height);
                (intrinsic_width * scale, intrinsic_height * scale)
            }
            VideoObjectFit::Natural => (intrinsic_width, intrinsic_height),
            VideoObjectFit::ScaleDown => {
                let scale = (content.width / intrinsic_width)
                    .min(content.height / intrinsic_height)
                    .min(1.0);
                (intrinsic_width * scale, intrinsic_height * scale)
            }
        };
        Rect {
            x: content.x + (content.width - width) / 2.0,
            y: content.y + (content.height - height) / 2.0,
            width: width.max(0.0),
            height: height.max(0.0),
        }
    }

    /// Resolve `object-fit` for a video element. `ComputedStyle` has no
    /// such field, so this reuses the real CSS parser/matcher over the
    /// document's embedded `<style>` elements (in document order, by
    /// specificity), with the inline `style` attribute winning last.
    /// Externally linked stylesheets are not visible to the painter
    /// and `var()` in the value is not substituted; both fall back to
    /// the `<img>` default (`fill`). `@media` rules are evaluated
    /// against the viewport; `@supports` rules are taken unconditionally.
    fn video_object_fit(&mut self, node: NodeId) -> VideoObjectFit {
        if self.video_object_fits.is_none() {
            self.video_object_fits = Some(self.build_video_object_fits());
        }
        self.video_object_fits
            .as_ref()
            .and_then(|fits| fits.get(&node))
            .copied()
            .unwrap_or_default()
    }

    fn build_video_object_fits(&self) -> HashMap<NodeId, VideoObjectFit> {
        let all = self.doc().descendants(self.doc().document_node());
        let videos: Vec<NodeId> = all
            .iter()
            .copied()
            .filter(|id| self.doc().tag_name(*id) == Some("video"))
            .collect();
        // (important, origin, specificity, source order) per video.
        type Priority = (u8, u8, Specificity, u64);
        let mut winners: HashMap<NodeId, (Priority, VideoObjectFit)> = HashMap::new();
        let mut order = 0u64;
        for id in &all {
            if self.doc().tag_name(*id) == Some("style") {
                let sheet = parse_stylesheet(&self.doc().text_content(*id));
                self.collect_video_object_fits(&sheet.rules, &videos, &mut winners, &mut order);
            }
        }
        let mut fits: HashMap<NodeId, VideoObjectFit> = winners
            .into_iter()
            .map(|(id, (_, fit))| (id, fit))
            .collect();
        for video in &videos {
            if let Some(style) = self.doc().get_attribute(*video, "style") {
                let mut inline = None;
                for declaration in parse_declaration_list(style) {
                    if declaration.name.eq_ignore_ascii_case("object-fit")
                        && let Some(fit) = VideoObjectFit::from_values(&declaration.value)
                    {
                        inline = Some(fit);
                    }
                }
                if let Some(fit) = inline {
                    fits.insert(*video, fit);
                }
            }
        }
        fits
    }

    fn collect_video_object_fits(
        &self,
        rules: &[Rule],
        videos: &[NodeId],
        winners: &mut HashMap<NodeId, ((u8, u8, Specificity, u64), VideoObjectFit)>,
        order: &mut u64,
    ) {
        for rule in rules {
            match rule {
                Rule::Style(style_rule) => {
                    for declaration in &style_rule.declarations {
                        *order += 1;
                        if !declaration.name.eq_ignore_ascii_case("object-fit") {
                            continue;
                        }
                        let Some(fit) = VideoObjectFit::from_values(&declaration.value) else {
                            continue;
                        };
                        for video in videos {
                            let specificity = style_rule
                                .selectors
                                .iter()
                                .filter(|selector| matches_complex(self.doc(), *video, selector))
                                .map(|selector| selector.specificity())
                                .max();
                            let Some(specificity) = specificity else {
                                continue;
                            };
                            let priority =
                                (u8::from(declaration.important), 1, specificity, *order);
                            let replace = match winners.get(video) {
                                Some((existing, _)) => priority >= *existing,
                                None => true,
                            };
                            if replace {
                                winners.insert(*video, (priority, fit));
                            }
                        }
                    }
                }
                Rule::Media(media) => {
                    if media.matches(self.viewport.width, self.viewport.height) {
                        self.collect_video_object_fits(&media.rules, videos, winners, order);
                    }
                }
                Rule::Supports(supports) => {
                    self.collect_video_object_fits(&supports.rules, videos, winners, order);
                }
                Rule::Import(_) | Rule::FontFace(_) => {}
            }
        }
    }

    fn paint_borders(&mut self, box_: &LayoutBox, opacity: f32) {
        let b = box_.border;
        let r = box_.rect;
        let edges = [
            (
                b.top,
                Rect {
                    x: r.x,
                    y: r.y,
                    width: r.width,
                    height: b.top,
                },
                box_.style.border_color.top,
                box_.style.border_style.top,
                true,
            ),
            (
                b.bottom,
                Rect {
                    x: r.x,
                    y: r.bottom() - b.bottom,
                    width: r.width,
                    height: b.bottom,
                },
                box_.style.border_color.bottom,
                box_.style.border_style.bottom,
                true,
            ),
            (
                b.left,
                Rect {
                    x: r.x,
                    y: r.y + b.top,
                    width: b.left,
                    height: (r.height - b.top - b.bottom).max(0.0),
                },
                box_.style.border_color.left,
                box_.style.border_style.left,
                false,
            ),
            (
                b.right,
                Rect {
                    x: r.right() - b.right,
                    y: r.y + b.top,
                    width: b.right,
                    height: (r.height - b.top - b.bottom).max(0.0),
                },
                box_.style.border_color.right,
                box_.style.border_style.right,
                false,
            ),
        ];
        for (width, rect, color, style, horizontal) in edges {
            if width > 0.0 {
                self.paint_edge(rect, horizontal, width, style, color, opacity);
            }
        }
    }

    fn paint_edge(
        &mut self,
        rect: Rect,
        horizontal: bool,
        width: f32,
        style: BorderStyle,
        color: Color,
        opacity: f32,
    ) {
        match style {
            BorderStyle::None => {}
            BorderStyle::Solid => self.fill_rect(rect, color, opacity),
            BorderStyle::Double => {
                let line = (width / 3.0).max(1.0);
                if horizontal {
                    self.fill_rect(
                        Rect {
                            height: line,
                            ..rect
                        },
                        color,
                        opacity,
                    );
                    self.fill_rect(
                        Rect {
                            y: rect.bottom() - line,
                            height: line,
                            ..rect
                        },
                        color,
                        opacity,
                    );
                } else {
                    self.fill_rect(
                        Rect {
                            width: line,
                            ..rect
                        },
                        color,
                        opacity,
                    );
                    self.fill_rect(
                        Rect {
                            x: rect.right() - line,
                            width: line,
                            ..rect
                        },
                        color,
                        opacity,
                    );
                }
            }
            BorderStyle::Dashed | BorderStyle::Dotted => {
                let (dash, gap) = if style == BorderStyle::Dashed {
                    ((width * 2.5).max(2.0), (width * 1.5).max(2.0))
                } else {
                    (width.max(1.0), width.max(1.0))
                };
                let length = if horizontal { rect.width } else { rect.height };
                let mut offset = 0.0f32;
                while offset < length {
                    let segment = dash.min(length - offset);
                    let segment_rect = if horizontal {
                        Rect {
                            x: rect.x + offset,
                            width: segment,
                            ..rect
                        }
                    } else {
                        Rect {
                            y: rect.y + offset,
                            height: segment,
                            ..rect
                        }
                    };
                    self.fill_rect(segment_rect, color, opacity);
                    offset += dash + gap;
                }
            }
        }
    }

    fn effective_clip(&self) -> Option<Rect> {
        self.clip.iter().copied().reduce(|a, b| a.intersection(&b))
    }

    fn fill_rect(&mut self, rect: Rect, color: Color, opacity: f32) {
        let alpha = (color.a as f32 / 255.0) * opacity;
        if alpha <= 0.0 || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let bounds = match self.effective_clip() {
            Some(clip) => rect.intersection(&clip),
            None => rect,
        };
        let bounds = bounds.intersection(&Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = (bounds.right().ceil()).min(self.canvas.width() as f32) as u32;
        let y1 = (bounds.bottom().ceil()).min(self.canvas.height() as f32) as u32;
        let src = [color.r, color.g, color.b];
        for y in y0..y1 {
            for x in x0..x1 {
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(pixel, src, alpha);
            }
        }
    }

    fn paint_svg(&mut self, node: NodeId, box_: &LayoutBox, opacity: f32) {
        let content = Rect {
            x: box_.content_x(),
            y: box_.content_y(),
            width: box_.content_width(),
            height: box_.content_height,
        };
        if content.width <= 0.0 || content.height <= 0.0 {
            return;
        }
        let view_box = self.doc()
            .get_attribute(node, "viewBox")
            .and_then(parse_view_box);
        let transform = match view_box {
            Some(view_box) => {
                SvgTransform::identity(content.x, content.y).combine(&svg_viewport_transform(
                    view_box,
                    content.width,
                    content.height,
                    self.doc().get_attribute(node, "preserveAspectRatio"),
                ))
            }
            None => SvgTransform::identity(content.x, content.y),
        };
        let style = self.svg_style(node, &SvgStyle::default());
        // Percentage geometry base for this viewport, in user units:
        // the viewBox size when a viewBox is present, otherwise the
        // laid-out content size (user units are page units then, as the
        // transform above is a pure translation). Nested `<svg>`
        // elements do not establish a new viewport here (pre-existing
        // painter limit), so their contents resolve percentages against
        // this (outer) viewport.
        let viewport_size = match view_box {
            Some((_, _, width, height)) if width > 0.0 && height > 0.0 => (width, height),
            _ => (content.width, content.height),
        };
        self.svg_viewports.push(viewport_size);
        self.clip.push(content);
        if self.svg_filter_target(node).is_some() || self.svg_mask_target(node).is_some() {
            // `filter`/`mask` on the root `<svg>` (depth 1, like clip-path).
            self.paint_svg_element_effects(node, transform, &style, opacity, 1);
        } else if let Some(clip_node) = self.svg_clip_path_target(node) {
            // `clip-path` on the root `<svg>`: its user space is the
            // viewBox space established above.
            self.paint_svg_element_clipped(node, transform, &style, opacity, clip_node, 1);
        } else {
            self.paint_svg_children(node, transform, &style, opacity, 0);
        }
        self.clip.pop();
        self.svg_viewports.pop();
    }

    fn svg_style(&self, node: NodeId, parent: &SvgStyle) -> SvgStyle {
        let mut style = parent.clone();
        if let Some(fill) = self.doc().get_attribute(node, "fill") {
            style.fill = svg_paint(fill);
        }
        if let Some(stroke) = self.doc().get_attribute(node, "stroke") {
            style.stroke = svg_paint(stroke);
        }
        if let Some(width) = self.doc()
            .get_attribute(node, "stroke-width")
            .and_then(|value| value.parse::<f32>().ok())
        {
            style.stroke_width = width.max(0.0);
        }
        if let Some(rule) = self.doc().get_attribute(node, "fill-rule") {
            style.fill_rule = if rule.trim().eq_ignore_ascii_case("evenodd") {
                FillRule::EvenOdd
            } else {
                FillRule::NonZero
            };
        }
        // While building a clip mask only shape geometry matters: paint
        // opacity properties of clip shapes must not attenuate the mask.
        if !self.svg_mask_mode {
            if let Some(opacity) = self.doc()
                .get_attribute(node, "opacity")
                .and_then(|value| value.parse::<f32>().ok())
            {
                style.opacity *= opacity.clamp(0.0, 1.0);
            }
            if let Some(opacity) = self.doc()
                .get_attribute(node, "fill-opacity")
                .and_then(|value| value.parse::<f32>().ok())
            {
                style.fill_opacity *= opacity.clamp(0.0, 1.0);
            }
            if let Some(opacity) = self.doc()
                .get_attribute(node, "stroke-opacity")
                .and_then(|value| value.parse::<f32>().ok())
            {
                style.stroke_opacity *= opacity.clamp(0.0, 1.0);
            }
            style.fill_opacity *= style.opacity;
            style.stroke_opacity *= style.opacity;
        }
        style
    }

    /// Resolve an SVG paint (solid color or `url(#gradient)`) into a paint the
    /// shape rasterizer can sample. `bounds` is the shape's page-space bounding
    /// box, used for `objectBoundingBox` gradient units.
    fn resolve_svg_paint(
        &self,
        paint: &Option<SvgPaint>,
        bounds: Rect,
        transform: SvgTransform,
    ) -> Option<ResolvedPaint> {
        match paint {
            None => None,
            Some(SvgPaint::Solid(color)) => Some(ResolvedPaint::Solid(*color)),
            Some(SvgPaint::Reference(id)) => {
                let reference = id.trim().trim_start_matches('#');
                if reference.is_empty() {
                    return None;
                }
                if let Some(node) = self.doc().get_element_by_id(reference)
                    && self.doc().tag_name(node) == Some("pattern")
                {
                    return self.resolve_svg_pattern(node, bounds, transform);
                }
                self.resolve_svg_gradient(id, bounds, transform)
            }
        }
    }

    /// Resolve a basic `<pattern>` into a tiling paint.
    fn resolve_svg_pattern(
        &self,
        node: NodeId,
        bounds: Rect,
        transform: SvgTransform,
    ) -> Option<ResolvedPaint> {
        let user_space = self.doc()
            .get_attribute(node, "patternUnits")
            .map(|value| value.trim().eq_ignore_ascii_case("userSpaceOnUse"))
            .unwrap_or(false);
        let width = bounds.width.max(1e-6);
        let height = bounds.height.max(1e-6);
        // `patternTransform` maps pattern (tile) space onto the target
        // space: page = transform ∘ patternTransform ∘ p for
        // userSpaceOnUse. Sampling maps the page point back through the
        // inverse before the tile modulo, so tiles rotate/shear with
        // the transform. For objectBoundingBox the historical
        // page-space tile is kept and the transform is applied in bbox
        // space (conjugated to page space: bbox ∘ patternTransform ∘
        // bbox^-1), which is exact only under the same scale-1 shape
        // assumption as the historical OBB tiling.
        let pattern_transform = self
            .doc()
            .get_attribute(node, "patternTransform")
            .map(parse_svg_transform)
            .unwrap_or_else(|| SvgTransform::identity(0.0, 0.0));
        // Tile geometry plus the page -> tile-space sample transform.
        let (px, py, pw, ph, sample_transform) = if user_space {
            // Percentages resolve against the SVG viewport (x-like
            // against its width, y-like against its height).
            let length = |name: &str, base: f32| {
                svg_number_pct(self.doc(), node, name, base)
                    .unwrap_or_else(|| svg_ratio(self.doc(), node, name, 0.0))
            };
            let gx = length("x", self.svg_viewport_width());
            let gy = length("y", self.svg_viewport_height());
            let gw = length("width", self.svg_viewport_width());
            let gh = length("height", self.svg_viewport_height());
            let forward = transform.combine(&pattern_transform);
            match forward.inverse() {
                Some(inverse) => (gx, gy, gw, gh, Some(inverse)),
                None => {
                    let (px, py) = transform.map(gx, gy);
                    (px, py, gw * transform.sx(), gh * transform.sy(), None)
                }
            }
        } else {
            let (px, py, pw, ph) = (
                bounds.x + svg_ratio(self.doc(), node, "x", 0.0) * width,
                bounds.y + svg_ratio(self.doc(), node, "y", 0.0) * height,
                svg_ratio(self.doc(), node, "width", 0.0) * width,
                svg_ratio(self.doc(), node, "height", 0.0) * height,
            );
            let sample_transform = if pattern_transform.is_identity() {
                None
            } else {
                let bbox = SvgTransform {
                    a: width,
                    b: 0.0,
                    c: 0.0,
                    d: height,
                    e: bounds.x,
                    f: bounds.y,
                };
                bbox.inverse().and_then(|bbox_inverse| {
                    pattern_transform
                        .inverse()
                        .map(|pattern_inverse| {
                            bbox.combine(&pattern_inverse).combine(&bbox_inverse)
                        })
                })
            };
            (px, py, pw, ph, sample_transform)
        };
        if pw <= 0.0 || ph <= 0.0 {
            return None;
        }
        let mut shapes = Vec::new();
        for child in self.doc().children(node).to_vec() {
            let Some(tag) = self.doc().tag_name(child) else {
                continue;
            };
            let color = self.doc()
                .get_attribute(child, "fill")
                .and_then(svg_color)
                .unwrap_or(Color::BLACK);
            match tag {
                "rect" => shapes.push(SvgPatternShape {
                    kind: SvgPatternShapeKind::Rect {
                        x: svg_number_pct(self.doc(), child, "x", self.svg_viewport_width())
                            .unwrap_or(0.0),
                        y: svg_number_pct(self.doc(), child, "y", self.svg_viewport_height())
                            .unwrap_or(0.0),
                        width: svg_number_pct(
                            self.doc(),
                            child,
                            "width",
                            self.svg_viewport_width(),
                        )
                        .unwrap_or(0.0),
                        height: svg_number_pct(
                            self.doc(),
                            child,
                            "height",
                            self.svg_viewport_height(),
                        )
                        .unwrap_or(0.0),
                    },
                    color,
                }),
                "circle" => shapes.push(SvgPatternShape {
                    kind: SvgPatternShapeKind::Circle {
                        cx: svg_number_pct(self.doc(), child, "cx", self.svg_viewport_width())
                            .unwrap_or(0.0),
                        cy: svg_number_pct(self.doc(), child, "cy", self.svg_viewport_height())
                            .unwrap_or(0.0),
                        r: svg_number_pct(self.doc(), child, "r", self.svg_viewport_diagonal())
                            .unwrap_or(0.0),
                    },
                    color,
                }),
                _ => {}
            }
        }
        if shapes.is_empty() {
            return None;
        }
        Some(ResolvedPaint::Pattern(SvgPattern {
            x: px,
            y: py,
            width: pw,
            height: ph,
            shapes,
            sample_transform,
        }))
    }

    fn resolve_svg_gradient(
        &self,
        id: &str,
        bounds: Rect,
        transform: SvgTransform,
    ) -> Option<ResolvedPaint> {
        let id = id.trim().trim_start_matches('#');
        if id.is_empty() {
            return None;
        }
        let node = self.doc().get_element_by_id(id)?;
        let tag = self.doc().tag_name(node)?;
        let user_space = self.doc()
            .get_attribute(node, "gradientUnits")
            .map(|value| value.trim().eq_ignore_ascii_case("userSpaceOnUse"))
            .unwrap_or(false);
        let stops = self.svg_gradient_stops(node);
        if stops.is_empty() {
            return None;
        }
        let bounds = Rect {
            width: bounds.width.max(1e-6),
            height: bounds.height.max(1e-6),
            ..bounds
        };
        // `gradientTransform` maps gradient space onto the target
        // space: page = transform ∘ gradientTransform ∘ p for
        // userSpaceOnUse, and page = transform ∘ bbox ∘
        // gradientTransform ∘ p for objectBoundingBox (the transform is
        // applied in bbox space, then mapped to the page). Sampling maps
        // the page point back through the inverse, so rotated/sheared
        // gradients (including radial ellipses) follow exactly. When
        // the composition is singular the historical page-space geometry
        // below is used and the transform ignored. Note gradient
        // coordinates keep the historical `svg_ratio` parsing: plain
        // numbers as-is (userSpace) or fractions (objectBoundingBox),
        // percentages as fractions in both cases.
        let gradient_transform = self
            .doc()
            .get_attribute(node, "gradientTransform")
            .map(parse_svg_transform)
            .unwrap_or_else(|| SvgTransform::identity(0.0, 0.0));
        let forward = if user_space {
            Some(transform.combine(&gradient_transform))
        } else {
            transform.inverse().and_then(|inverse| {
                let user_bounds = inverse.transformed_bounds(
                    bounds.x,
                    bounds.y,
                    bounds.width,
                    bounds.height,
                );
                if user_bounds.width <= 0.0 || user_bounds.height <= 0.0 {
                    return None;
                }
                let bbox = SvgTransform {
                    a: user_bounds.width,
                    b: 0.0,
                    c: 0.0,
                    d: user_bounds.height,
                    e: user_bounds.x,
                    f: user_bounds.y,
                };
                Some(transform.combine(&bbox).combine(&gradient_transform))
            })
        };
        let sample_transform = forward.and_then(|forward| forward.inverse());
        let geometry = match tag {
            "linearGradient" => {
                let x1 = svg_ratio(self.doc(), node, "x1", 0.0);
                let y1 = svg_ratio(self.doc(), node, "y1", 0.0);
                let x2 = svg_ratio(self.doc(), node, "x2", 1.0);
                let y2 = svg_ratio(self.doc(), node, "y2", 0.0);
                if sample_transform.is_some() {
                    SvgGradientGeometry::Linear {
                        x0: x1,
                        y0: y1,
                        x1: x2,
                        y1: y2,
                    }
                } else if user_space {
                    let (ax, ay) = transform.map(x1, y1);
                    let (bx, by) = transform.map(x2, y2);
                    SvgGradientGeometry::Linear {
                        x0: ax,
                        y0: ay,
                        x1: bx,
                        y1: by,
                    }
                } else {
                    SvgGradientGeometry::Linear {
                        x0: bounds.x + x1 * bounds.width,
                        y0: bounds.y + y1 * bounds.height,
                        x1: bounds.x + x2 * bounds.width,
                        y1: bounds.y + y2 * bounds.height,
                    }
                }
            }
            "radialGradient" => {
                let cx = svg_ratio(self.doc(), node, "cx", 0.5);
                let cy = svg_ratio(self.doc(), node, "cy", 0.5);
                let r = svg_ratio(self.doc(), node, "r", 0.5);
                if sample_transform.is_some() {
                    // A circle in gradient space; sampling through the
                    // inverse map turns it into the correct (possibly
                    // rotated/sheared) ellipse on the page.
                    SvgGradientGeometry::Radial {
                        cx,
                        cy,
                        rx: r.max(1e-6),
                        ry: r.max(1e-6),
                        cos: 1.0,
                        sin: 0.0,
                    }
                } else if user_space {
                    let (px, py) = transform.map(cx, cy);
                    // Ellipse axes follow the transform's local axes, so a
                    // rotated userSpace gradient stays rotated.
                    let x_axis = transform.sx();
                    let (cos, sin) = if x_axis > 1e-6 {
                        (transform.a / x_axis, transform.b / x_axis)
                    } else {
                        (1.0, 0.0)
                    };
                    SvgGradientGeometry::Radial {
                        cx: px,
                        cy: py,
                        rx: (r * x_axis).max(1e-6),
                        ry: (r * transform.sy()).max(1e-6),
                        cos,
                        sin,
                    }
                } else {
                    SvgGradientGeometry::Radial {
                        cx: bounds.x + cx * bounds.width,
                        cy: bounds.y + cy * bounds.height,
                        rx: (r * bounds.width).max(1e-6),
                        ry: (r * bounds.height).max(1e-6),
                        cos: 1.0,
                        sin: 0.0,
                    }
                }
            }
            _ => return None,
        };
        Some(ResolvedPaint::Gradient(SvgGradient {
            geometry,
            stops,
            sample_transform,
        }))
    }

    fn svg_gradient_stops(&self, node: NodeId) -> Vec<SvgStop> {
        let mut stops = Vec::new();
        for child in self.doc().children(node).to_vec() {
            if self.doc().tag_name(child) != Some("stop") {
                continue;
            }
            let offset = self.doc()
                .get_attribute(child, "offset")
                .map(|value| {
                    let value = value.trim();
                    if let Some(percent) = value.strip_suffix('%') {
                        percent.trim().parse::<f32>().unwrap_or(0.0) / 100.0
                    } else {
                        value.parse::<f32>().unwrap_or(0.0)
                    }
                })
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let mut color = self.doc()
                .get_attribute(child, "stop-color")
                .and_then(svg_color)
                .unwrap_or(Color::BLACK);
            if let Some(opacity) = self.doc()
                .get_attribute(child, "stop-opacity")
                .and_then(|value| value.parse::<f32>().ok())
            {
                color.a = ((color.a as f32) * opacity.clamp(0.0, 1.0)) as u8;
            }
            stops.push(SvgStop { offset, color });
        }
        stops.sort_by(|a, b| {
            a.offset
                .partial_cmp(&b.offset)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        stops
    }

    /// Resolve the `clip-path` reference (presentation attribute or inline
    /// `style`) on `node` to a `<clipPath>` element, if any.
    fn svg_clip_path_target(&self, node: NodeId) -> Option<NodeId> {
        let id = svg_clip_reference(self.doc(), node)?;
        let target = self.doc().get_element_by_id(&id)?;
        (self.doc().tag_name(target) == Some("clipPath")).then_some(target)
    }

    /// Resolve `filter="url(#id)"` (presentation attribute or inline
    /// `style`, mirroring `clip-path`) to a `<filter>` element. Stylesheet
    /// rules are not consulted (no style resolver for SVG subelements).
    fn svg_filter_target(&self, node: NodeId) -> Option<NodeId> {
        let id = svg_reference_property(self.doc(), node, "filter")?;
        let target = self.doc().get_element_by_id(&id)?;
        (self.doc().tag_name(target) == Some("filter")).then_some(target)
    }

    /// Resolve `mask="url(#id)"` (attribute or inline `style`) to a
    /// `<mask>` element.
    fn svg_mask_target(&self, node: NodeId) -> Option<NodeId> {
        let id = svg_reference_property(self.doc(), node, "mask")?;
        let target = self.doc().get_element_by_id(&id)?;
        (self.doc().tag_name(target) == Some("mask")).then_some(target)
    }

    fn paint_svg_children(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
        depth: u32,
    ) {
        for child in self.doc().children(node).to_vec() {
            let NodeData::Element(_) = &self.doc().node(child).data else {
                continue;
            };
            let mut child_transform = transform;
            if let Some(value) = self.doc().get_attribute(child, "transform") {
                child_transform = transform.combine(&parse_svg_transform(value));
            }
            let child_style = self.svg_style(child, style);
            if (self.svg_filter_target(child).is_some() || self.svg_mask_target(child).is_some())
                && depth < SVG_RESOLUTION_DEPTH_CAP
            {
                self.paint_svg_element_effects(
                    child,
                    child_transform,
                    &child_style,
                    opacity,
                    depth + 1,
                );
            } else {
                match self.svg_clip_path_target(child) {
                    Some(clip_node) if depth < SVG_RESOLUTION_DEPTH_CAP => {
                        self.paint_svg_element_clipped(
                            child,
                            child_transform,
                            &child_style,
                            opacity,
                            clip_node,
                            depth + 1,
                        );
                    }
                    _ => {
                        self.paint_svg_element(
                            child,
                            child_transform,
                            &child_style,
                            opacity,
                            depth,
                        );
                    }
                }
            }
        }
    }

    /// Paint a single SVG element whose effective (own-transform included)
    /// transform and inherited style have already been computed.
    fn paint_svg_element(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
        depth: u32,
    ) {
        let Some(tag) = self.doc().tag_name(node).map(str::to_owned) else {
            return;
        };
        // While building a clip mask every shape fills white.
        let mask_fill = Some(SvgPaint::Solid(Color::WHITE));
        let fill_source = if self.svg_mask_mode {
            &mask_fill
        } else {
            &style.fill
        };
        match tag.as_str() {
            "g" | "svg" => {
                self.paint_svg_children(node, transform, style, opacity, depth);
            }
            // Non-rendering containers/elements. `<symbol>` only renders
            // through `<use>` (handled in `paint_svg_use`); `<defs>` content
            // likewise only renders via references.
            "defs" | "clipPath" | "linearGradient" | "radialGradient" | "pattern" | "mask"
            | "filter" | "symbol" | "title" | "desc" | "metadata" | "style" | "script" => {}
            "use" => self.paint_svg_use(node, transform, style, opacity, depth),
            "image" => self.paint_svg_image(node, transform, style, opacity),
            "rect" => {
                let x = svg_number_pct(self.doc(), node, "x", self.svg_viewport_width())
                    .unwrap_or(0.0);
                let y = svg_number_pct(self.doc(), node, "y", self.svg_viewport_height())
                    .unwrap_or(0.0);
                let width =
                    svg_number_pct(self.doc(), node, "width", self.svg_viewport_width())
                        .unwrap_or(0.0);
                let height =
                    svg_number_pct(self.doc(), node, "height", self.svg_viewport_height())
                        .unwrap_or(0.0);
                if !(width > 0.0 && height > 0.0) {
                    return;
                }
                // `rx` defaults to `ry` and vice versa; both clamp to half
                // the corresponding side (negative/non-finite becomes 0).
                let clean = |value: f32| {
                    if value.is_finite() && value > 0.0 {
                        value
                    } else {
                        0.0
                    }
                };
                let (rx, ry) = match (
                    svg_number_pct(self.doc(), node, "rx", self.svg_viewport_width()),
                    svg_number_pct(self.doc(), node, "ry", self.svg_viewport_height()),
                ) {
                    (Some(rx), Some(ry)) => (clean(rx), clean(ry)),
                    (Some(rx), None) => (clean(rx), clean(rx)),
                    (None, Some(ry)) => (clean(ry), clean(ry)),
                    (None, None) => (0.0, 0.0),
                };
                let rx = rx.min(width / 2.0);
                let ry = ry.min(height / 2.0);
                let bounds = transform.transformed_bounds(x, y, width, height);
                let axis = transform.is_axis_aligned();
                let outline: Vec<(f32, f32)> = if axis {
                    Vec::new()
                } else {
                    rounded_rect_polygon(x, y, width, height, rx, ry)
                        .into_iter()
                        .map(|(px, py)| transform.map(px, py))
                        .collect()
                };
                if let Some(paint) = self.resolve_svg_paint(fill_source, bounds, transform) {
                    if axis {
                        if rx <= 0.0 || ry <= 0.0 {
                            self.fill_rect_paint(bounds, &paint, opacity * style.fill_opacity);
                        } else {
                            self.fill_rounded_rect_paint(
                                bounds,
                                rx * transform.sx(),
                                ry * transform.sy(),
                                &paint,
                                opacity * style.fill_opacity,
                            );
                        }
                    } else {
                        self.fill_path(
                            std::slice::from_ref(&outline),
                            &paint,
                            opacity * style.fill_opacity,
                            style.fill_rule,
                        );
                    }
                }
                if !self.svg_mask_mode
                    && let Some(paint) = self.resolve_svg_paint(&style.stroke, bounds, transform)
                {
                    let stroke_opacity = opacity * style.stroke_opacity;
                    if axis {
                        if rx <= 0.0 || ry <= 0.0 {
                            self.stroke_rect(
                                bounds,
                                &paint,
                                style.stroke_width * transform.sx(),
                                stroke_opacity,
                            );
                        } else {
                            self.stroke_rounded_rect_paint(
                                bounds,
                                rx * transform.sx(),
                                ry * transform.sy(),
                                &paint,
                                style.stroke_width * transform.sx(),
                                stroke_opacity,
                            );
                        }
                    } else if let Some(first) = outline.first().copied() {
                        let mut closed = outline.clone();
                        closed.push(first);
                        self.stroke_polyline(
                            &closed,
                            &paint,
                            style.stroke_width * transform.sx(),
                            stroke_opacity,
                        );
                    }
                }
            }
            "circle" | "ellipse" => {
                let cx = svg_number_pct(self.doc(), node, "cx", self.svg_viewport_width())
                    .unwrap_or(0.0);
                let cy = svg_number_pct(self.doc(), node, "cy", self.svg_viewport_height())
                    .unwrap_or(0.0);
                // `<circle r>` percentages use the normalised diagonal.
                let rx = if tag == "circle" {
                    svg_number_pct(
                        self.doc(),
                        node,
                        "r",
                        self.svg_viewport_diagonal(),
                    )
                    .unwrap_or(0.0)
                } else {
                    svg_number_pct(self.doc(), node, "rx", self.svg_viewport_width())
                        .unwrap_or(0.0)
                };
                let ry = if tag == "circle" {
                    rx
                } else {
                    svg_number_pct(self.doc(), node, "ry", self.svg_viewport_height())
                        .unwrap_or(0.0)
                };
                if !(rx > 0.0 && ry > 0.0) {
                    return;
                }
                let bounds = transform.transformed_bounds(cx - rx, cy - ry, rx * 2.0, ry * 2.0);
                if transform.is_axis_aligned() {
                    let (px, py) = transform.map(cx, cy);
                    let page_rx = rx * transform.sx();
                    let page_ry = ry * transform.sy();
                    if let Some(paint) = self.resolve_svg_paint(fill_source, bounds, transform) {
                        self.fill_ellipse(
                            px,
                            py,
                            page_rx,
                            page_ry,
                            &paint,
                            opacity * style.fill_opacity,
                        );
                    }
                    if !self.svg_mask_mode
                        && let Some(paint) =
                            self.resolve_svg_paint(&style.stroke, bounds, transform)
                    {
                        self.stroke_ellipse(
                            px,
                            py,
                            page_rx,
                            page_ry,
                            &paint,
                            style.stroke_width * transform.sx(),
                            opacity * style.stroke_opacity,
                        );
                    }
                } else {
                    // General affine: the ellipse becomes a rotated ellipse,
                    // sampled as a polygon in user space and mapped.
                    let segments = 64usize;
                    let mut outline = Vec::with_capacity(segments);
                    for step in 0..segments {
                        let angle = step as f32 / segments as f32 * std::f32::consts::TAU;
                        outline.push(transform.map(cx + rx * angle.cos(), cy + ry * angle.sin()));
                    }
                    if let Some(paint) = self.resolve_svg_paint(fill_source, bounds, transform) {
                        self.fill_path(
                            std::slice::from_ref(&outline),
                            &paint,
                            opacity * style.fill_opacity,
                            style.fill_rule,
                        );
                    }
                    if !self.svg_mask_mode
                        && let Some(paint) =
                            self.resolve_svg_paint(&style.stroke, bounds, transform)
                        && let Some(first) = outline.first().copied()
                    {
                        let mut closed = outline.clone();
                        closed.push(first);
                        self.stroke_polyline(
                            &closed,
                            &paint,
                            style.stroke_width * transform.sx(),
                            opacity * style.stroke_opacity,
                        );
                    }
                }
            }
            "line" => {
                if self.svg_mask_mode {
                    return;
                }
                let x1 = svg_number_pct(self.doc(), node, "x1", self.svg_viewport_width())
                    .unwrap_or(0.0);
                let y1 = svg_number_pct(self.doc(), node, "y1", self.svg_viewport_height())
                    .unwrap_or(0.0);
                let x2 = svg_number_pct(self.doc(), node, "x2", self.svg_viewport_width())
                    .unwrap_or(0.0);
                let y2 = svg_number_pct(self.doc(), node, "y2", self.svg_viewport_height())
                    .unwrap_or(0.0);
                let (a, b) = transform.map(x1, y1);
                let (c, d) = transform.map(x2, y2);
                let bounds = Rect {
                    x: a.min(c),
                    y: b.min(d),
                    width: (a - c).abs(),
                    height: (b - d).abs(),
                };
                if let Some(paint) = self.resolve_svg_paint(&style.stroke, bounds, transform) {
                    self.stroke_line(
                        a,
                        b,
                        c,
                        d,
                        &paint,
                        style.stroke_width * transform.sx(),
                        opacity * style.stroke_opacity,
                    );
                }
            }
            "polyline" | "polygon" => {
                let points = self.doc()
                    .get_attribute(node, "points")
                    .map(parse_svg_points)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(x, y)| transform.map(x, y))
                    .collect::<Vec<_>>();
                let bounds = points_bounds(&points).unwrap_or(Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                });
                if tag == "polygon"
                    && let Some(paint) = self.resolve_svg_paint(fill_source, bounds, transform)
                {
                    self.fill_path(
                        std::slice::from_ref(&points),
                        &paint,
                        opacity * style.fill_opacity,
                        style.fill_rule,
                    );
                }
                if !self.svg_mask_mode
                    && let Some(paint) = self.resolve_svg_paint(&style.stroke, bounds, transform)
                {
                    self.stroke_polyline(
                        &points,
                        &paint,
                        style.stroke_width * transform.sx(),
                        opacity * style.stroke_opacity,
                    );
                }
            }
            "path" => {
                let subpaths = self.doc()
                    .get_attribute(node, "d")
                    .map(parse_svg_path)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|points| {
                        points
                            .into_iter()
                            .map(|(x, y)| transform.map(x, y))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>();
                let bounds = subpaths
                    .iter()
                    .filter_map(|points| points_bounds(points))
                    .reduce(union_rect)
                    .unwrap_or(Rect {
                        x: 0.0,
                        y: 0.0,
                        width: 0.0,
                        height: 0.0,
                    });
                if let Some(paint) = self.resolve_svg_paint(fill_source, bounds, transform) {
                    self.fill_path(
                        &subpaths,
                        &paint,
                        opacity * style.fill_opacity,
                        style.fill_rule,
                    );
                }
                if !self.svg_mask_mode
                    && let Some(paint) = self.resolve_svg_paint(&style.stroke, bounds, transform)
                {
                    for points in &subpaths {
                        self.stroke_polyline(
                            points,
                            &paint,
                            style.stroke_width * transform.sx(),
                            opacity * style.stroke_opacity,
                        );
                    }
                }
            }
            "text" => {
                if transform.is_axis_aligned() && transform.a > 0.0 && transform.d > 0.0 {
                    let x = svg_number_pct(self.doc(), node, "x", self.svg_viewport_width())
                        .unwrap_or(0.0);
                    let y = svg_number_pct(self.doc(), node, "y", self.svg_viewport_height())
                        .unwrap_or(0.0);
                    let (px, py) = transform.map(x, y);
                    let point = Rect {
                        x: px,
                        y: py,
                        width: 1.0,
                        height: 1.0,
                    };
                    if let Some(paint) = self.resolve_svg_paint(fill_source, point, transform) {
                        let color = paint.sample(px, py);
                        let mut text_style = ComputedStyle::initial();
                        text_style.color = color;
                        text_style.font_size = svg_number(self.doc(), node, "font-size")
                            .unwrap_or(16.0)
                            * transform.sy();
                        let text = self.doc().text_content(node);
                        let width = self.fonts.text_width(&text, &text_style);
                        let x = match self.doc()
                            .get_attribute(node, "text-anchor")
                            .unwrap_or("start")
                        {
                            "middle" => px - width / 2.0,
                            "end" => px - width,
                            _ => px,
                        };
                        self.draw_text(&text, x, py, &text_style, opacity);
                    }
                } else {
                    self.paint_svg_text_transformed(node, transform, style, opacity);
                }
            }
            _ => {
                self.paint_svg_children(node, transform, style, opacity, depth);
            }
        }
    }

    /// Paint an SVG element into a full-canvas offscreen buffer, paint its
    /// `<clipPath>` contents into an equally sized alpha mask, and composite
    /// the group onto the canvas modulated by the mask. The group and the
    /// mask share page coordinates, so the existing rectangular clip stack
    /// applies unchanged to the group pass. Sizes above
    /// `SVG_CLIP_MAX_PIXELS` fall back to unclipped painting.
    ///
    /// Limits: `userSpaceOnUse` (default) and `objectBoundingBox` (over the
    /// painted group bounds) clip units are supported; clip shapes are
    /// filled geometry only (strokes do not clip), nested clip paths
    /// compose through recursion, and resolution is capped by
    /// `SVG_RESOLUTION_DEPTH_CAP`.
    fn paint_svg_element_clipped(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
        clip_node: NodeId,
        depth: u32,
    ) {
        let width = self.canvas.width();
        let height = self.canvas.height();
        if (width as u64) * (height as u64) > SVG_CLIP_MAX_PIXELS {
            self.paint_svg_element(node, transform, style, opacity, depth);
            return;
        }
        let outer_mask_mode = self.svg_mask_mode;
        self.svg_mask_mode = false;
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0])),
        );
        self.paint_svg_element(node, transform, style, opacity, depth);
        let group = std::mem::replace(&mut self.canvas, saved_canvas);
        let Some(group_bounds) = image_alpha_bounds(&group) else {
            self.svg_mask_mode = outer_mask_mode;
            return;
        };

        let mask = self.paint_svg_clip_mask(clip_node, transform, group_bounds, depth);
        self.svg_mask_mode = outer_mask_mode;

        let canvas_rect = Rect {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
        };
        let bounds = group_bounds
            .intersection(&self.effective_clip().unwrap_or(canvas_rect))
            .intersection(&canvas_rect);
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(width as f32) as u32;
        let y1 = bounds.bottom().ceil().min(height as f32) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let source = group.get_pixel(x, y);
                if source[3] == 0 {
                    continue;
                }
                let mask_alpha = mask.get_pixel(x, y)[3] as f32 / 255.0;
                if mask_alpha <= 0.0 {
                    continue;
                }
                let alpha = (source[3] as f32 / 255.0) * mask_alpha;
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(pixel, [source[0], source[1], source[2]], alpha);
            }
        }
    }

    /// Paint a `<clipPath>`'s contents into a full-canvas alpha mask buffer.
    /// `group_bounds` is the painted group's page-space bounds (used for
    /// `objectBoundingBox` units). The caller's `svg_mask_mode` is restored.
    fn paint_svg_clip_mask(
        &mut self,
        clip_node: NodeId,
        transform: SvgTransform,
        group_bounds: Rect,
        depth: u32,
    ) -> RgbaImage {
        let width = self.canvas.width();
        let height = self.canvas.height();
        let clip_own_transform = self.doc()
            .get_attribute(clip_node, "transform")
            .map(parse_svg_transform)
            .unwrap_or_else(|| SvgTransform::identity(0.0, 0.0));
        let object_units = self.doc()
            .get_attribute(clip_node, "clipPathUnits")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("objectBoundingBox"));
        let clip_base = if object_units {
            SvgTransform {
                a: group_bounds.width,
                b: 0.0,
                c: 0.0,
                d: group_bounds.height,
                e: group_bounds.x,
                f: group_bounds.y,
            }
            .combine(&clip_own_transform)
        } else {
            // `userSpaceOnUse`: the referencing element's user space.
            transform.combine(&clip_own_transform)
        };

        let outer_mask_mode = self.svg_mask_mode;
        self.svg_mask_mode = true;
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0])),
        );
        let saved_clip = std::mem::take(&mut self.clip);
        let mask_style = SvgStyle {
            fill: Some(SvgPaint::Solid(Color::WHITE)),
            stroke: None,
            ..SvgStyle::default()
        };
        self.paint_svg_children(clip_node, clip_base, &mask_style, 1.0, depth);
        self.clip = saved_clip;
        let mask = std::mem::replace(&mut self.canvas, saved_canvas);
        self.svg_mask_mode = outer_mask_mode;
        mask
    }

    /// Paint an SVG element/group carrying `filter` and/or `mask` (the
    /// `depth` is the resolution depth at which the element itself is
    /// painted). Order: filter, then `clip-path`, then mask, compositing
    /// the result over the canvas. Without filter/mask this falls back to
    /// the clip-only or plain path, preserving prior behaviour.
    ///
    /// Caps/limits: full-canvas offscreens (`SVG_FILTER_MAX_PIXELS`, the
    /// same 12 Mpx as clip-path; larger canvases paint unfiltered/unmasked),
    /// resolution capped by `SVG_RESOLUTION_DEPTH_CAP` (so a filter/mask
    /// referencing its own element via `<use>` terminates). Filter region
    /// and mask region are applied as page-space rectangles (rotated
    /// regions use their axis-aligned bounds). Stylesheet-based
    /// `filter`/`mask` properties are not consulted.
    fn paint_svg_element_effects(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
        depth: u32,
    ) {
        let width = self.canvas.width();
        let height = self.canvas.height();
        let canvas_rect = Rect {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
        };
        let filter_node = self.svg_filter_target(node);
        let mask_node = self.svg_mask_target(node);
        if filter_node.is_none() && mask_node.is_none() {
            if depth < SVG_RESOLUTION_DEPTH_CAP
                && let Some(clip_node) = self.svg_clip_path_target(node)
            {
                self.paint_svg_element_clipped(node, transform, style, opacity, clip_node, depth);
            } else {
                self.paint_svg_element(node, transform, style, opacity, depth);
            }
            return;
        }
        if (width as u64) * (height as u64) > SVG_FILTER_MAX_PIXELS {
            self.paint_svg_element(node, transform, style, opacity, depth);
            return;
        }
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0])),
        );
        self.paint_svg_element(node, transform, style, opacity, depth);
        let mut buffer = std::mem::replace(&mut self.canvas, saved_canvas);

        let source_bounds = image_alpha_bounds(&buffer);
        let bbox = source_bounds.unwrap_or(canvas_rect);

        if let Some(filter_node) = filter_node {
            buffer = self.apply_svg_filter(buffer, filter_node, transform, bbox);
        }
        if let Some(clip_node) = self.svg_clip_path_target(node) {
            let clip_mask = self.paint_svg_clip_mask(clip_node, transform, bbox, depth);
            for y in 0..height {
                for x in 0..width {
                    let pixel = buffer.get_pixel_mut(x, y);
                    if pixel[3] > 0 {
                        let factor = clip_mask.get_pixel(x, y)[3] as f32 / 255.0;
                        pixel.0[3] = (pixel[3] as f32 * factor).round().clamp(0.0, 255.0) as u8;
                        if pixel[3] == 0 {
                            *pixel = Rgba([0, 0, 0, 0]);
                        }
                    }
                }
            }
        }
        if let Some(mask_node) = mask_node
            && let Some(bounds) = source_bounds
        {
            let (mask_image, region, alpha_mask) =
                self.paint_svg_mask_buffer(mask_node, node, transform, bounds, depth);
            for y in 0..height {
                for x in 0..width {
                    let pixel = buffer.get_pixel_mut(x, y);
                    if pixel[3] == 0 {
                        continue;
                    }
                    let cx = x as f32 + 0.5;
                    let cy = y as f32 + 0.5;
                    if cx < region.x
                        || cx >= region.right()
                        || cy < region.y
                        || cy >= region.bottom()
                    {
                        *pixel = Rgba([0, 0, 0, 0]);
                        continue;
                    }
                    let mask_pixel = mask_image.get_pixel(x, y);
                    let mask_alpha = mask_pixel[3] as f32 / 255.0;
                    let factor = if alpha_mask {
                        mask_alpha
                    } else {
                        // Luminance of the premultiplied mask colour.
                        (0.2125 * mask_pixel[0] as f32
                            + 0.7154 * mask_pixel[1] as f32
                            + 0.0721 * mask_pixel[2] as f32)
                            / 255.0
                            * mask_alpha
                    };
                    pixel.0[3] = (pixel[3] as f32 * factor.clamp(0.0, 1.0)).round() as u8;
                    if pixel[3] == 0 {
                        *pixel = Rgba([0, 0, 0, 0]);
                    }
                }
            }
        }

        let Some(alpha_bounds) = image_alpha_bounds(&buffer) else {
            return;
        };
        let bounds = alpha_bounds
            .intersection(&self.effective_clip().unwrap_or(canvas_rect))
            .intersection(&canvas_rect);
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(width as f32) as u32;
        let y1 = bounds.bottom().ceil().min(height as f32) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let source = buffer.get_pixel(x, y);
                if source[3] == 0 {
                    continue;
                }
                let pixel = self.canvas.get_pixel_mut(x, y);
                blend_pixel(
                    pixel,
                    [source[0], source[1], source[2]],
                    source[3] as f32 / 255.0,
                );
            }
        }
    }

    /// Paint a `<mask>`'s contents into a full-canvas buffer, returning the
    /// buffer, the page-space mask region rectangle, and whether the mask
    /// is an alpha (rather than luminance) mask. `maskUnits` selects the
    /// region units; `maskContentUnits` (default `userSpaceOnUse`) selects
    /// the content coordinate space. Defaults mirror `<filter>`: region
    /// `-10%, -10%, 120%, 120%`.
    fn paint_svg_mask_buffer(
        &mut self,
        mask_node: NodeId,
        referencing_node: NodeId,
        transform: SvgTransform,
        bbox: Rect,
        depth: u32,
    ) -> (RgbaImage, Rect, bool) {
        let width = self.canvas.width();
        let height = self.canvas.height();
        let region = svg_region_rect(
            self.doc(),
            mask_node,
            "maskUnits",
            transform,
            bbox,
            width,
            height,
        );
        let alpha_mask = svg_mask_is_alpha(self.doc(), mask_node, referencing_node);
        let content_object_units = self.doc()
            .get_attribute(mask_node, "maskContentUnits")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("objectBoundingBox"));
        let own_transform = self.doc()
            .get_attribute(mask_node, "transform")
            .map(parse_svg_transform)
            .unwrap_or_else(|| SvgTransform::identity(0.0, 0.0));
        let content_base = if content_object_units {
            SvgTransform {
                a: bbox.width,
                b: 0.0,
                c: 0.0,
                d: bbox.height,
                e: bbox.x,
                f: bbox.y,
            }
        } else {
            transform
        };
        let content_transform = content_base.combine(&own_transform);

        let outer_mask_mode = self.svg_mask_mode;
        self.svg_mask_mode = false;
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0])),
        );
        let saved_clip = std::mem::take(&mut self.clip);
        self.paint_svg_children(
            mask_node,
            content_transform,
            &SvgStyle::default(),
            1.0,
            depth,
        );
        self.clip = saved_clip;
        let image = std::mem::replace(&mut self.canvas, saved_canvas);
        self.svg_mask_mode = outer_mask_mode;
        (image, region, alpha_mask)
    }

    /// Apply a `<filter>`'s primitives, in order, to `source` (the painted
    /// element on a transparent buffer). Named intermediate results are
    /// kept (`result` attributes; default input is the previous result,
    /// initially `SourceGraphic`; `SourceAlpha` is supported).
    /// Supported: `feFlood`, `feColorMatrix`, `feGaussianBlur`,
    /// `feOffset`, `feComposite`, `feMerge`/`feMergeNode`, and `feImage`
    /// with an external/`data:` href painted through the `<image>` path
    /// (element references `#id` yield transparent). Unknown primitives
    /// are skipped: the previous result passes through unchanged (and is
    /// stored under the primitive's `result` name, if any). The final
    /// result is clipped to the filter region; primitive subregions are
    /// ignored. `BackgroundImage`/`BackgroundAlpha` inputs are treated as
    /// transparent.
    fn apply_svg_filter(
        &mut self,
        source: RgbaImage,
        filter_node: NodeId,
        transform: SvgTransform,
        bbox: Rect,
    ) -> RgbaImage {
        let width = source.width();
        let height = source.height();
        let region = svg_region_rect(
            self.doc(),
            filter_node,
            "filterUnits",
            transform,
            bbox,
            width,
            height,
        );
        let source_graphic = source;
        let source_alpha = svg_source_alpha_image(&source_graphic);
        let empty = RgbaImage::new(width, height);
        let mut results: HashMap<String, RgbaImage> = HashMap::new();
        let mut current = source_graphic.clone();
        for child in self.doc().children(filter_node).to_vec() {
            let Some(tag_raw) = self.doc().tag_name(child) else {
                continue;
            };
            let tag = tag_raw.to_ascii_lowercase();
            let result_name = self.doc()
                .get_attribute(child, "result")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let in_name = self.doc()
                .get_attribute(child, "in")
                .map(|value| value.trim().to_owned());
            let output: RgbaImage = match tag.as_str() {
                "feflood" => {
                    let color_text = self.doc()
                        .get_attribute(child, "flood-color")
                        .map(str::to_owned)
                        .or_else(|| svg_style_property(self.doc(), child, "flood-color"));
                    let base = color_text
                        .as_deref()
                        .and_then(svg_color)
                        .unwrap_or(Color::BLACK);
                    let opacity_text = self.doc()
                        .get_attribute(child, "flood-opacity")
                        .map(str::to_owned)
                        .or_else(|| svg_style_property(self.doc(), child, "flood-opacity"));
                    let flood_opacity = opacity_text
                        .as_deref()
                        .and_then(|value| value.trim().parse::<f32>().ok())
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0);
                    let alpha = ((base.a as f32 / 255.0) * flood_opacity * 255.0).round() as u8;
                    svg_flood_image(width, height, region, Rgba([base.r, base.g, base.b, alpha]))
                }
                "fecolormatrix" => {
                    let input = svg_filter_input(
                        in_name.as_deref(),
                        &current,
                        &source_graphic,
                        &source_alpha,
                        &results,
                        &empty,
                    );
                    let matrix = svg_color_matrix(self.doc(), child);
                    svg_apply_color_matrix(input, matrix)
                }
                "fegaussianblur" => {
                    let input = svg_filter_input(
                        in_name.as_deref(),
                        &current,
                        &source_graphic,
                        &source_alpha,
                        &results,
                        &empty,
                    );
                    let std_deviation = self.doc()
                        .get_attribute(child, "stdDeviation")
                        .map(svg_number_list)
                        .unwrap_or_default();
                    let sigma_x_user = std_deviation.first().copied().unwrap_or(0.0);
                    let sigma_y_user = std_deviation.get(1).copied().unwrap_or(sigma_x_user);
                    svg_gaussian_blur(
                        input,
                        sigma_x_user.max(0.0) * transform.sx(),
                        sigma_y_user.max(0.0) * transform.sy(),
                    )
                }
                "feoffset" => {
                    let input = svg_filter_input(
                        in_name.as_deref(),
                        &current,
                        &source_graphic,
                        &source_alpha,
                        &results,
                        &empty,
                    );
                    let dx = svg_number(self.doc(), child, "dx").unwrap_or(0.0);
                    let dy = svg_number(self.doc(), child, "dy").unwrap_or(0.0);
                    let page_dx = (transform.a * dx + transform.c * dy).round() as i32;
                    let page_dy = (transform.b * dx + transform.d * dy).round() as i32;
                    svg_offset_image(input, page_dx, page_dy)
                }
                "fecomposite" => {
                    let in_name_inner = in_name.clone();
                    let in2_name = self.doc()
                        .get_attribute(child, "in2")
                        .map(|value| value.trim().to_owned());
                    let source_image = svg_filter_input(
                        in_name_inner.as_deref(),
                        &current,
                        &source_graphic,
                        &source_alpha,
                        &results,
                        &empty,
                    );
                    let dest_image = svg_filter_input(
                        in2_name.as_deref(),
                        &current,
                        &source_graphic,
                        &source_alpha,
                        &results,
                        &empty,
                    );
                    let operator = self.doc()
                        .get_attribute(child, "operator")
                        .map(|value| value.trim().to_ascii_lowercase())
                        .unwrap_or_else(|| "over".to_owned());
                    let coefficients = [
                        svg_number(self.doc(), child, "k1").unwrap_or(0.0),
                        svg_number(self.doc(), child, "k2").unwrap_or(0.0),
                        svg_number(self.doc(), child, "k3").unwrap_or(0.0),
                        svg_number(self.doc(), child, "k4").unwrap_or(0.0),
                    ];
                    svg_composite_images(source_image, dest_image, &operator, coefficients)
                }
                "femerge" => {
                    let mut merged = RgbaImage::new(width, height);
                    let mut any = false;
                    for merge_node in self.doc().children(child).to_vec() {
                        let is_node = self.doc()
                            .tag_name(merge_node)
                            .is_some_and(|value| value.eq_ignore_ascii_case("feMergeNode"));
                        if !is_node {
                            continue;
                        }
                        any = true;
                        let node_in = self.doc()
                            .get_attribute(merge_node, "in")
                            .map(|value| value.trim().to_owned());
                        let input = svg_filter_input(
                            node_in.as_deref(),
                            &current,
                            &source_graphic,
                            &source_alpha,
                            &results,
                            &empty,
                        );
                        merged = svg_composite_images(input, &merged, "over", [0.0; 4]);
                    }
                    if any { merged } else { current.clone() }
                }
                "feimage" => self.paint_svg_fe_image(child, transform, width, height),
                // Unknown/unsupported primitive: skip it, the previous
                // result passes through as this primitive's result.
                _ => current.clone(),
            };
            if let Some(name) = result_name {
                results.insert(name, output.clone());
            }
            current = output;
        }
        svg_clip_image_to_region(current, region)
    }

    /// Paint an `feImage` with an external/`data:` href into a transparent
    /// buffer through the normal `<image>` path. Fragment (`#id`) element
    /// references are unsupported and yield a transparent result.
    fn paint_svg_fe_image(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        width: u32,
        height: u32,
    ) -> RgbaImage {
        let empty = RgbaImage::new(width, height);
        let Some(href) = svg_href(self.doc(), node) else {
            return empty;
        };
        if href.trim().starts_with('#') || href.trim().is_empty() {
            return empty;
        }
        let outer_mask_mode = self.svg_mask_mode;
        self.svg_mask_mode = false;
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0])),
        );
        let saved_clip = std::mem::take(&mut self.clip);
        self.paint_svg_image(node, transform, &SvgStyle::default(), 1.0);
        self.clip = saved_clip;
        let image = std::mem::replace(&mut self.canvas, saved_canvas);
        self.svg_mask_mode = outer_mask_mode;
        image
    }

    /// Resolve and paint an SVG `<use>` element. The referenced element is
    /// cloned in place: `x`/`y` add a translation, and for `<svg>`/`<symbol>`
    /// targets `width`/`height` establish the viewport (with the target's
    /// `viewBox` and `preserveAspectRatio`). Resolution increments the
    /// shared reference depth, so use-of-use chains work and cycles stop
    /// at `SVG_RESOLUTION_DEPTH_CAP`. External (non-`#`) references paint
    /// from the SVG documents fetched by the render image pipeline
    /// (`external_documents`, keyed by resolved URL without fragment):
    /// a `#fragment` selects that element in the external document, and
    /// a bare URL selects its root `<svg>`. The painter itself performs
    /// no fetching, so external references only paint when the pipeline
    /// collected them (`load_images` enabled).
    fn paint_svg_use(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
        depth: u32,
    ) {
        if depth >= SVG_RESOLUTION_DEPTH_CAP {
            return;
        }
        let Some(href) = svg_href(self.doc(), node).map(|value| value.trim().to_owned()) else {
            return;
        };
        if href.is_empty() {
            return;
        }
        let x = svg_number_pct(self.doc(), node, "x", self.svg_viewport_width()).unwrap_or(0.0);
        let y = svg_number_pct(self.doc(), node, "y", self.svg_viewport_height()).unwrap_or(0.0);
        let use_width =
            svg_number_pct(self.doc(), node, "width", self.svg_viewport_width())
                .filter(|value| *value > 0.0);
        let use_height =
            svg_number_pct(self.doc(), node, "height", self.svg_viewport_height())
                .filter(|value| *value > 0.0);
        if let Some(id) = href.strip_prefix('#') {
            let id = id.trim();
            if id.is_empty() {
                return;
            }
            let Some(target) = self.doc().get_element_by_id(id) else {
                return;
            };
            self.paint_svg_use_target(
                target,
                transform,
                x,
                y,
                use_width,
                use_height,
                style,
                opacity,
                depth,
            );
            return;
        }
        let Some((index, fragment)) = self.external_document_index(&href) else {
            return;
        };
        let Some(target) =
            external_svg_target(&self.external_documents[index].document, fragment.as_deref())
        else {
            return;
        };
        let previous = self.active_external.get();
        self.active_external.set(Some(index));
        self.paint_svg_use_target(
            target,
            transform,
            x,
            y,
            use_width,
            use_height,
            style,
            opacity,
            depth,
        );
        self.active_external.set(previous);
    }

    /// Paint a `<use>` target (in the active document) cloned at
    /// (`x`, `y`) under `transform`. `use_width`/`use_height` are the
    /// `<use>` element's own positive `width`/`height` (already resolved
    /// against the referencing viewport), used only for
    /// `<svg>`/`<symbol>` targets.
    #[allow(clippy::too_many_arguments)]
    fn paint_svg_use_target(
        &mut self,
        target: NodeId,
        transform: SvgTransform,
        x: f32,
        y: f32,
        use_width: Option<f32>,
        use_height: Option<f32>,
        style: &SvgStyle,
        opacity: f32,
        depth: u32,
    ) {
        let use_transform = transform.combine(&SvgTransform::translation(x, y));
        let target_tag = self.doc().tag_name(target).unwrap_or("").to_owned();
        if target_tag == "svg" || target_tag == "symbol" {
            let view_box = self.doc()
                .get_attribute(target, "viewBox")
                .and_then(parse_view_box);
            let positive = |name: &str, base: f32| {
                svg_number_pct(self.doc(), target, name, base).filter(|value| *value > 0.0)
            };
            let viewport_width = use_width
                .or_else(|| positive("width", self.svg_viewport_width()))
                .or_else(|| view_box.map(|value| value.2))
                .unwrap_or(100.0);
            let viewport_height = use_height
                .or_else(|| positive("height", self.svg_viewport_height()))
                .or_else(|| view_box.map(|value| value.3))
                .unwrap_or(100.0);
            let local = match view_box {
                Some(view_box) => svg_viewport_transform(
                    view_box,
                    viewport_width,
                    viewport_height,
                    self.doc().get_attribute(target, "preserveAspectRatio"),
                ),
                None => SvgTransform::identity(0.0, 0.0),
            };
            let mut combined = use_transform.combine(&local);
            if let Some(value) = self.doc().get_attribute(target, "transform") {
                combined = combined.combine(&parse_svg_transform(value));
            }
            let target_style = self.svg_style(target, style);
            // Percentages inside the instantiated viewport resolve
            // against its size in the new user space: the target's
            // viewBox size, or the established viewport size when there
            // is no viewBox.
            let viewport_size = match view_box {
                Some((_, _, width, height)) if width > 0.0 && height > 0.0 => (width, height),
                _ => (viewport_width, viewport_height),
            };
            self.svg_viewports.push(viewport_size);
            self.paint_svg_children(target, combined, &target_style, opacity, depth + 1);
            self.svg_viewports.pop();
        } else {
            // `width`/`height` do not apply to non-`<svg>`/`<symbol>` targets.
            let mut target_transform = use_transform;
            if let Some(value) = self.doc().get_attribute(target, "transform") {
                target_transform = use_transform.combine(&parse_svg_transform(value));
            }
            let target_style = self.svg_style(target, style);
            // The target's own filter/mask/clip-path apply to the clone
            // (the raw paint below would bypass the child-loop checks).
            if (self.svg_filter_target(target).is_some() || self.svg_mask_target(target).is_some())
                && depth + 1 < SVG_RESOLUTION_DEPTH_CAP
            {
                self.paint_svg_element_effects(
                    target,
                    target_transform,
                    &target_style,
                    opacity,
                    depth + 1,
                );
            } else if depth + 1 < SVG_RESOLUTION_DEPTH_CAP
                && let Some(clip_node) = self.svg_clip_path_target(target)
            {
                self.paint_svg_element_clipped(
                    target,
                    target_transform,
                    &target_style,
                    opacity,
                    clip_node,
                    depth + 1,
                );
            } else {
                self.paint_svg_element(target, target_transform, &target_style, opacity, depth + 1);
            }
        }
    }

    /// Paint an SVG `<image>`. The source comes from the already-loaded page
    /// images map (exact or base-resolved URL); failing that, `data:` URLs
    /// are decoded by the painter itself. http(s) raster images paint when
    /// the render image pipeline collected them (`load_images` collects
    /// `<image>` hrefs). When the fetched bytes are an SVG document
    /// instead of a raster, the document is painted as a vector image
    /// into the image viewport (see `paint_svg_external_image`).
    /// `width`/`height` default to 0 (not rendered) per SVG 1.1.
    fn paint_svg_image(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
    ) {
        let Some(href) = svg_href(self.doc(), node).map(|value| value.trim().to_owned()) else {
            return;
        };
        if href.is_empty() || href.starts_with('#') {
            return;
        }
        let x = svg_number_pct(self.doc(), node, "x", self.svg_viewport_width()).unwrap_or(0.0);
        let y = svg_number_pct(self.doc(), node, "y", self.svg_viewport_height()).unwrap_or(0.0);
        let width =
            svg_number_pct(self.doc(), node, "width", self.svg_viewport_width()).unwrap_or(0.0);
        let height =
            svg_number_pct(self.doc(), node, "height", self.svg_viewport_height()).unwrap_or(0.0);
        if !(width > 0.0 && height > 0.0) {
            return;
        }
        if self.svg_mask_mode {
            let outline = [
                transform.map(x, y),
                transform.map(x + width, y),
                transform.map(x + width, y + height),
                transform.map(x, y + height),
            ];
            let paint = ResolvedPaint::Solid(Color::WHITE);
            self.fill_path(
                std::slice::from_ref(&outline.to_vec()),
                &paint,
                opacity,
                FillRule::NonZero,
            );
            return;
        }
        let Some(image) = self
            .lookup_image(&href)
            .or_else(|| decode_svg_data_image(&href).map(Arc::new))
        else {
            let preserve_aspect_ratio = self
                .doc()
                .get_attribute(node, "preserveAspectRatio")
                .map(str::to_owned);
            self.paint_svg_external_image(
                &href,
                preserve_aspect_ratio,
                transform,
                style,
                opacity,
                x,
                y,
                width,
                height,
            );
            return;
        };
        let effective_opacity = opacity * style.opacity;
        let (viewport, placement) = svg_image_placement(
            self.doc(),
            node,
            x,
            y,
            width,
            height,
            image.width() as f32,
            image.height() as f32,
        );
        let fills_viewport = (placement.x - viewport.x).abs() < 0.01
            && (placement.y - viewport.y).abs() < 0.01
            && (placement.width - viewport.width).abs() < 0.01
            && (placement.height - viewport.height).abs() < 0.01;
        if transform.is_axis_aligned() && transform.a > 0.0 && transform.d > 0.0 && fills_viewport {
            let (x0, y0) = transform.map(x, y);
            let (x1, y1) = transform.map(x + width, y + height);
            self.draw_image(
                &image,
                Rect {
                    x: x0.min(x1),
                    y: y0.min(y1),
                    width: (x1 - x0).abs(),
                    height: (y1 - y0).abs(),
                },
                effective_opacity,
            );
            return;
        }
        // General path (affine transform, flip, or letterboxed/sliced
        // placement): sample per destination pixel through the inverse.
        let Some(inverse) = transform.inverse() else {
            return;
        };
        let bounds = transform
            .transformed_bounds(x, y, width, height)
            .intersection(&self.effective_clip().unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                width: self.canvas.width() as f32,
                height: self.canvas.height() as f32,
            }))
            .intersection(&Rect {
                x: 0.0,
                y: 0.0,
                width: self.canvas.width() as f32,
                height: self.canvas.height() as f32,
            });
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(self.canvas.width() as f32) as u32;
        let y1 = bounds.bottom().ceil().min(self.canvas.height() as f32) as u32;
        for py in y0..y1 {
            for px in x0..x1 {
                let (ux, uy) = inverse.map(px as f32 + 0.5, py as f32 + 0.5);
                if ux < x || ux > x + width || uy < y || uy > y + height {
                    continue;
                }
                let u = (ux - placement.x) / placement.width.max(1e-6);
                let v = (uy - placement.y) / placement.height.max(1e-6);
                if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                    continue;
                }
                let sx = (u * image.width() as f32).floor() as u32;
                let sy = (v * image.height() as f32).floor() as u32;
                let source = image.get_pixel(
                    sx.min(image.width().saturating_sub(1)),
                    sy.min(image.height().saturating_sub(1)),
                );
                if source[3] == 0 {
                    continue;
                }
                let alpha = (source[3] as f32 / 255.0) * effective_opacity;
                let pixel = self.canvas.get_pixel_mut(px, py);
                blend_pixel(pixel, [source[0], source[1], source[2]], alpha);
            }
        }
    }

    /// Paint an `<image>` whose fetched bytes are an SVG document (no
    /// raster decode): the document's root `<svg>` (or the `#fragment`
    /// element) is painted as a vector image into the image viewport
    /// `(x, y, width, height)`, honouring the image element's
    /// `preserveAspectRatio` for `<svg>`/`<symbol>` targets. Non-svg
    /// fragment targets paint unscaled at `(x, y)` (best effort).
    /// Requires the document to have been collected by the render image
    /// pipeline; otherwise this is a no-op.
    #[allow(clippy::too_many_arguments)]
    fn paint_svg_external_image(
        &mut self,
        href: &str,
        preserve_aspect_ratio: Option<String>,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) {
        let Some((index, fragment)) = self.external_document_index(href) else {
            return;
        };
        let (target, target_tag, view_box, target_transform) = {
            let document = &self.external_documents[index].document;
            let Some(target) = external_svg_target(document, fragment.as_deref()) else {
                return;
            };
            (
                target,
                document.tag_name(target).unwrap_or("").to_owned(),
                document
                    .get_attribute(target, "viewBox")
                    .and_then(parse_view_box),
                document
                    .get_attribute(target, "transform")
                    .map(parse_svg_transform),
            )
        };
        let previous = self.active_external.get();
        self.active_external.set(Some(index));
        let target_style = self.svg_style(target, style);
        let base = transform.combine(&SvgTransform::translation(x, y));
        if target_tag == "svg" || target_tag == "symbol" {
            let local = match view_box {
                Some(view_box) => svg_viewport_transform(
                    view_box,
                    width,
                    height,
                    preserve_aspect_ratio.as_deref(),
                ),
                None => SvgTransform::identity(0.0, 0.0),
            };
            let mut combined = base.combine(&local);
            if let Some(local_transform) = target_transform {
                combined = combined.combine(&local_transform);
            }
            let viewport_size = match view_box {
                Some((_, _, vb_width, vb_height)) if vb_width > 0.0 && vb_height > 0.0 => {
                    (vb_width, vb_height)
                }
                _ => (width, height),
            };
            self.svg_viewports.push(viewport_size);
            self.paint_svg_children(target, combined, &target_style, opacity, 0);
            self.svg_viewports.pop();
        } else {
            let mut combined = base;
            if let Some(local_transform) = target_transform {
                combined = combined.combine(&local_transform);
            }
            self.paint_svg_element(target, combined, &target_style, opacity, 0);
        }
        self.active_external.set(previous);
    }

    /// Paint SVG text under a non-axis-aligned (rotated/sheared/flipped)
    /// transform by rasterizing the glyphs into a transparent offscreen
    /// buffer at a uniform font scale and sampling it through the inverse
    /// transform. Like the axis-aligned path, gradient fills sample a
    /// single colour at the text origin.
    fn paint_svg_text_transformed(
        &mut self,
        node: NodeId,
        transform: SvgTransform,
        style: &SvgStyle,
        opacity: f32,
    ) {
        let text = self.doc().text_content(node);
        if text.is_empty() {
            return;
        }
        let user_x = svg_number_pct(self.doc(), node, "x", self.svg_viewport_width()).unwrap_or(0.0);
        let user_y =
            svg_number_pct(self.doc(), node, "y", self.svg_viewport_height()).unwrap_or(0.0);
        let (origin_x, origin_y) = transform.map(user_x, user_y);
        let mask_fill = Some(SvgPaint::Solid(Color::WHITE));
        let fill_source = if self.svg_mask_mode {
            &mask_fill
        } else {
            &style.fill
        };
        let point = Rect {
            x: origin_x,
            y: origin_y,
            width: 1.0,
            height: 1.0,
        };
        let Some(paint) = self.resolve_svg_paint(fill_source, point, transform) else {
            return;
        };
        let Some(inverse) = transform.inverse() else {
            return;
        };
        let base_size = svg_number(self.doc(), node, "font-size").unwrap_or(16.0);
        if !(base_size > 0.0 && base_size.is_finite()) {
            return;
        }
        let scale_mag = transform.determinant().abs().sqrt();
        if !(scale_mag > 1e-6 && scale_mag.is_finite()) {
            return;
        }
        let color = paint.sample(origin_x, origin_y);
        let mut probe_style = ComputedStyle::initial();
        probe_style.color = color;
        probe_style.font_size = base_size;
        let width_user = self.fonts.text_width(&text, &probe_style);
        if !(width_user > 0.0) {
            return;
        }
        let start_x_user = match self.doc()
            .get_attribute(node, "text-anchor")
            .unwrap_or("start")
        {
            "middle" => user_x - width_user / 2.0,
            "end" => user_x - width_user,
            _ => user_x,
        };
        let mut text_style = ComputedStyle::initial();
        text_style.color = color;
        text_style.font_size = base_size * scale_mag;
        let ascent = self.fonts.ascent(&text_style);
        let descent = self.fonts.descent(&text_style);
        let pad_x = text_style.font_size * 0.35 + 2.0;
        let pad_top = text_style.font_size * 0.35 + 2.0;
        let temp_width_f = width_user * scale_mag + pad_x * 2.0;
        let temp_height_f = ascent + descent + pad_top * 2.0;
        if !temp_width_f.is_finite()
            || !temp_height_f.is_finite()
            || temp_width_f > 8192.0
            || temp_height_f > 8192.0
        {
            return;
        }
        let temp_width = temp_width_f.ceil().max(1.0) as u32;
        let temp_height = temp_height_f.ceil().max(1.0) as u32;
        if (temp_width as u64) * (temp_height as u64) > 4_000_000 {
            return;
        }
        let baseline_temp = pad_top + ascent;
        let saved_canvas = std::mem::replace(
            &mut self.canvas,
            RgbaImage::from_pixel(temp_width, temp_height, Rgba([0, 0, 0, 0])),
        );
        let saved_clip = std::mem::take(&mut self.clip);
        self.draw_text(&text, pad_x, baseline_temp, &text_style, opacity);
        self.clip = saved_clip;
        let temp = std::mem::replace(&mut self.canvas, saved_canvas);

        let canvas_rect = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        };
        let bounds = transform
            .transformed_bounds(
                start_x_user,
                user_y - base_size,
                width_user,
                base_size * 1.35,
            )
            .intersection(&self.effective_clip().unwrap_or(canvas_rect))
            .intersection(&canvas_rect);
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(canvas_rect.width) as u32;
        let y1 = bounds.bottom().ceil().min(canvas_rect.height) as u32;
        for py in y0..y1 {
            for px in x0..x1 {
                let (ux, uy) = inverse.map(px as f32 + 0.5, py as f32 + 0.5);
                let tx = (pad_x + (ux - start_x_user) * scale_mag).floor();
                let ty = (baseline_temp + (uy - user_y) * scale_mag).floor();
                if tx < 0.0 || ty < 0.0 || tx >= temp_width as f32 || ty >= temp_height as f32 {
                    continue;
                }
                let source = temp.get_pixel(tx as u32, ty as u32);
                if source[3] == 0 {
                    continue;
                }
                let pixel = self.canvas.get_pixel_mut(px, py);
                blend_pixel(
                    pixel,
                    [source[0], source[1], source[2]],
                    source[3] as f32 / 255.0,
                );
            }
        }
    }

    /// Fill an axis-aligned rect with elliptical corners from a paint.
    fn fill_rounded_rect_paint(
        &mut self,
        rect: Rect,
        rx: f32,
        ry: f32,
        paint: &ResolvedPaint,
        opacity: f32,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let canvas_bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        };
        let bounds = rect
            .intersection(&self.effective_clip().unwrap_or(canvas_bounds))
            .intersection(&canvas_bounds);
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(canvas_bounds.width) as u32;
        let y1 = bounds.bottom().ceil().min(canvas_bounds.height) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                if !elliptical_rounded_contains(rect, rx, ry, x as f32 + 0.5, y as f32 + 0.5) {
                    continue;
                }
                let color = paint.sample(x as f32 + 0.5, y as f32 + 0.5);
                let alpha = (color.a as f32 / 255.0) * opacity;
                if alpha <= 0.0 {
                    continue;
                }
                blend_pixel(
                    self.canvas.get_pixel_mut(x, y),
                    [color.r, color.g, color.b],
                    alpha,
                );
            }
        }
    }

    /// Stroke an axis-aligned rect with elliptical corners: the band
    /// between the rect inflated by half the stroke width and the rect
    /// shrunk by it (corner radii grow/shrink by the same amount).
    fn stroke_rounded_rect_paint(
        &mut self,
        rect: Rect,
        rx: f32,
        ry: f32,
        paint: &ResolvedPaint,
        width: f32,
        opacity: f32,
    ) {
        let half = width.max(1.0) / 2.0;
        let outer = Rect {
            x: rect.x - half,
            y: rect.y - half,
            width: rect.width + 2.0 * half,
            height: rect.height + 2.0 * half,
        };
        let inner = Rect {
            x: rect.x + half,
            y: rect.y + half,
            width: (rect.width - 2.0 * half).max(0.0),
            height: (rect.height - 2.0 * half).max(0.0),
        };
        let canvas_bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        };
        let bounds = outer
            .intersection(&self.effective_clip().unwrap_or(canvas_bounds))
            .intersection(&canvas_bounds);
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(canvas_bounds.width) as u32;
        let y1 = bounds.bottom().ceil().min(canvas_bounds.height) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                if !elliptical_rounded_contains(outer, rx + half, ry + half, px, py) {
                    continue;
                }
                if elliptical_rounded_contains(
                    inner,
                    (rx - half).max(0.0),
                    (ry - half).max(0.0),
                    px,
                    py,
                ) {
                    continue;
                }
                let color = paint.sample(px, py);
                let alpha = (color.a as f32 / 255.0) * opacity;
                if alpha <= 0.0 {
                    continue;
                }
                blend_pixel(
                    self.canvas.get_pixel_mut(x, y),
                    [color.r, color.g, color.b],
                    alpha,
                );
            }
        }
    }

    fn stroke_rect(&mut self, rect: Rect, paint: &ResolvedPaint, width: f32, opacity: f32) {
        let width = width.max(1.0);
        self.fill_rect_paint(
            Rect {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: width,
            },
            paint,
            opacity,
        );
        self.fill_rect_paint(
            Rect {
                x: rect.x,
                y: rect.bottom() - width,
                width: rect.width,
                height: width,
            },
            paint,
            opacity,
        );
        self.fill_rect_paint(
            Rect {
                x: rect.x,
                y: rect.y,
                width,
                height: rect.height,
            },
            paint,
            opacity,
        );
        self.fill_rect_paint(
            Rect {
                x: rect.right() - width,
                y: rect.y,
                width,
                height: rect.height,
            },
            paint,
            opacity,
        );
    }

    /// Fill a rectangle with a solid or gradient paint.
    fn fill_rect_paint(&mut self, rect: Rect, paint: &ResolvedPaint, opacity: f32) {
        if let ResolvedPaint::Solid(color) = paint {
            self.fill_rect(rect, *color, opacity);
            return;
        }
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let canvas_bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        };
        let bounds = {
            let clipped = match self.effective_clip() {
                Some(clip) => rect.intersection(&clip),
                None => rect,
            };
            clipped.intersection(&canvas_bounds)
        };
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return;
        }
        let x0 = bounds.x.floor().max(0.0) as u32;
        let y0 = bounds.y.floor().max(0.0) as u32;
        let x1 = bounds.right().ceil().min(canvas_bounds.width) as u32;
        let y1 = bounds.bottom().ceil().min(canvas_bounds.height) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let color = paint.sample(x as f32 + 0.5, y as f32 + 0.5);
                let alpha = (color.a as f32 / 255.0) * opacity;
                if alpha <= 0.0 {
                    continue;
                }
                blend_pixel(
                    self.canvas.get_pixel_mut(x, y),
                    [color.r, color.g, color.b],
                    alpha,
                );
            }
        }
    }

    fn fill_ellipse(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        paint: &ResolvedPaint,
        opacity: f32,
    ) {
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        let clip = self.effective_clip().unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        let left = (cx - rx).floor().max(clip.x).max(0.0) as u32;
        let right = (cx + rx)
            .ceil()
            .min(clip.right())
            .min(self.canvas.width() as f32) as u32;
        let top = (cy - ry).floor().max(clip.y).max(0.0) as u32;
        let bottom = (cy + ry)
            .ceil()
            .min(clip.bottom())
            .min(self.canvas.height() as f32) as u32;
        for y in top..bottom {
            for x in left..right {
                let dx = (x as f32 + 0.5 - cx) / rx;
                let dy = (y as f32 + 0.5 - cy) / ry;
                if dx * dx + dy * dy > 1.0 {
                    continue;
                }
                let color = paint.sample(x as f32 + 0.5, y as f32 + 0.5);
                let alpha = (color.a as f32 / 255.0) * opacity;
                if alpha <= 0.0 {
                    continue;
                }
                blend_pixel(
                    self.canvas.get_pixel_mut(x, y),
                    [color.r, color.g, color.b],
                    alpha,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_ellipse(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        paint: &ResolvedPaint,
        width: f32,
        opacity: f32,
    ) {
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        let steps = ((rx.max(ry) * 6.0) as usize).clamp(16, 512);
        for step in 0..steps {
            let angle = step as f32 / steps as f32 * std::f32::consts::TAU;
            self.fill_ellipse(
                cx + angle.cos() * rx,
                cy + angle.sin() * ry,
                width / 2.0,
                width / 2.0,
                paint,
                opacity,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_line(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        paint: &ResolvedPaint,
        width: f32,
        opacity: f32,
    ) {
        let dx = x2 - x1;
        let dy = y2 - y1;
        let length = (dx * dx + dy * dy).sqrt();
        let steps = (length * 2.0).ceil().max(1.0) as usize;
        let radius = width.max(1.0) / 2.0;
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            self.fill_ellipse(x1 + dx * t, y1 + dy * t, radius, radius, paint, opacity);
        }
    }

    fn stroke_polyline(
        &mut self,
        points: &[(f32, f32)],
        paint: &ResolvedPaint,
        width: f32,
        opacity: f32,
    ) {
        for pair in points.windows(2) {
            self.stroke_line(
                pair[0].0, pair[0].1, pair[1].0, pair[1].1, paint, width, opacity,
            );
        }
    }

    /// Fill one or more polygons with the given fill rule.
    fn fill_path(
        &mut self,
        subpaths: &[Vec<(f32, f32)>],
        paint: &ResolvedPaint,
        opacity: f32,
        rule: FillRule,
    ) {
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for points in subpaths {
            for (_, y) in points {
                min_y = min_y.min(*y);
                max_y = max_y.max(*y);
            }
        }
        if !min_y.is_finite() || !max_y.is_finite() {
            return;
        }
        let min_y = min_y.floor().max(0.0) as i32;
        let max_y = max_y.ceil().min(self.canvas.height() as f32) as i32;
        for y in min_y..max_y {
            let scan = y as f32 + 0.5;
            let mut crossings: Vec<(f32, i32)> = Vec::new();
            for points in subpaths {
                if points.len() < 2 {
                    continue;
                }
                for pair in points
                    .iter()
                    .zip(points.iter().cycle().skip(1))
                    .take(points.len())
                {
                    let (x1, y1) = *pair.0;
                    let (x2, y2) = *pair.1;
                    if y1 == y2 {
                        continue;
                    }
                    if (y1 <= scan && y2 > scan) || (y2 <= scan && y1 > scan) {
                        let t = (scan - y1) / (y2 - y1);
                        crossings.push((x1 + t * (x2 - x1), if y2 > y1 { 1 } else { -1 }));
                    }
                }
            }
            crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            match rule {
                FillRule::EvenOdd => {
                    for pair in crossings.chunks(2) {
                        if let [(left, _), (right, _)] = pair {
                            self.fill_span(y, *left, *right, paint, opacity);
                        }
                    }
                }
                FillRule::NonZero => {
                    let mut winding = 0i32;
                    for index in 0..crossings.len().saturating_sub(1) {
                        winding += crossings[index].1;
                        if winding != 0 {
                            self.fill_span(
                                y,
                                crossings[index].0,
                                crossings[index + 1].0,
                                paint,
                                opacity,
                            );
                        }
                    }
                }
            }
        }
    }

    fn fill_span(&mut self, y: i32, x0: f32, x1: f32, paint: &ResolvedPaint, opacity: f32) {
        let canvas_width = self.canvas.width() as i32;
        let mut left = x0.floor() as i32;
        let mut right = x1.ceil() as i32;
        if let Some(clip) = self.effective_clip() {
            left = left.max(clip.x.floor() as i32);
            right = right.min(clip.right().ceil() as i32);
        }
        left = left.max(0);
        right = right.min(canvas_width);
        if right <= left || y < 0 || y >= self.canvas.height() as i32 {
            return;
        }
        if let ResolvedPaint::Solid(color) = paint {
            self.fill_rect(
                Rect {
                    x: left as f32,
                    y: y as f32,
                    width: (right - left) as f32,
                    height: 1.0,
                },
                *color,
                opacity,
            );
            return;
        }
        for x in left..right {
            let color = paint.sample(x as f32 + 0.5, y as f32 + 0.5);
            let alpha = (color.a as f32 / 255.0) * opacity;
            if alpha <= 0.0 {
                continue;
            }
            blend_pixel(
                self.canvas.get_pixel_mut(x as u32, y as u32),
                [color.r, color.g, color.b],
                alpha,
            );
        }
    }

    fn draw_text(
        &mut self,
        text: &str,
        x: f32,
        baseline: f32,
        style: &crate::engine::css::ComputedStyle,
        opacity: f32,
    ) {
        let font = self.fonts.font_for(style);
        let italic = style.font_style == FontStyle::Italic;
        let color_alpha = (style.color.a as f32 / 255.0) * opacity;
        let space_advance = font.metrics(' ', style.font_size).advance_width;
        let mut pen = x;
        for ch in text.chars() {
            if ch == '\t' {
                pen += space_advance * 4.0;
                continue;
            }
            let (metrics, bitmap) = font.rasterize(ch, style.font_size);
            if ch.is_whitespace() || metrics.width == 0 || metrics.height == 0 {
                pen += metrics.advance_width;
                continue;
            }
            let gx = pen + metrics.xmin as f32;
            let gy = baseline - (metrics.height as f32 + metrics.ymin as f32);
            self.blit_glyph(
                &bitmap,
                metrics.width,
                metrics.height,
                gx,
                gy,
                style.color,
                color_alpha,
                italic,
            );
            pen += metrics.advance_width;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_glyph(
        &mut self,
        bitmap: &[u8],
        width: usize,
        height: usize,
        x: f32,
        y: f32,
        color: Color,
        opacity: f32,
        italic: bool,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let clip = self.effective_clip().unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        let shear = if italic { 0.2 } else { 0.0 };
        for row in 0..height {
            let dy = y + row as f32;
            if dy < clip.y || dy >= clip.bottom() {
                continue;
            }
            let row_x = x + shear * (height - row) as f32;
            for col in 0..width {
                let coverage = bitmap[row * width + col];
                if coverage == 0 {
                    continue;
                }
                let dx = row_x + col as f32;
                if dx < clip.x || dx >= clip.right() {
                    continue;
                }
                let px = dx as u32;
                let py = dy as u32;
                if px >= self.canvas.width() || py >= self.canvas.height() {
                    continue;
                }
                let alpha = (coverage as f32 / 255.0) * opacity;
                let pixel = self.canvas.get_pixel_mut(px, py);
                blend_pixel(pixel, [color.r, color.g, color.b], alpha);
            }
        }
    }

    fn lookup_image(&self, url: &str) -> Option<Arc<RgbaImage>> {
        if let Some(image) = self.images.get(url) {
            return Some(Arc::clone(image));
        }
        // Resolve against the active document's base (an external SVG
        // document's fetch URL while painting its content, else the
        // page URL), then the page URL, and try the fragment-less URL
        // as a final fallback (the loader also stores that key).
        let mut candidates: Vec<String> = Vec::new();
        for base in [self.active_base_url(), self.base_url] {
            if let Some(base) = base
                && let Ok(resolved) = base.join(url)
            {
                candidates.push(resolved.as_str().to_owned());
            }
        }
        if let Some((part, _)) = url.split_once('#')
            && !part.is_empty()
        {
            candidates.push(part.to_owned());
            if let Some(base) = self.active_base_url()
                && let Ok(resolved) = base.join(part)
            {
                candidates.push(resolved.as_str().to_owned());
            }
        }
        for candidate in &candidates {
            if let Some(image) = self.images.get(candidate) {
                return Some(Arc::clone(image));
            }
        }
        None
    }

    fn draw_image(&mut self, image: &RgbaImage, dest: Rect, opacity: f32) {
        if dest.width <= 0.0 || dest.height <= 0.0 {
            return;
        }
        let width = dest.width.round().max(1.0) as u32;
        let height = dest.height.round().max(1.0) as u32;
        if image.width() == width && image.height() == height {
            self.blit_image(image, dest.x, dest.y, opacity);
            return;
        }
        let scaled = imageops::resize(image, width, height, imageops::FilterType::Triangle);
        self.blit_image(&scaled, dest.x, dest.y, opacity);
    }

    fn blit_image(&mut self, source: &RgbaImage, x: f32, y: f32, opacity: f32) {
        let clip = self.effective_clip().unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width() as f32,
            height: self.canvas.height() as f32,
        });
        let dest = Rect {
            x,
            y,
            width: source.width() as f32,
            height: source.height() as f32,
        };
        let visible = dest.intersection(&clip);
        if visible.width <= 0.0 || visible.height <= 0.0 {
            return;
        }
        let x0 = visible.x.floor().max(0.0) as u32;
        let y0 = visible.y.floor().max(0.0) as u32;
        let x1 = (visible.right().ceil() as u32).min(x as u32 + source.width());
        let y1 = (visible.bottom().ceil() as u32).min(y as u32 + source.height());
        let origin_x = x as u32;
        let origin_y = y as u32;
        for py in y0..y1 {
            for px in x0..x1 {
                if px >= self.canvas.width() || py >= self.canvas.height() {
                    continue;
                }
                let sx = px
                    .saturating_sub(origin_x)
                    .min(source.width().saturating_sub(1));
                let sy = py
                    .saturating_sub(origin_y)
                    .min(source.height().saturating_sub(1));
                let source_pixel = source.get_pixel(sx, sy);
                if source_pixel[3] == 0 {
                    continue;
                }
                let alpha = (source_pixel[3] as f32 / 255.0) * opacity;
                let pixel = self.canvas.get_pixel_mut(px, py);
                blend_pixel(
                    pixel,
                    [source_pixel[0], source_pixel[1], source_pixel[2]],
                    alpha,
                );
            }
        }
    }
}

fn resolve_radius(box_: &LayoutBox, viewport: Viewport) -> f32 {
    radius_for_style(&box_.style, box_.rect, viewport)
}

fn radius_for_style(style: &ComputedStyle, rect: Rect, viewport: Viewport) -> f32 {
    let radius = style.border_radius.resolve(
        style.font_size,
        style.font_size,
        viewport,
        rect.width.min(rect.height),
    );
    radius.unwrap_or(0.0).max(0.0)
}

/// The effective `rotate()` angle for a box, normalised to (-180, 180]
/// degrees, or `None` when there is no (non-trivial) rotation to paint.
fn rotation_degrees(box_: &LayoutBox) -> Option<f32> {
    if box_.rect.width <= 0.0 || box_.rect.height <= 0.0 {
        return None;
    }
    let mut deg = box_.style.transform.rotate_deg.rem_euclid(360.0);
    if deg > 180.0 {
        deg -= 360.0;
    }
    if deg.abs() < 0.001 { None } else { Some(deg) }
}

fn shadow_length_px(length: Length, style: &ComputedStyle, viewport: Viewport) -> f32 {
    length
        .resolve(style.font_size, style.font_size, viewport, 0.0)
        .unwrap_or(0.0)
}

/// Signed distance to a rounded rectangle (negative inside), using the
/// standard rounded-box SDF. `radius` is clamped to half the smaller side.
fn rounded_rect_sdf(px: f32, py: f32, rect: Rect, radius: f32) -> f32 {
    let radius = radius.min(rect.width / 2.0).min(rect.height / 2.0).max(0.0);
    let centre_x = rect.x + rect.width / 2.0;
    let centre_y = rect.y + rect.height / 2.0;
    let qx = (px - centre_x).abs() - (rect.width / 2.0 - radius);
    let qy = (py - centre_y).abs() - (rect.height / 2.0 - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// Blur falloff around a shape edge at signed distance `sd`: 1 well inside,
/// 0 well outside, smoothstep transition over `blur` centred on the edge.
fn shadow_coverage(sd: f32, blur: f32) -> f32 {
    if blur <= 0.5 {
        return if sd <= 0.0 { 1.0 } else { 0.0 };
    }
    let t = (0.5 - sd / blur).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Translate a cloned layout subtree by (`dx`, `dy`) in place, for painting
/// it into the rotation offscreen buffer at a shifted origin.
fn shift_layout_box(box_: &mut LayoutBox, dx: f32, dy: f32) {
    box_.rect.x += dx;
    box_.rect.y += dy;
    for line in &mut box_.lines {
        line.y += dy;
        line.baseline += dy;
        for fragment in &mut line.fragments {
            fragment.x += dx;
        }
    }
    for child in &mut box_.children {
        shift_layout_box(child, dx, dy);
    }
    for atomic in &mut box_.atomics {
        shift_layout_box(atomic, dx, dy);
    }
}

fn rounded_contains(rect: Rect, radius: f32, x: f32, y: f32) -> bool {
    if x < rect.x || x > rect.right() || y < rect.y || y > rect.bottom() {
        return false;
    }
    let radius = radius.min(rect.width / 2.0).min(rect.height / 2.0);
    if radius <= 0.0 {
        return true;
    }
    let corners = [
        (
            rect.x + radius,
            rect.y + radius,
            x < rect.x + radius && y < rect.y + radius,
        ),
        (
            rect.right() - radius,
            rect.y + radius,
            x > rect.right() - radius && y < rect.y + radius,
        ),
        (
            rect.x + radius,
            rect.bottom() - radius,
            x < rect.x + radius && y > rect.bottom() - radius,
        ),
        (
            rect.right() - radius,
            rect.bottom() - radius,
            x > rect.right() - radius && y > rect.bottom() - radius,
        ),
    ];
    for (cx, cy, in_corner) in corners {
        if in_corner {
            let dx = x - cx;
            let dy = y - cy;
            return dx * dx + dy * dy <= radius * radius;
        }
    }
    true
}

/// Maximum `<use>` / `clip-path` resolution nesting. Ordinary SVG nesting
/// (groups etc.) does not count towards this; only reference resolution
/// does, which also bounds cyclic references.
const SVG_RESOLUTION_DEPTH_CAP: u32 = 8;

/// Upper bound (in pixels) for the full-canvas offscreen buffers used for
/// SVG `clip-path` group masking. Larger canvases fall back to unclipped
/// painting (documented limit of the clip implementation).
const SVG_CLIP_MAX_PIXELS: u64 = 12_000_000;

/// Upper bound (in pixels) for the full-canvas offscreen buffers used for
/// SVG `filter`/`mask` group painting. Larger canvases fall back to
/// unfiltered/unmasked painting (documented limit), mirroring clip-path.
const SVG_FILTER_MAX_PIXELS: u64 = SVG_CLIP_MAX_PIXELS;

/// A 2D affine transform `(a, b, c, d, e, f)` mapping
/// `(x, y) -> (a*x + c*y + e, b*x + d*y + f)`.
#[derive(Clone, Copy, Debug)]
struct SvgTransform {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl SvgTransform {
    fn identity(offset_x: f32, offset_y: f32) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: offset_x,
            f: offset_y,
        }
    }

    fn translation(tx: f32, ty: f32) -> Self {
        Self::identity(tx, ty)
    }

    fn scaling(sx: f32, sy: f32) -> Self {
        Self {
            a: sx,
            b: 0.0,
            c: 0.0,
            d: sy,
            e: 0.0,
            f: 0.0,
        }
    }

    fn map(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// Composition `self ∘ local`: `local` is applied to the point first,
    /// then `self` (the usual SVG parent-after-child ordering).
    fn combine(self, local: &SvgTransform) -> Self {
        Self {
            a: self.a * local.a + self.c * local.b,
            b: self.b * local.a + self.d * local.b,
            c: self.a * local.c + self.c * local.d,
            d: self.b * local.c + self.d * local.d,
            e: self.a * local.e + self.c * local.f + self.e,
            f: self.b * local.e + self.d * local.f + self.f,
        }
    }

    /// Magnitude of the transformed x-axis (the local x scale factor).
    fn sx(self) -> f32 {
        (self.a * self.a + self.b * self.b).sqrt()
    }

    /// Magnitude of the transformed y-axis (the local y scale factor).
    fn sy(self) -> f32 {
        (self.c * self.c + self.d * self.d).sqrt()
    }

    fn determinant(self) -> f32 {
        self.a * self.d - self.b * self.c
    }

    /// Inverse transform, or `None` for a singular matrix.
    fn inverse(self) -> Option<SvgTransform> {
        let det = self.determinant();
        if det.abs() < 1e-12 || !det.is_finite() {
            return None;
        }
        Some(Self {
            a: self.d / det,
            b: -self.b / det,
            c: -self.c / det,
            d: self.a / det,
            e: (self.c * self.f - self.d * self.e) / det,
            f: (self.b * self.e - self.a * self.f) / det,
        })
    }

    fn is_identity(self) -> bool {
        self.a == 1.0
            && self.b == 0.0
            && self.c == 0.0
            && self.d == 1.0
            && self.e == 0.0
            && self.f == 0.0
    }

    /// True when there is no rotation/shear (only scale/translate/flip),
    /// so axis-aligned rasterizers remain applicable.
    fn is_axis_aligned(self) -> bool {
        self.b.abs() < 1e-4 && self.c.abs() < 1e-4
    }

    /// Page-space bounding box of a user-space rect under this transform.
    fn transformed_bounds(self, x: f32, y: f32, width: f32, height: f32) -> Rect {
        let corners = [
            self.map(x, y),
            self.map(x + width, y),
            self.map(x, y + height),
            self.map(x + width, y + height),
        ];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (cx, cy) in corners {
            min_x = min_x.min(cx);
            min_y = min_y.min(cy);
            max_x = max_x.max(cx);
            max_y = max_y.max(cy);
        }
        Rect {
            x: min_x,
            y: min_y,
            width: (max_x - min_x).max(0.0),
            height: (max_y - min_y).max(0.0),
        }
    }
}

#[derive(Clone)]
enum SvgPaint {
    Solid(Color),
    Reference(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillRule {
    NonZero,
    EvenOdd,
}

#[derive(Clone)]
enum ResolvedPaint {
    Solid(Color),
    Gradient(SvgGradient),
    Pattern(SvgPattern),
}

impl ResolvedPaint {
    fn sample(&self, x: f32, y: f32) -> Color {
        match self {
            ResolvedPaint::Solid(color) => *color,
            ResolvedPaint::Gradient(gradient) => gradient.sample(x, y),
            ResolvedPaint::Pattern(pattern) => pattern.sample(x, y),
        }
    }
}

#[derive(Clone)]
struct SvgGradient {
    geometry: SvgGradientGeometry,
    stops: Vec<SvgStop>,
    /// Maps a page-space sample point into gradient (geometry) space,
    /// i.e. the inverse of `transform ∘ gradientTransform` (userSpace)
    /// or `transform ∘ bbox ∘ gradientTransform` (objectBoundingBox).
    /// `None` when that composition is singular, in which case
    /// `geometry` is already in page space (the historical fallback,
    /// ignoring `gradientTransform`).
    sample_transform: Option<SvgTransform>,
}

#[derive(Clone, Copy)]
enum SvgGradientGeometry {
    Linear {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Radial {
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        /// Direction of the local x-axis in page space (for rotated
        /// `userSpaceOnUse` gradients); `(1, 0)` for axis-aligned ones.
        cos: f32,
        sin: f32,
    },
}

#[derive(Clone, Copy)]
struct SvgStop {
    offset: f32,
    color: Color,
}

/// A basic `<pattern>`: a repeating tile composed of filled rects and circles.
#[derive(Clone)]
struct SvgPattern {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    shapes: Vec<SvgPatternShape>,
    /// Maps a page-space sample point into tile space (the space
    /// `x`/`y`/`width`/`height` and the shapes live in), i.e. the
    /// inverse of `transform ∘ patternTransform` for
    /// `patternUnits=userSpaceOnUse`. For `objectBoundingBox` tiles the
    /// fields stay in page space (the historical behaviour) and this is
    /// the inverse of the page-conjugated `patternTransform`
    /// (`bbox ∘ patternTransform ∘ bbox^-1`), or `None` when there is
    /// no (invertible) `patternTransform`.
    sample_transform: Option<SvgTransform>,
}

#[derive(Clone, Copy)]
struct SvgPatternShape {
    kind: SvgPatternShapeKind,
    color: Color,
}

#[derive(Clone, Copy)]
enum SvgPatternShapeKind {
    Rect {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
    },
}

impl SvgPatternShape {
    fn contains(&self, x: f32, y: f32) -> bool {
        match self.kind {
            SvgPatternShapeKind::Rect {
                x: rx,
                y: ry,
                width,
                height,
            } => x >= rx && x < rx + width && y >= ry && y < ry + height,
            SvgPatternShapeKind::Circle { cx, cy, r } => {
                let dx = x - cx;
                let dy = y - cy;
                dx * dx + dy * dy <= r * r
            }
        }
    }
}

impl SvgPattern {
    fn sample(&self, x: f32, y: f32) -> Color {
        if self.width <= 0.0 || self.height <= 0.0 {
            return Color::TRANSPARENT;
        }
        let (x, y) = match self.sample_transform {
            Some(transform) => transform.map(x, y),
            None => (x, y),
        };
        let lx = (x - self.x).rem_euclid(self.width);
        let ly = (y - self.y).rem_euclid(self.height);
        for shape in &self.shapes {
            if shape.contains(lx, ly) {
                return shape.color;
            }
        }
        Color::TRANSPARENT
    }
}

impl SvgGradient {
    fn sample(&self, x: f32, y: f32) -> Color {
        let (x, y) = match self.sample_transform {
            Some(transform) => transform.map(x, y),
            None => (x, y),
        };
        let t = match self.geometry {
            SvgGradientGeometry::Linear { x0, y0, x1, y1 } => {
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len2 = dx * dx + dy * dy;
                if len2 <= f32::EPSILON {
                    0.0
                } else {
                    ((x - x0) * dx + (y - y0) * dy) / len2
                }
            }
            SvgGradientGeometry::Radial {
                cx,
                cy,
                rx,
                ry,
                cos,
                sin,
            } => {
                let dx = x - cx;
                let dy = y - cy;
                let lx = dx * cos + dy * sin;
                let ly = -dx * sin + dy * cos;
                let nx = lx / rx.max(1e-6);
                let ny = ly / ry.max(1e-6);
                (nx * nx + ny * ny).sqrt()
            }
        };
        self.color_at(t)
    }

    fn color_at(&self, t: f32) -> Color {
        let t = t.clamp(0.0, 1.0);
        let Some(first) = self.stops.first() else {
            return Color::TRANSPARENT;
        };
        if t <= first.offset {
            return first.color;
        }
        for pair in self.stops.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if t <= b.offset {
                let span = (b.offset - a.offset).max(f32::EPSILON);
                let f = ((t - a.offset) / span).clamp(0.0, 1.0);
                return lerp_svg_color(a.color, b.color, f);
            }
        }
        self.stops
            .last()
            .map(|stop| stop.color)
            .unwrap_or(first.color)
    }
}

fn lerp_svg_color(a: Color, b: Color, f: f32) -> Color {
    let mix = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * f)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color {
        r: mix(a.r, b.r),
        g: mix(a.g, b.g),
        b: mix(a.b, b.b),
        a: mix(a.a, b.a),
    }
}

#[derive(Clone)]
struct SvgStyle {
    fill: Option<SvgPaint>,
    stroke: Option<SvgPaint>,
    stroke_width: f32,
    opacity: f32,
    fill_opacity: f32,
    stroke_opacity: f32,
    fill_rule: FillRule,
}

impl Default for SvgStyle {
    fn default() -> Self {
        Self {
            fill: Some(SvgPaint::Solid(Color::BLACK)),
            stroke: None,
            stroke_width: 1.0,
            opacity: 1.0,
            fill_opacity: 1.0,
            stroke_opacity: 1.0,
            fill_rule: FillRule::NonZero,
        }
    }
}

fn svg_number(document: &Document, node: NodeId, name: &str) -> Option<f32> {
    document
        .get_attribute(node, name)
        .and_then(|value| value.trim().trim_end_matches("px").parse::<f32>().ok())
}

/// Like [`svg_number`], but a percentage value resolves against `base`
/// (the current SVG viewport size in user units along the relevant
/// axis; callers pass the width for x-like attributes, the height for
/// y-like ones, and the normalised diagonal for `<circle r>`). Absent
/// attributes and malformed percentages yield `None`, so callers apply
/// their usual defaults (`unwrap_or(0.0)`), matching prior behaviour.
/// Percentages in `points` lists and path data are not handled here:
/// they are invalid there per SVG 1.1 and remain unsupported.
fn svg_number_pct(document: &Document, node: NodeId, name: &str, base: f32) -> Option<f32> {
    let raw = document.get_attribute(node, name)?.trim();
    if let Some(percent) = raw.strip_suffix('%') {
        let value: f32 = percent.trim().parse().ok()?;
        if value.is_finite() && base.is_finite() {
            Some(value / 100.0 * base)
        } else {
            None
        }
    } else {
        raw.trim_end_matches("px").parse::<f32>().ok()
    }
}

/// Resolve an SVG paint value: `none`, a color, or `url(#id)`.
fn svg_paint(value: &str) -> Option<SvgPaint> {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix("url(") {
        let inner = rest.strip_suffix(')').unwrap_or(rest).trim();
        let inner = inner.trim_matches('"').trim_matches('\'');
        let id = inner.strip_prefix('#').unwrap_or(inner);
        if id.is_empty() {
            return None;
        }
        return Some(SvgPaint::Reference(id.to_owned()));
    }
    svg_color(value).map(SvgPaint::Solid)
}

/// Parse a gradient coordinate: plain numbers are used as-is for
/// `userSpaceOnUse` (or fractions for `objectBoundingBox`), percentages are
/// divided by 100.
fn svg_ratio(document: &Document, node: NodeId, name: &str, default: f32) -> f32 {
    let Some(value) = document.get_attribute(node, name) else {
        return default;
    };
    let value = value.trim();
    if let Some(percent) = value.strip_suffix('%') {
        return percent.trim().parse::<f32>().unwrap_or(default * 100.0) / 100.0;
    }
    value
        .trim_end_matches("px")
        .parse::<f32>()
        .unwrap_or(default)
}

fn points_bounds(points: &[(f32, f32)]) -> Option<Rect> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (x, y) in points {
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    if !min_x.is_finite() || !max_x.is_finite() {
        return None;
    }
    Some(Rect {
        x: min_x,
        y: min_y,
        width: (max_x - min_x).max(0.0),
        height: (max_y - min_y).max(0.0),
    })
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect {
        x,
        y,
        width: (right - x).max(0.0),
        height: (bottom - y).max(0.0),
    }
}

fn parse_view_box(value: &str) -> Option<(f32, f32, f32, f32)> {
    let values: Vec<f32> = value
        .split(|character: char| character.is_ascii_whitespace() || character == ',')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<f32>().ok())
        .collect();
    match values.as_slice() {
        [x, y, width, height] => Some((*x, *y, *width, *height)),
        _ => None,
    }
}

/// Scan a flat list of SVG numbers, tolerating comma/whitespace separators
/// as well as sign- or dot-separated values such as `translate(10-5.5)`.
fn svg_number_list(value: &str) -> Vec<f32> {
    let bytes = value.as_bytes();
    let mut numbers = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if !(byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.')) {
            index += 1;
            continue;
        }
        let start = index;
        if matches!(byte, b'+' | b'-') {
            index += 1;
        }
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
        }
        if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
            let mut exponent = index + 1;
            if exponent < bytes.len() && matches!(bytes[exponent], b'+' | b'-') {
                exponent += 1;
            }
            let digits_start = exponent;
            while exponent < bytes.len() && bytes[exponent].is_ascii_digit() {
                exponent += 1;
            }
            if exponent > digits_start {
                index = exponent;
            }
        }
        if let Ok(number) = value[start..index].parse::<f32>() {
            numbers.push(number);
        }
        if index == start {
            index += 1;
        }
    }
    numbers
}

/// Parse the first angle in a transform argument list, converting
/// `rad`/`grad`/`turn` suffixes to degrees (`deg` and unitless values
/// are already degrees). The number scanner used for the remaining
/// arguments simply skips the unit letters, so e.g. `1.57rad 100 100`
/// still yields centre `(100, 100)` from `svg_number_list`.
fn svg_angle_degrees(args: &str) -> f32 {
    let bytes = args.as_bytes();
    let mut index = 0usize;
    while index < bytes.len()
        && !(bytes[index].is_ascii_digit() || matches!(bytes[index], b'+' | b'-' | b'.'))
    {
        index += 1;
    }
    let start = index;
    if index < bytes.len() && matches!(bytes[index], b'+' | b'-') {
        index += 1;
    }
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
    }
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        let mut exponent = index + 1;
        if exponent < bytes.len() && matches!(bytes[exponent], b'+' | b'-') {
            exponent += 1;
        }
        let digits_start = exponent;
        while exponent < bytes.len() && bytes[exponent].is_ascii_digit() {
            exponent += 1;
        }
        if exponent > digits_start {
            index = exponent;
        }
    }
    let Ok(value) = args[start..index].parse::<f32>() else {
        return 0.0;
    };
    let unit_start = args[index..]
        .find(|character: char| character.is_ascii_alphabetic())
        .map(|offset| index + offset)
        .unwrap_or(args.len());
    let unit_end = args[unit_start..]
        .find(|character: char| !character.is_ascii_alphabetic())
        .map(|offset| unit_start + offset)
        .unwrap_or(args.len());
    match args[unit_start..unit_end].to_ascii_lowercase().as_str() {
        "rad" => value.to_degrees(),
        "grad" => value * 0.9,
        "turn" => value * 360.0,
        _ => value,
    }
}

/// Parse an SVG `transform` attribute list. Functions compose
/// left-to-right as matrix products (`translate(..) rotate(..)` is
/// `T * R`, i.e. the rotation is applied to local points first), per
/// spec. Angles accept `deg` (default), `rad`, `grad`, and `turn`
/// suffixes and are converted to degrees (see `svg_angle_degrees`).
fn parse_svg_transform(value: &str) -> SvgTransform {
    let mut result = SvgTransform::identity(0.0, 0.0);
    let mut rest = value.trim();
    while !rest.is_empty() {
        let Some(open) = rest.find('(') else {
            break;
        };
        let name = rest[..open]
            .trim()
            .trim_matches(',')
            .trim()
            .to_ascii_lowercase();
        let Some(close) = rest[open..].find(')').map(|close| open + close) else {
            break;
        };
        let args = &rest[open + 1..close];
        let numbers = svg_number_list(args);
        let number = |index: usize, fallback: f32| numbers.get(index).copied().unwrap_or(fallback);
        let angle_degrees = svg_angle_degrees(args);
        let local = match name.as_str() {
            "translate" => SvgTransform::translation(number(0, 0.0), number(1, 0.0)),
            "scale" => {
                let sx = number(0, 1.0);
                SvgTransform::scaling(sx, number(1, sx))
            }
            "rotate" => {
                let (sin, cos) = angle_degrees.to_radians().sin_cos();
                let rotation = SvgTransform {
                    a: cos,
                    b: sin,
                    c: -sin,
                    d: cos,
                    e: 0.0,
                    f: 0.0,
                };
                if numbers.len() >= 3 {
                    let (cx, cy) = (numbers[1], numbers[2]);
                    SvgTransform::translation(cx, cy)
                        .combine(&rotation)
                        .combine(&SvgTransform::translation(-cx, -cy))
                } else {
                    rotation
                }
            }
            "skewx" => SvgTransform {
                a: 1.0,
                b: 0.0,
                c: angle_degrees.to_radians().tan(),
                d: 1.0,
                e: 0.0,
                f: 0.0,
            },
            "skewy" => SvgTransform {
                a: 1.0,
                b: angle_degrees.to_radians().tan(),
                c: 0.0,
                d: 1.0,
                e: 0.0,
                f: 0.0,
            },
            "matrix" => {
                if numbers.len() >= 6 {
                    SvgTransform {
                        a: numbers[0],
                        b: numbers[1],
                        c: numbers[2],
                        d: numbers[3],
                        e: numbers[4],
                        f: numbers[5],
                    }
                } else {
                    SvgTransform::identity(0.0, 0.0)
                }
            }
            _ => SvgTransform::identity(0.0, 0.0),
        };
        result = result.combine(&local);
        rest = rest[close + 1..].trim();
    }
    result
}

/// Build the local (origin-at-viewport-corner) transform for a `viewBox`
/// fitted into a `viewport_width` x `viewport_height` viewport, honouring
/// `preserveAspectRatio` (`none`, alignment, `meet`/`slice`; the default
/// is `xMidYMid meet`, used when `value` is missing or unparsable).
fn svg_viewport_transform(
    view_box: (f32, f32, f32, f32),
    viewport_width: f32,
    viewport_height: f32,
    preserve_aspect_ratio: Option<&str>,
) -> SvgTransform {
    let (vx, vy, vw, vh) = view_box;
    if vw <= 0.0 || vh <= 0.0 || viewport_width <= 0.0 || viewport_height <= 0.0 {
        return SvgTransform::identity(0.0, 0.0);
    }
    let mut align = "xMidYMid";
    let mut meet_or_slice = "meet";
    if let Some(value) = preserve_aspect_ratio {
        let mut parts = value.split_whitespace();
        if let Some(first) = parts.next() {
            if first == "none" {
                let sx = viewport_width / vw;
                let sy = viewport_height / vh;
                return SvgTransform {
                    a: sx,
                    b: 0.0,
                    c: 0.0,
                    d: sy,
                    e: -vx * sx,
                    f: -vy * sy,
                };
            }
            align = first;
            if let Some(second) = parts.next() {
                meet_or_slice = second;
            }
        }
    }
    let scale_x = viewport_width / vw;
    let scale_y = viewport_height / vh;
    let scale = if meet_or_slice.eq_ignore_ascii_case("slice") {
        scale_x.max(scale_y)
    } else {
        scale_x.min(scale_y)
    };
    let spare_x = viewport_width - vw * scale;
    let spare_y = viewport_height - vh * scale;
    let offset_x = if align.starts_with("xMin") {
        0.0
    } else if align.starts_with("xMax") {
        spare_x
    } else {
        spare_x / 2.0
    };
    let offset_y = if align.contains("YMin") {
        0.0
    } else if align.contains("YMax") {
        spare_y
    } else {
        spare_y / 2.0
    };
    SvgTransform {
        a: scale,
        b: 0.0,
        c: 0.0,
        d: scale,
        e: offset_x - vx * scale,
        f: offset_y - vy * scale,
    }
}

/// The target element of an external SVG reference in a fetched
/// document: the element with `fragment` id, or (without a fragment)
/// the first `<svg>` element in document order.
fn external_svg_target(document: &Document, fragment: Option<&str>) -> Option<NodeId> {
    if let Some(fragment) = fragment {
        return document.get_element_by_id(fragment);
    }
    document
        .descendants(document.document_node())
        .into_iter()
        .find(|id| {
            document
                .tag_name(*id)
                .is_some_and(|tag| tag.eq_ignore_ascii_case("svg"))
        })
}

/// The `href` of an SVG element, accepting the legacy `xlink:href`.
fn svg_href<'a>(document: &'a Document, node: NodeId) -> Option<&'a str> {
    document
        .get_attribute(node, "href")
        .or_else(|| document.get_attribute(node, "xlink:href"))
}

/// Extract the fragment id from a `url(#id)` (or bare `#id`) reference.
fn svg_url_reference(value: &str) -> Option<String> {
    let value = value.trim();
    let inner = if let Some(rest) = value.strip_prefix("url(") {
        rest.strip_suffix(')').unwrap_or(rest).trim()
    } else {
        value
    };
    let inner = inner.trim().trim_matches('"').trim_matches('\'');
    let id = inner.strip_prefix('#')?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_owned())
    }
}

/// The `clip-path` reference id on an element: the presentation attribute
/// wins, then an inline `style` declaration. Stylesheet rules are not
/// consulted (the painter has no style resolver for SVG subelements).
fn svg_clip_reference(document: &Document, node: NodeId) -> Option<String> {
    if let Some(value) = document.get_attribute(node, "clip-path")
        && let Some(id) = svg_url_reference(value)
    {
        return Some(id);
    }
    let style = document.get_attribute(node, "style")?;
    let lower = style.to_ascii_lowercase();
    let start = lower.find("clip-path")? + "clip-path".len();
    let declaration = &style[start..];
    let declaration = declaration
        .strip_prefix(|character: char| character == ':' || character.is_whitespace())
        .unwrap_or(declaration);
    let end = declaration.find(';').unwrap_or(declaration.len());
    svg_url_reference(&declaration[..end])
}

/// A single `property: value` declaration from an inline `style` attribute.
fn svg_style_property(document: &Document, node: NodeId, property: &str) -> Option<String> {
    let style = document.get_attribute(node, "style")?;
    for declaration in style.split(';') {
        if let Some((name, value)) = declaration.split_once(':')
            && name.trim().eq_ignore_ascii_case(property)
        {
            return Some(value.trim().to_owned());
        }
    }
    None
}

/// Extract the fragment id from a `url(#id)` reference, tolerating trailing
/// tokens after the closing parenthesis (e.g. `url(#m) no-repeat`).
fn svg_url_reference_loose(value: &str) -> Option<String> {
    let value = value.trim();
    let inner = if let Some(rest) = value.strip_prefix("url(") {
        let end = rest.find(')').unwrap_or(rest.len());
        &rest[..end]
    } else {
        value.split_whitespace().next().unwrap_or(value)
    };
    let inner = inner.trim().trim_matches('"').trim_matches('\'');
    let id = inner.strip_prefix('#')?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_owned())
    }
}

/// The `filter`/`mask` reference id on an element: the presentation
/// attribute wins, then an inline `style` declaration (mirrors clip-path).
fn svg_reference_property(document: &Document, node: NodeId, property: &str) -> Option<String> {
    if let Some(value) = document.get_attribute(node, property)
        && let Some(id) = svg_url_reference_loose(value)
    {
        return Some(id);
    }
    let value = svg_style_property(document, node, property)?;
    svg_url_reference_loose(&value)
}

/// Whether a mask is an alpha mask: `mask-type="alpha"` (or inline style)
/// on the `<mask>` element, falling back to the referencing element.
fn svg_mask_is_alpha(document: &Document, mask_node: NodeId, referencing_node: NodeId) -> bool {
    for node in [mask_node, referencing_node] {
        if let Some(value) = document.get_attribute(node, "mask-type") {
            return value.trim().eq_ignore_ascii_case("alpha");
        }
        if let Some(value) = svg_style_property(document, node, "mask-type") {
            return value.trim().eq_ignore_ascii_case("alpha");
        }
    }
    false
}

/// Page-space region rectangle for a `<filter>`/`<mask>` element.
/// `units_attribute` is `filterUnits`/`maskUnits` (default
/// `objectBoundingBox`); `x`/`y`/`width`/`height` default to
/// `-10%/-10%/120%/120%`. For `objectBoundingBox` the values are fractions
/// or percentages of `bbox`; for `userSpaceOnUse` plain numbers are user
/// units under `transform` and percentages are fractions of the viewport
/// (canvas size converted to user units through the transform scale).
fn svg_region_rect(
    document: &Document,
    node: NodeId,
    units_attribute: &str,
    transform: SvgTransform,
    bbox: Rect,
    canvas_width: u32,
    canvas_height: u32,
) -> Rect {
    let user_space = document
        .get_attribute(node, units_attribute)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("userSpaceOnUse"));
    if user_space {
        let viewport_width = canvas_width as f32 / transform.sx().max(1e-6);
        let viewport_height = canvas_height as f32 / transform.sy().max(1e-6);
        let coord = |name: &str, default_fraction: f32, viewport_dim: f32| -> f32 {
            match document.get_attribute(node, name) {
                None => default_fraction * viewport_dim,
                Some(value) => {
                    let value = value.trim();
                    if let Some(percent) = value.strip_suffix('%') {
                        percent
                            .trim()
                            .parse::<f32>()
                            .unwrap_or(default_fraction * 100.0)
                            / 100.0
                            * viewport_dim
                    } else {
                        value
                            .trim_end_matches("px")
                            .parse::<f32>()
                            .unwrap_or(default_fraction * viewport_dim)
                    }
                }
            }
        };
        let x = coord("x", -0.1, viewport_width);
        let y = coord("y", -0.1, viewport_height);
        let width = coord("width", 1.2, viewport_width).max(0.0);
        let height = coord("height", 1.2, viewport_height).max(0.0);
        transform.transformed_bounds(x, y, width, height)
    } else {
        Rect {
            x: bbox.x + svg_ratio(document, node, "x", -0.1) * bbox.width,
            y: bbox.y + svg_ratio(document, node, "y", -0.1) * bbox.height,
            width: (svg_ratio(document, node, "width", 1.2) * bbox.width).max(0.0),
            height: (svg_ratio(document, node, "height", 1.2) * bbox.height).max(0.0),
        }
    }
}

/// Resolve a filter primitive input name to an image: the previous result
/// (`None`), `SourceGraphic`, `SourceAlpha`, a named `result`, or
/// transparent for unsupported/missing inputs (`BackgroundImage` etc.).
fn svg_filter_input<'a>(
    name: Option<&str>,
    current: &'a RgbaImage,
    source_graphic: &'a RgbaImage,
    source_alpha: &'a RgbaImage,
    results: &'a HashMap<String, RgbaImage>,
    empty: &'a RgbaImage,
) -> &'a RgbaImage {
    match name {
        None => current,
        Some(name) if name.eq_ignore_ascii_case("SourceGraphic") => source_graphic,
        Some(name) if name.eq_ignore_ascii_case("SourceAlpha") => source_alpha,
        Some(name)
            if name.eq_ignore_ascii_case("BackgroundImage")
                || name.eq_ignore_ascii_case("BackgroundAlpha") =>
        {
            empty
        }
        Some(name) => results.get(name).unwrap_or(empty),
    }
}

fn svg_premultiply_pixel(pixel: &Rgba<u8>) -> [f32; 4] {
    let alpha = pixel[3] as f32 / 255.0;
    [
        pixel[0] as f32 / 255.0 * alpha,
        pixel[1] as f32 / 255.0 * alpha,
        pixel[2] as f32 / 255.0 * alpha,
        alpha,
    ]
}

fn svg_unpremultiply_pixel(premultiplied: [f32; 4]) -> Rgba<u8> {
    let alpha = premultiplied[3].clamp(0.0, 1.0);
    if alpha <= 1e-6 {
        return Rgba([0, 0, 0, 0]);
    }
    let convert =
        |value: f32| -> u8 { ((value.max(0.0) / alpha).clamp(0.0, 1.0) * 255.0).round() as u8 };
    Rgba([
        convert(premultiplied[0]),
        convert(premultiplied[1]),
        convert(premultiplied[2]),
        (alpha * 255.0).round() as u8,
    ])
}

fn svg_source_alpha_image(source: &RgbaImage) -> RgbaImage {
    let mut output = RgbaImage::new(source.width(), source.height());
    for (source_pixel, output_pixel) in source.pixels().zip(output.pixels_mut()) {
        output_pixel[3] = source_pixel[3];
    }
    output
}

fn svg_flood_image(width: u32, height: u32, region: Rect, color: Rgba<u8>) -> RgbaImage {
    let mut output = RgbaImage::new(width, height);
    if region.width <= 0.0 || region.height <= 0.0 || color[3] == 0 {
        return output;
    }
    let x0 = region.x.floor().max(0.0) as u32;
    let y0 = region.y.floor().max(0.0) as u32;
    let x1 = region.right().ceil().min(width as f32).max(0.0) as u32;
    let y1 = region.bottom().ceil().min(height as f32).max(0.0) as u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let cx = x as f32 + 0.5;
            let cy = y as f32 + 0.5;
            if cx >= region.x && cx < region.right() && cy >= region.y && cy < region.bottom() {
                *output.get_pixel_mut(x, y) = color;
            }
        }
    }
    output
}

fn svg_clip_image_to_region(mut image: RgbaImage, region: Rect) -> RgbaImage {
    if region.width <= 0.0 || region.height <= 0.0 {
        return RgbaImage::new(image.width(), image.height());
    }
    for y in 0..image.height() {
        for x in 0..image.width() {
            let cx = x as f32 + 0.5;
            let cy = y as f32 + 0.5;
            if cx < region.x || cx >= region.right() || cy < region.y || cy >= region.bottom() {
                *image.get_pixel_mut(x, y) = Rgba([0, 0, 0, 0]);
            }
        }
    }
    image
}

/// The 4x5 matrix for an `feColorMatrix` primitive. `matrix` requires 20
/// values (otherwise identity); `saturate`/`hueRotate` take one value;
/// `luminanceToAlpha` puts premultiplied luminance into alpha. Matrices
/// are applied to premultiplied colours (per spec).
fn svg_color_matrix(document: &Document, node: NodeId) -> [f32; 20] {
    let identity = [
        1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0,
        1.0, 0.0,
    ];
    let kind = document
        .get_attribute(node, "type")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "matrix".to_owned());
    let values = document
        .get_attribute(node, "values")
        .map(svg_number_list)
        .unwrap_or_default();
    let first = values.first().copied().unwrap_or(1.0);
    let first = if first.is_finite() { first } else { 1.0 };
    match kind.as_str() {
        "saturate" => {
            let s = first.max(0.0);
            [
                0.213 + 0.787 * s,
                0.715 - 0.715 * s,
                0.072 - 0.072 * s,
                0.0,
                0.0,
                0.213 - 0.213 * s,
                0.715 + 0.285 * s,
                0.072 - 0.072 * s,
                0.0,
                0.0,
                0.213 - 0.213 * s,
                0.715 - 0.715 * s,
                0.072 + 0.928 * s,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ]
        }
        "huerotate" => {
            let (sin, cos) = first.to_radians().sin_cos();
            [
                0.213 + cos * 0.787 - sin * 0.213,
                0.715 + cos * (-0.715) - sin * 0.715,
                0.072 + cos * (-0.072) + sin * 0.928,
                0.0,
                0.0,
                0.213 + cos * (-0.213) + sin * 0.143,
                0.715 + cos * 0.285 + sin * 0.140,
                0.072 + cos * (-0.072) - sin * 0.283,
                0.0,
                0.0,
                0.213 + cos * (-0.213) - sin * 0.787,
                0.715 + cos * (-0.715) + sin * 0.715,
                0.072 + cos * 0.928 + sin * 0.072,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ]
        }
        "luminancetoalpha" => [
            0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.2125,
            0.7154, 0.0721, 0.0, 0.0,
        ],
        _ => {
            if values.len() >= 20 {
                let mut matrix = [0.0f32; 20];
                matrix.copy_from_slice(&values[..20]);
                matrix
            } else {
                identity
            }
        }
    }
}

fn svg_apply_color_matrix(input: &RgbaImage, matrix: [f32; 20]) -> RgbaImage {
    let mut output = RgbaImage::new(input.width(), input.height());
    for (source_pixel, output_pixel) in input.pixels().zip(output.pixels_mut()) {
        let premultiplied = svg_premultiply_pixel(source_pixel);
        let mut result = [0.0f32; 4];
        for row in 0..4 {
            result[row] = matrix[row * 5] * premultiplied[0]
                + matrix[row * 5 + 1] * premultiplied[1]
                + matrix[row * 5 + 2] * premultiplied[2]
                + matrix[row * 5 + 3] * premultiplied[3]
                + matrix[row * 5 + 4];
        }
        *output_pixel = svg_unpremultiply_pixel(result);
    }
    output
}

/// Separable Gaussian blur (page-space sigmas) over premultiplied colours;
/// outside the image is transparent. Kernel radius is `ceil(3*sigma)`
/// capped at 256px.
fn svg_gaussian_blur(input: &RgbaImage, sigma_x: f32, sigma_y: f32) -> RgbaImage {
    let width = input.width();
    let height = input.height();
    if width == 0 || height == 0 {
        return input.clone();
    }
    let mut data = vec![0.0f32; (width as usize) * (height as usize) * 4];
    for (index, pixel) in input.pixels().enumerate() {
        let premultiplied = svg_premultiply_pixel(pixel);
        data[index * 4..index * 4 + 4].copy_from_slice(&premultiplied);
    }
    svg_blur_pass(&mut data, width, height, sigma_x, true);
    svg_blur_pass(&mut data, width, height, sigma_y, false);
    let mut output = RgbaImage::new(width, height);
    for (index, output_pixel) in output.pixels_mut().enumerate() {
        *output_pixel = svg_unpremultiply_pixel([
            data[index * 4],
            data[index * 4 + 1],
            data[index * 4 + 2],
            data[index * 4 + 3],
        ]);
    }
    output
}

fn svg_blur_pass(data: &mut [f32], width: u32, height: u32, sigma: f32, horizontal: bool) {
    if !sigma.is_finite() || sigma <= 0.01 {
        return;
    }
    let radius = ((sigma * 3.0).ceil() as i32).clamp(1, 256);
    let mut kernel = Vec::with_capacity((radius * 2 + 1) as usize);
    let mut sum = 0.0f32;
    for offset in -radius..=radius {
        let value = (offset as f32).powi(2);
        let weight = (-value / (2.0 * sigma * sigma)).exp();
        kernel.push(weight);
        sum += weight;
    }
    if sum <= 0.0 {
        return;
    }
    for weight in &mut kernel {
        *weight /= sum;
    }
    let source = data.to_vec();
    let width_i = width as i32;
    let height_i = height as i32;
    for y in 0..height_i {
        for x in 0..width_i {
            let mut accumulator = [0.0f32; 4];
            for (index, weight) in kernel.iter().enumerate() {
                let offset = index as i32 - radius;
                let (sx, sy) = if horizontal {
                    (x + offset, y)
                } else {
                    (x, y + offset)
                };
                if sx < 0 || sy < 0 || sx >= width_i || sy >= height_i {
                    continue;
                }
                let source_index = ((sy as u32) * width + (sx as u32)) as usize * 4;
                for channel in 0..4 {
                    accumulator[channel] += source[source_index + channel] * weight;
                }
            }
            let dest_index = ((y as u32) * width + (x as u32)) as usize * 4;
            data[dest_index..dest_index + 4].copy_from_slice(&accumulator);
        }
    }
}

fn svg_offset_image(input: &RgbaImage, dx: i32, dy: i32) -> RgbaImage {
    if dx == 0 && dy == 0 {
        return input.clone();
    }
    let mut output = RgbaImage::new(input.width(), input.height());
    for y in 0..input.height() {
        for x in 0..input.width() {
            let dest_x = x as i32 + dx;
            let dest_y = y as i32 + dy;
            if dest_x >= 0
                && dest_y >= 0
                && (dest_x as u32) < input.width()
                && (dest_y as u32) < input.height()
            {
                *output.get_pixel_mut(dest_x as u32, dest_y as u32) = *input.get_pixel(x, y);
            }
        }
    }
    output
}

/// Porter-Duff `feComposite` in premultiplied space: `source` is `in`,
/// `dest` is `in2`. Unknown operators fall back to `over`.
fn svg_composite_images(
    source: &RgbaImage,
    dest: &RgbaImage,
    operator: &str,
    coefficients: [f32; 4],
) -> RgbaImage {
    let mut output = RgbaImage::new(source.width(), source.height());
    for (index, output_pixel) in output.pixels_mut().enumerate() {
        let x = index as u32 % source.width();
        let y = index as u32 / source.width();
        let source_pixel = source.get_pixel(x, y);
        let dest_pixel = if dest.width() == source.width() && dest.height() == source.height() {
            dest.get_pixel(x, y)
        } else {
            &Rgba([0, 0, 0, 0])
        };
        let s = svg_premultiply_pixel(source_pixel);
        let d = svg_premultiply_pixel(dest_pixel);
        let result = match operator {
            "in" => [s[0] * d[3], s[1] * d[3], s[2] * d[3], s[3] * d[3]],
            "out" => [
                s[0] * (1.0 - d[3]),
                s[1] * (1.0 - d[3]),
                s[2] * (1.0 - d[3]),
                s[3] * (1.0 - d[3]),
            ],
            "atop" => [
                s[0] * d[3] + d[0] * (1.0 - s[3]),
                s[1] * d[3] + d[1] * (1.0 - s[3]),
                s[2] * d[3] + d[2] * (1.0 - s[3]),
                s[3] * d[3] + d[3] * (1.0 - s[3]),
            ],
            "xor" => [
                s[0] * (1.0 - d[3]) + d[0] * (1.0 - s[3]),
                s[1] * (1.0 - d[3]) + d[1] * (1.0 - s[3]),
                s[2] * (1.0 - d[3]) + d[2] * (1.0 - s[3]),
                s[3] * (1.0 - d[3]) + d[3] * (1.0 - s[3]),
            ],
            "arithmetic" => [
                coefficients[0] * s[0] * d[0]
                    + coefficients[1] * s[0]
                    + coefficients[2] * d[0]
                    + coefficients[3],
                coefficients[0] * s[1] * d[1]
                    + coefficients[1] * s[1]
                    + coefficients[2] * d[1]
                    + coefficients[3],
                coefficients[0] * s[2] * d[2]
                    + coefficients[1] * s[2]
                    + coefficients[2] * d[2]
                    + coefficients[3],
                coefficients[0] * s[3] * d[3]
                    + coefficients[1] * s[3]
                    + coefficients[2] * d[3]
                    + coefficients[3],
            ],
            _ => [
                s[0] + d[0] * (1.0 - s[3]),
                s[1] + d[1] * (1.0 - s[3]),
                s[2] + d[2] * (1.0 - s[3]),
                s[3] + d[3] * (1.0 - s[3]),
            ],
        };
        *output_pixel = svg_unpremultiply_pixel(result);
    }
    output
}

/// Whether page point `(x, y)` lies inside `rect` with elliptical corners
/// of radii `rx`/`ry` (already clamped by the caller to the half-sides;
/// re-clamped here so inflated/deflated stroke shapes stay consistent).
fn elliptical_rounded_contains(rect: Rect, rx: f32, ry: f32, x: f32, y: f32) -> bool {
    if x < rect.x || x > rect.right() || y < rect.y || y > rect.bottom() {
        return false;
    }
    let rx = rx.min(rect.width / 2.0).max(0.0);
    let ry = ry.min(rect.height / 2.0).max(0.0);
    if rx <= 0.0 || ry <= 0.0 {
        return true;
    }
    let corners = [
        (rect.x + rx, rect.y + ry, x < rect.x + rx && y < rect.y + ry),
        (
            rect.right() - rx,
            rect.y + ry,
            x > rect.right() - rx && y < rect.y + ry,
        ),
        (
            rect.x + rx,
            rect.bottom() - ry,
            x < rect.x + rx && y > rect.bottom() - ry,
        ),
        (
            rect.right() - rx,
            rect.bottom() - ry,
            x > rect.right() - rx && y > rect.bottom() - ry,
        ),
    ];
    for (cx, cy, in_corner) in corners {
        if in_corner {
            let dx = (x - cx) / rx;
            let dy = (y - cy) / ry;
            return dx * dx + dy * dy <= 1.0;
        }
    }
    true
}

/// User-space outline of a (possibly rounded) rect, for use under general
/// affine transforms where the axis-aligned rasterizers do not apply.
fn rounded_rect_polygon(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    rx: f32,
    ry: f32,
) -> Vec<(f32, f32)> {
    if rx <= 0.0 || ry <= 0.0 {
        return vec![
            (x, y),
            (x + width, y),
            (x + width, y + height),
            (x, y + height),
        ];
    }
    let segments = 8usize;
    let corners = [
        (x + width - rx, y + ry, -90.0f32),
        (x + width - rx, y + height - ry, 0.0),
        (x + rx, y + height - ry, 90.0),
        (x + rx, y + ry, 180.0),
    ];
    let mut points = Vec::with_capacity(corners.len() * (segments + 1));
    for (cx, cy, start_degrees) in corners {
        for step in 0..=segments {
            let angle = (start_degrees + step as f32 / segments as f32 * 90.0).to_radians();
            points.push((cx + rx * angle.cos(), cy + ry * angle.sin()));
        }
    }
    points
}

/// Bounding box of the non-transparent pixels of an image, if any.
fn image_alpha_bounds(image: &RgbaImage) -> Option<Rect> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for y in 0..image.height() {
        for x in 0..image.width() {
            if image.get_pixel(x, y)[3] > 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x == u32::MAX {
        return None;
    }
    Some(Rect {
        x: min_x as f32,
        y: min_y as f32,
        width: (max_x - min_x + 1) as f32,
        height: (max_y - min_y + 1) as f32,
    })
}

/// Decode a `data:` URL into an image for SVG `<image>` painting. The page
/// image loader only collects `<img>`/CSS urls, so data URLs referenced
/// solely from SVG would otherwise never reach the painter's image map.
/// Oversized payloads and images are rejected.
fn decode_svg_data_image(href: &str) -> Option<RgbaImage> {
    let href = href.trim();
    if href.len() < 5 || !href[..5].eq_ignore_ascii_case("data:") {
        return None;
    }
    let comma = href.find(',')?;
    let meta = &href[..comma];
    let payload = &href[comma + 1..];
    let bytes: Vec<u8> = if meta.to_ascii_lowercase().ends_with(";base64") {
        let compact: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
        base64::engine::general_purpose::STANDARD
            .decode(compact)
            .ok()?
    } else {
        let raw = payload.as_bytes();
        let mut out = Vec::with_capacity(raw.len());
        let mut index = 0;
        while index < raw.len() {
            if raw[index] == b'%'
                && index + 2 < raw.len()
                && let (Some(hi), Some(lo)) = (
                    (raw[index + 1] as char).to_digit(16),
                    (raw[index + 2] as char).to_digit(16),
                )
            {
                out.push((hi * 16 + lo) as u8);
                index += 3;
            } else {
                out.push(raw[index]);
                index += 1;
            }
        }
        out
    };
    if bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    let decoded = image::load_from_memory(&bytes).ok()?;
    if (decoded.width() as u64) * (decoded.height() as u64) > 40_000_000 {
        return None;
    }
    Some(decoded.to_rgba8())
}

/// Placement of an SVG `<image>`'s bitmap inside its viewport
/// `(x, y, width, height)` per `preserveAspectRatio` (default
/// `xMidYMid meet`). Returns `(viewport, placement)` in user space; the
/// placement may extend beyond the viewport for `slice`, and callers must
/// clip to the viewport.
fn svg_image_placement(
    document: &Document,
    node: NodeId,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    intrinsic_width: f32,
    intrinsic_height: f32,
) -> (Rect, Rect) {
    let viewport = Rect {
        x,
        y,
        width,
        height,
    };
    if intrinsic_width <= 0.0 || intrinsic_height <= 0.0 {
        return (viewport, viewport);
    }
    let mut align = "xMidYMid";
    let mut slice = false;
    if let Some(value) = document.get_attribute(node, "preserveAspectRatio") {
        let mut parts = value.split_whitespace();
        if let Some(first) = parts.next() {
            if first == "none" {
                return (viewport, viewport);
            }
            align = first;
            if let Some(second) = parts.next() {
                slice = second.eq_ignore_ascii_case("slice");
            }
        }
    }
    let scale_x = width / intrinsic_width;
    let scale_y = height / intrinsic_height;
    let scale = if slice {
        scale_x.max(scale_y)
    } else {
        scale_x.min(scale_y)
    };
    let placed_width = intrinsic_width * scale;
    let placed_height = intrinsic_height * scale;
    let placed_x = if align.starts_with("xMin") {
        x
    } else if align.starts_with("xMax") {
        x + width - placed_width
    } else {
        x + (width - placed_width) / 2.0
    };
    let placed_y = if align.contains("YMin") {
        y
    } else if align.contains("YMax") {
        y + height - placed_height
    } else {
        y + (height - placed_height) / 2.0
    };
    (
        viewport,
        Rect {
            x: placed_x,
            y: placed_y,
            width: placed_width,
            height: placed_height,
        },
    )
}

fn parse_svg_points(value: &str) -> Vec<(f32, f32)> {
    let mut points = Vec::new();
    let mut numbers = Vec::new();
    for token in value.split(|character: char| character.is_ascii_whitespace() || character == ',')
    {
        if !token.is_empty()
            && let Ok(number) = token.parse::<f32>()
        {
            numbers.push(number);
        }
    }
    for pair in numbers.as_chunks::<2>().0 {
        points.push((pair[0], pair[1]));
    }
    points
}

fn svg_color(value: &str) -> Option<Color> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("transparent") {
        return None;
    }
    if let Some(hex) = value.strip_prefix('#') {
        let digits: Vec<u8> = hex
            .chars()
            .filter_map(|c| c.to_digit(16).map(|d| d as u8))
            .collect();
        return match digits.as_slice() {
            [r, g, b] => Some(Color {
                r: r * 17,
                g: g * 17,
                b: b * 17,
                a: 255,
            }),
            [r1, r2, g1, g2, b1, b2] => Some(Color {
                r: r1 * 16 + r2,
                g: g1 * 16 + g2,
                b: b1 * 16 + b2,
                a: 255,
            }),
            [r1, r2, g1, g2, b1, b2, a1, a2] => Some(Color {
                r: r1 * 16 + r2,
                g: g1 * 16 + g2,
                b: b1 * 16 + b2,
                a: a1 * 16 + a2,
            }),
            _ => None,
        };
    }
    if let Some(inner) = value
        .strip_prefix("rgb(")
        .or_else(|| value.strip_prefix("rgba("))
        .and_then(|inner| inner.strip_suffix(')'))
    {
        let parts: Vec<f32> = inner
            .split(',')
            .filter_map(|part| part.trim().parse::<f32>().ok())
            .collect();
        if parts.len() >= 3 {
            let alpha = parts.get(3).copied().unwrap_or(1.0);
            return Some(Color {
                r: parts[0].clamp(0.0, 255.0) as u8,
                g: parts[1].clamp(0.0, 255.0) as u8,
                b: parts[2].clamp(0.0, 255.0) as u8,
                a: if alpha <= 1.0 {
                    (alpha * 255.0) as u8
                } else {
                    alpha.clamp(0.0, 255.0) as u8
                },
            });
        }
    }
    let color = match value.to_ascii_lowercase().as_str() {
        "black" => Color::BLACK,
        "white" => Color::WHITE,
        "red" => Color {
            r: 255,
            g: 0,
            b: 0,
            a: 255,
        },
        "green" => Color {
            r: 0,
            g: 128,
            b: 0,
            a: 255,
        },
        "blue" => Color {
            r: 0,
            g: 0,
            b: 255,
            a: 255,
        },
        "yellow" => Color {
            r: 255,
            g: 255,
            b: 0,
            a: 255,
        },
        "orange" => Color {
            r: 255,
            g: 165,
            b: 0,
            a: 255,
        },
        "purple" => Color {
            r: 128,
            g: 0,
            b: 128,
            a: 255,
        },
        "gray" | "grey" => Color {
            r: 128,
            g: 128,
            b: 128,
            a: 255,
        },
        "currentcolor" => Color::BLACK,
        _ => return None,
    };
    Some(color)
}

fn svg_path_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut number = String::new();
    let flush = |number: &mut String, tokens: &mut Vec<String>| {
        if !number.is_empty() {
            tokens.push(std::mem::take(number));
        }
    };
    for character in value.chars() {
        if character.is_ascii_alphabetic() {
            flush(&mut number, &mut tokens);
            tokens.push(character.to_string());
        } else if character.is_ascii_digit()
            || matches!(character, '.' | '-' | '+')
            || (matches!(character, 'e' | 'E') && !number.is_empty())
        {
            number.push(character);
        } else {
            flush(&mut number, &mut tokens);
        }
    }
    flush(&mut number, &mut tokens);
    tokens
}

fn svg_is_command(token: &str) -> bool {
    token.len() == 1
        && token
            .chars()
            .next()
            .is_some_and(|character| "MmLlHhVvCcSsQqTtAaZz".contains(character))
}

fn parse_svg_path(value: &str) -> Vec<Vec<(f32, f32)>> {
    let tokens = svg_path_tokens(value);
    let mut index = 0usize;
    let mut command = 'M';
    let mut current = (0.0f32, 0.0f32);
    let mut start = (0.0f32, 0.0f32);
    let mut subpaths: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut points: Vec<(f32, f32)> = Vec::new();
    let take = |index: &mut usize| -> Option<f32> {
        let token = tokens.get(*index)?;
        if svg_is_command(token) {
            return None;
        }
        *index += 1;
        token.parse::<f32>().ok()
    };
    while index < tokens.len() {
        if svg_is_command(&tokens[index]) {
            command = tokens[index].chars().next().unwrap_or('M');
            index += 1;
            if command == 'Z' || command == 'z' {
                if points.len() > 1 {
                    points.push(start);
                }
                if !points.is_empty() {
                    subpaths.push(std::mem::take(&mut points));
                }
                continue;
            }
            continue;
        }
        let relative = command.is_ascii_lowercase();
        let upper = command.to_ascii_uppercase();
        let (x, y) = current;
        match upper {
            'M' | 'L' => {
                let Some(mut nx) = take(&mut index) else {
                    break;
                };
                let Some(mut ny) = take(&mut index) else {
                    break;
                };
                if relative {
                    nx += x;
                    ny += y;
                }
                if upper == 'M' && !points.is_empty() {
                    subpaths.push(std::mem::take(&mut points));
                }
                if upper == 'M' {
                    start = (nx, ny);
                }
                points.push((nx, ny));
                current = (nx, ny);
                if upper == 'M' {
                    command = if relative { 'l' } else { 'L' };
                }
            }
            'H' => {
                let Some(mut nx) = take(&mut index) else {
                    break;
                };
                if relative {
                    nx += x;
                }
                points.push((nx, y));
                current = (nx, y);
            }
            'V' => {
                let Some(mut ny) = take(&mut index) else {
                    break;
                };
                if relative {
                    ny += y;
                }
                points.push((x, ny));
                current = (x, ny);
            }
            'C' => {
                let Some(mut c1x) = take(&mut index) else {
                    break;
                };
                let Some(mut c1y) = take(&mut index) else {
                    break;
                };
                let Some(mut c2x) = take(&mut index) else {
                    break;
                };
                let Some(mut c2y) = take(&mut index) else {
                    break;
                };
                let Some(mut ex) = take(&mut index) else {
                    break;
                };
                let Some(mut ey) = take(&mut index) else {
                    break;
                };
                if relative {
                    c1x += x;
                    c1y += y;
                    c2x += x;
                    c2y += y;
                    ex += x;
                    ey += y;
                }
                for step in 1..=12 {
                    let t = step as f32 / 12.0;
                    let inv = 1.0 - t;
                    let px = inv * inv * inv * x
                        + 3.0 * inv * inv * t * c1x
                        + 3.0 * inv * t * t * c2x
                        + t * t * t * ex;
                    let py = inv * inv * inv * y
                        + 3.0 * inv * inv * t * c1y
                        + 3.0 * inv * t * t * c2y
                        + t * t * t * ey;
                    points.push((px, py));
                }
                current = (ex, ey);
            }
            'Q' | 'S' => {
                let Some(mut c1x) = take(&mut index) else {
                    break;
                };
                let Some(mut c1y) = take(&mut index) else {
                    break;
                };
                let Some(mut ex) = take(&mut index) else {
                    break;
                };
                let Some(mut ey) = take(&mut index) else {
                    break;
                };
                if relative {
                    c1x += x;
                    c1y += y;
                    ex += x;
                    ey += y;
                }
                for step in 1..=10 {
                    let t = step as f32 / 10.0;
                    let inv = 1.0 - t;
                    let px = inv * inv * x + 2.0 * inv * t * c1x + t * t * ex;
                    let py = inv * inv * y + 2.0 * inv * t * c1y + t * t * ey;
                    points.push((px, py));
                }
                current = (ex, ey);
            }
            'A' => {
                let mut values = Vec::new();
                for _ in 0..7 {
                    let Some(value) = take(&mut index) else { break };
                    values.push(value);
                }
                if values.len() == 7 {
                    let (mut ex, mut ey) = (values[5], values[6]);
                    if relative {
                        ex += x;
                        ey += y;
                    }
                    points.push((ex, ey));
                    current = (ex, ey);
                }
            }
            _ => {
                index += 1;
            }
        }
    }
    if !points.is_empty() {
        subpaths.push(points);
    }
    subpaths
}

fn blend_pixel(pixel: &mut Rgba<u8>, src: [u8; 3], alpha: f32) {
    // Porter-Duff src-over. For an opaque destination this is identical to
    // the historical opaque-canvas blend; for a transparent destination
    // (the rotated-box offscreen buffer) it preserves the source colour
    // and accumulates alpha instead of mixing against black.
    let sa = alpha.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let dst = pixel.0;
    let da = dst[3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        *pixel = Rgba([0, 0, 0, 0]);
        return;
    }
    let inv = da * (1.0 - sa) / out_a;
    let src_w = sa / out_a;
    pixel.0 = [
        (src[0] as f32 * src_w + dst[0] as f32 * inv).round() as u8,
        (src[1] as f32 * src_w + dst[1] as f32 * inv).round() as u8,
        (src[2] as f32 * src_w + dst[2] as f32 * inv).round() as u8,
        (out_a * 255.0).round() as u8,
    ];
}
