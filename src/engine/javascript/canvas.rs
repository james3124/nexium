//! A focused 2D canvas implementation for `<canvas>` elements.
//!
//! Supports rectangles, paths (including bezier/quadratic curves, ellipse,
//! roundRect and arcTo), arcs, transforms, save/restore (including clip and
//! shadow state), solid, gradient and pattern styles, text
//! (`fillText`/`strokeText`/`measureText`), clipping, `getImageData` /
//! `putImageData`, basic shadows (box-blur approximation — see
//! `render_shadow`), and image drawing from other canvases (and `data:` URL
//! `<img>` sources).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use base64::Engine as _;
use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::{
    JsArrayBuffer, JsTypedArray, JsUint8Array, JsUint8ClampedArray,
};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, NativeFunction};
use image::{Rgba, RgbaImage};

use super::{document_rc, js_string_value, node_id_from_this, string_arg, with_state};
use crate::engine::css::{Color, ComputedStyle, FontStyle};
use crate::engine::dom::NodeId;
use crate::engine::text::FontSet;

const CANVAS_NODE_KEY: &str = "__nexium_canvas_node";
const GRADIENT_ID_KEY: &str = "__nexium_gradient_id";
const PATTERN_ID_KEY: &str = "__nexium_pattern_id";

/// A fill/stroke style: a solid color, a live gradient, or a pattern tile.
#[derive(Clone)]
enum PaintStyle {
    Solid(Color),
    Gradient(Rc<RefCell<Gradient>>),
    Pattern(Rc<CanvasPattern>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PatternRepetition {
    Repeat,
    RepeatX,
    RepeatY,
    NoRepeat,
}

/// Snapshot tile used by `createPattern`. The source image is copied at
/// creation time (matching the observable behaviour scripts rely on for
/// small tiles), so later mutations of the source canvas do not leak in.
struct CanvasPattern {
    id: u64,
    image: RgbaImage,
    repetition: PatternRepetition,
}

#[derive(Default)]
struct PatternRegistry {
    next_id: u64,
    entries: HashMap<u64, Rc<CanvasPattern>>,
}

thread_local! {
    static PATTERNS: RefCell<PatternRegistry> = RefCell::new(PatternRegistry { next_id: 1, entries: HashMap::new() });
}

fn register_pattern(image: RgbaImage, repetition: PatternRepetition) -> Rc<CanvasPattern> {
    PATTERNS.with(|registry| {
        let mut registry = registry.borrow_mut();
        let id = registry.next_id;
        registry.next_id += 1;
        let pattern = Rc::new(CanvasPattern {
            id,
            image,
            repetition,
        });
        registry.entries.insert(id, Rc::clone(&pattern));
        pattern
    })
}

fn lookup_pattern(id: u64) -> Option<Rc<CanvasPattern>> {
    PATTERNS.with(|registry| registry.borrow().entries.get(&id).cloned())
}

impl PaintStyle {
    #[allow(dead_code)]
    fn solid(&self) -> Color {
        match self {
            PaintStyle::Solid(color) => *color,
            PaintStyle::Gradient(gradient) => gradient.borrow().first_color(),
            PaintStyle::Pattern(_) => Color::TRANSPARENT,
        }
    }
}

#[derive(Clone, Copy)]
enum GradientKind {
    Linear {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Radial {
        x0: f32,
        y0: f32,
        r0: f32,
        x1: f32,
        y1: f32,
        r1: f32,
    },
}

#[derive(Clone, Copy)]
struct GradientStop {
    offset: f32,
    color: Color,
}

struct Gradient {
    id: u64,
    kind: GradientKind,
    stops: Vec<GradientStop>,
}

impl Gradient {
    fn new(id: u64, kind: GradientKind) -> Self {
        Self {
            id,
            kind,
            stops: Vec::new(),
        }
    }

    fn add_stop(&mut self, offset: f32, color: Color) {
        self.stops.push(GradientStop {
            offset: offset.clamp(0.0, 1.0),
            color,
        });
        self.stops.sort_by(|a, b| {
            a.offset
                .partial_cmp(&b.offset)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    fn first_color(&self) -> Color {
        self.stops
            .first()
            .map(|stop| stop.color)
            .unwrap_or(Color::TRANSPARENT)
    }

    /// Sample the gradient at a point in user space.
    fn sample(&self, x: f32, y: f32) -> Color {
        let t = match self.kind {
            GradientKind::Linear { x0, y0, x1, y1 } => {
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len2 = dx * dx + dy * dy;
                if len2 <= f32::EPSILON {
                    0.0
                } else {
                    ((x - x0) * dx + (y - y0) * dy) / len2
                }
            }
            GradientKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => {
                let _ = (x0, y0, r0);
                let dx = x - x1;
                let dy = y - y1;
                let distance = (dx * dx + dy * dy).sqrt();
                let span = r1 - r0;
                if span.abs() <= f32::EPSILON {
                    0.0
                } else {
                    (distance - r0) / span
                }
            }
        };
        self.color_at(t)
    }

    /// Interpolate color stops at parameter `t` in sRGB space.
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
                return lerp_color(a.color, b.color, f);
            }
        }
        self.stops
            .last()
            .map(|stop| stop.color)
            .unwrap_or(first.color)
    }
}

fn lerp_color(a: Color, b: Color, f: f32) -> Color {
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

type Pt = (f32, f32);

fn pt_mid(a: Pt, b: Pt) -> Pt {
    ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5)
}

/// Perpendicular distance from `p` to the infinite line through `a`..`b`
/// (distance to `a` when the chord is degenerate).
fn pt_line_distance(p: Pt, a: Pt, b: Pt) -> f32 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-9 {
        let px = p.0 - a.0;
        let py = p.1 - a.1;
        (px * px + py * py).sqrt()
    } else {
        ((p.0 - a.0) * dy - (p.1 - a.1) * dx).abs() / len
    }
}

/// Adaptive cubic flattening: subdivides (De Casteljau) until both control
/// points are within `tolerance` of the chord or the depth cap is hit, then
/// appends segment endpoints (excluding `p0`, which is already on the path).
fn flatten_cubic(p0: Pt, p1: Pt, p2: Pt, p3: Pt, tolerance: f32, out: &mut Vec<Pt>, depth: u32) {
    if depth >= 16
        || (pt_line_distance(p1, p0, p3) <= tolerance && pt_line_distance(p2, p0, p3) <= tolerance)
    {
        out.push(p3);
        return;
    }
    let q0 = pt_mid(p0, p1);
    let q1 = pt_mid(p1, p2);
    let q2 = pt_mid(p2, p3);
    let r0 = pt_mid(q0, q1);
    let r1 = pt_mid(q1, q2);
    let m = pt_mid(r0, r1);
    flatten_cubic(p0, q0, r0, m, tolerance, out, depth + 1);
    flatten_cubic(m, r1, q2, p3, tolerance, out, depth + 1);
}

/// Adaptive quadratic flattening, same contract as [`flatten_cubic`].
fn flatten_quadratic(p0: Pt, p1: Pt, p2: Pt, tolerance: f32, out: &mut Vec<Pt>, depth: u32) {
    if depth >= 16 || pt_line_distance(p1, p0, p2) <= tolerance {
        out.push(p2);
        return;
    }
    let q0 = pt_mid(p0, p1);
    let q1 = pt_mid(p1, p2);
    let m = pt_mid(q0, q1);
    flatten_quadratic(p0, q0, m, tolerance, out, depth + 1);
    flatten_quadratic(m, q1, p2, tolerance, out, depth + 1);
}

/// Normalize an arc sweep per the canvas ellipse algorithm: clockwise
/// (default, y-down) sweeps land in `[0, 2π]`, anticlockwise in `[-2π, 0]`.
fn normalized_sweep(start: f32, end: f32, anticlockwise: bool) -> f32 {
    let delta = end - start;
    if !delta.is_finite() {
        return 0.0;
    }
    let two_pi = std::f32::consts::TAU;
    if anticlockwise {
        if delta <= -two_pi {
            -two_pi
        } else {
            -((-delta).rem_euclid(two_pi))
        }
    } else if delta >= two_pi {
        two_pi
    } else {
        delta.rem_euclid(two_pi)
    }
}

/// Sample a pattern tile at a user-space point. Tiling repeats from the
/// user-space origin; non-repeated axes only paint inside `[0, tile)`.
fn sample_pattern(pattern: &CanvasPattern, x: f32, y: f32) -> Color {
    let w = pattern.image.width();
    let h = pattern.image.height();
    if w == 0 || h == 0 {
        return Color::TRANSPARENT;
    }
    let (wf, hf) = (w as f32, h as f32);
    let tx = match pattern.repetition {
        PatternRepetition::Repeat | PatternRepetition::RepeatX => x.rem_euclid(wf),
        _ => x,
    };
    let ty = match pattern.repetition {
        PatternRepetition::Repeat | PatternRepetition::RepeatY => y.rem_euclid(hf),
        _ => y,
    };
    if !(0.0..wf).contains(&tx) || !(0.0..hf).contains(&ty) {
        return Color::TRANSPARENT;
    }
    let ix = (tx.floor() as u32).min(w - 1);
    let iy = (ty.floor() as u32).min(h - 1);
    let pixel = pattern.image.get_pixel(ix, iy);
    Color::rgba(pixel[0], pixel[1], pixel[2], pixel[3])
}

/// One separable box-blur pass pair (horizontal then vertical) over a
/// single-channel mask, zero-padded at the edges. Approximation of the
/// Gaussian blur the spec mandates for `shadowBlur`.
fn box_blur_mask(mask: &[u8], width: u32, height: u32, radius: i32) -> Vec<u8> {
    if radius <= 0 || width == 0 || height == 0 {
        return mask.to_vec();
    }
    let w = width as usize;
    let h = height as usize;
    let r = radius as i32;
    let kernel = (2 * r + 1) as f32;
    let mut tmp = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut sum = 0.0f32;
            for k in -r..=r {
                let sx = x as i32 + k;
                if sx >= 0 && (sx as usize) < w {
                    sum += mask[y * w + sx as usize] as f32;
                }
            }
            tmp[y * w + x] = (sum / kernel).round().clamp(0.0, 255.0) as u8;
        }
    }
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut sum = 0.0f32;
            for k in -r..=r {
                let sy = y as i32 + k;
                if sy >= 0 && (sy as usize) < h {
                    sum += tmp[sy as usize * w + x] as f32;
                }
            }
            out[y * w + x] = (sum / kernel).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

#[derive(Default)]
struct GradientRegistry {
    next_id: u64,
    entries: HashMap<u64, Rc<RefCell<Gradient>>>,
}

thread_local! {
    static GRADIENTS: RefCell<GradientRegistry> = RefCell::new(GradientRegistry { next_id: 1, entries: HashMap::new() });
}

fn with_fonts<R>(f: impl FnOnce(&FontSet) -> R) -> R {
    f(FontSet::embedded())
}

fn register_gradient(kind: GradientKind) -> Rc<RefCell<Gradient>> {
    GRADIENTS.with(|registry| {
        let mut registry = registry.borrow_mut();
        let id = registry.next_id;
        registry.next_id += 1;
        let gradient = Rc::new(RefCell::new(Gradient::new(id, kind)));
        registry.entries.insert(id, Rc::clone(&gradient));
        gradient
    })
}

fn lookup_gradient(id: u64) -> Option<Rc<RefCell<Gradient>>> {
    GRADIENTS.with(|registry| registry.borrow().entries.get(&id).cloned())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextAlign {
    Start,
    Center,
    End,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextBaseline {
    Alphabetic,
    Top,
    Hanging,
    Middle,
    Bottom,
    Ideographic,
}

#[derive(Clone)]
struct CanvasFont {
    size: f32,
    weight: u16,
    italic: bool,
    family: String,
    source: String,
}

impl Default for CanvasFont {
    fn default() -> Self {
        Self {
            size: 10.0,
            weight: 400,
            italic: false,
            family: "sans-serif".to_owned(),
            source: "10px sans-serif".to_owned(),
        }
    }
}

impl CanvasFont {
    fn style(&self) -> ComputedStyle {
        let mut style = ComputedStyle::initial();
        style.font_size = self.size.max(1.0);
        style.font_weight = self.weight;
        style.font_style = if self.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };
        style.font_family = self.family.clone();
        style
    }
}

#[derive(Clone)]
pub(crate) struct CanvasState {
    pub width: u32,
    pub height: u32,
    pub image: RgbaImage,
    fill: PaintStyle,
    stroke: PaintStyle,
    line_width: f32,
    alpha: f32,
    path: Vec<(f32, f32)>,
    subpaths: Vec<Vec<(f32, f32)>>,
    transform: (f32, f32, f32, f32),
    saved: Vec<SavedState>,
    font: CanvasFont,
    text_align: TextAlign,
    text_baseline: TextBaseline,
    /// Device-space coverage mask (`width * height` bytes, 0 or 255);
    /// `None` means unclipped. Bounded by the capped canvas size.
    clip_mask: Option<Rc<Vec<u8>>>,
    shadow_color: Color,
    shadow_offset_x: f32,
    shadow_offset_y: f32,
    shadow_blur: f32,
}

#[derive(Clone)]
struct SavedState {
    fill: PaintStyle,
    stroke: PaintStyle,
    line_width: f32,
    alpha: f32,
    transform: (f32, f32, f32, f32),
    font: CanvasFont,
    text_align: TextAlign,
    text_baseline: TextBaseline,
    clip_mask: Option<Rc<Vec<u8>>>,
    shadow_color: Color,
    shadow_offset_x: f32,
    shadow_offset_y: f32,
    shadow_blur: f32,
}

struct TextMetrics {
    width: f32,
    actual_ascent: f32,
    actual_descent: f32,
    font_ascent: f32,
    font_descent: f32,
}

impl CanvasState {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            image: RgbaImage::from_pixel(width.max(1), height.max(1), Rgba([0, 0, 0, 0])),
            fill: PaintStyle::Solid(Color::BLACK),
            stroke: PaintStyle::Solid(Color::BLACK),
            line_width: 1.0,
            alpha: 1.0,
            path: Vec::new(),
            subpaths: Vec::new(),
            transform: (0.0, 0.0, 1.0, 1.0),
            saved: Vec::new(),
            font: CanvasFont::default(),
            text_align: TextAlign::Start,
            text_baseline: TextBaseline::Alphabetic,
            clip_mask: None,
            shadow_color: Color::TRANSPARENT,
            shadow_offset_x: 0.0,
            shadow_offset_y: 0.0,
            shadow_blur: 0.0,
        }
    }

    fn map(&self, x: f32, y: f32) -> (f32, f32) {
        let (tx, ty, sx, sy) = self.transform;
        (tx + x * sx, ty + y * sy)
    }

    fn unmap(&self, x: f32, y: f32) -> (f32, f32) {
        let (tx, ty, sx, sy) = self.transform;
        let sx = if sx.abs() < 1e-6 { 1.0 } else { sx };
        let sy = if sy.abs() < 1e-6 { 1.0 } else { sy };
        ((x - tx) / sx, (y - ty) / sy)
    }

    /// Resolve the color of a paint style at a device-space pixel center.
    fn paint_at(&self, paint: &PaintStyle, px: f32, py: f32) -> Color {
        match paint {
            PaintStyle::Solid(color) => *color,
            PaintStyle::Gradient(gradient) => {
                let (ux, uy) = self.unmap(px, py);
                gradient.borrow().sample(ux, uy)
            }
            PaintStyle::Pattern(pattern) => {
                let (ux, uy) = self.unmap(px, py);
                sample_pattern(pattern, ux, uy)
            }
        }
    }

    fn blend(&mut self, x: i32, y: i32, color: Color, coverage: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let mut coverage = coverage;
        if let Some(clip) = &self.clip_mask {
            let idx = y as usize * self.width as usize + x as usize;
            if let Some(&cov) = clip.get(idx) {
                coverage *= cov as f32 / 255.0;
                if coverage <= 0.0 {
                    return;
                }
            }
        }
        let alpha = (color.a as f32 / 255.0) * coverage * self.alpha;
        if alpha <= 0.0 {
            return;
        }
        let pixel = self.image.get_pixel_mut(x as u32, y as u32);
        let inv = 1.0 - alpha;
        pixel.0 = [
            (color.r as f32 * alpha + pixel.0[0] as f32 * inv).round() as u8,
            (color.g as f32 * alpha + pixel.0[1] as f32 * inv).round() as u8,
            (color.b as f32 * alpha + pixel.0[2] as f32 * inv).round() as u8,
            ((pixel.0[3] as f32 * inv + 255.0 * alpha).min(255.0)) as u8,
        ];
    }

    fn fill_rect(&mut self, x: f32, y: f32, width: f32, height: f32, paint: &PaintStyle) {
        let (x0, y0) = self.map(x, y);
        let (x1, y1) = self.map(x + width, y + height);
        let left = x0.min(x1).floor() as i32;
        let right = x0.max(x1).ceil() as i32;
        let top = y0.min(y1).floor() as i32;
        let bottom = y0.max(y1).ceil() as i32;
        for py in top..bottom {
            for px in left..right {
                let color = self.paint_at(paint, px as f32 + 0.5, py as f32 + 0.5);
                self.blend(px, py, color, 1.0);
            }
        }
    }

    fn stroke_rect(&mut self, x: f32, y: f32, width: f32, height: f32, paint: &PaintStyle) {
        let line = self.line_width.max(1.0);
        self.fill_rect(x, y, width, line, paint);
        self.fill_rect(x, y + height - line, width, line, paint);
        self.fill_rect(x, y, line, height, paint);
        self.fill_rect(x + width - line, y, line, height, paint);
    }

    fn clear_rect(&mut self, x: f32, y: f32, width: f32, height: f32) {
        let (x0, y0) = self.map(x, y);
        let (x1, y1) = self.map(x + width, y + height);
        for py in y0.min(y1).floor() as i32..y0.max(y1).ceil() as i32 {
            for px in x0.min(x1).floor() as i32..x0.max(x1).ceil() as i32 {
                if px >= 0 && py >= 0 && px < self.width as i32 && py < self.height as i32 {
                    self.image
                        .put_pixel(px as u32, py as u32, Rgba([0, 0, 0, 0]));
                }
            }
        }
    }

    fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, paint: &PaintStyle) {
        let (ax, ay) = self.map(x1, y1);
        let (bx, by) = self.map(x2, y2);
        let dx = bx - ax;
        let dy = by - ay;
        let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
        let radius = (self.line_width.max(1.0) / 2.0).round() as i32;
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            let cx = (ax + dx * t).round() as i32;
            let cy = (ay + dy * t).round() as i32;
            for oy in -radius..=radius {
                for ox in -radius..=radius {
                    if ox * ox + oy * oy <= radius * radius {
                        let color =
                            self.paint_at(paint, (cx + ox) as f32 + 0.5, (cy + oy) as f32 + 0.5);
                        self.blend(cx + ox, cy + oy, color, 1.0);
                    }
                }
            }
        }
    }

    fn fill_polygon(&mut self, points: &[(f32, f32)], paint: &PaintStyle) {
        if points.len() < 3 {
            return;
        }
        let mapped: Vec<(f32, f32)> = points.iter().map(|(x, y)| self.map(*x, *y)).collect();
        let min_y = mapped.iter().map(|(_, y)| *y).fold(f32::INFINITY, f32::min);
        let max_y = mapped
            .iter()
            .map(|(_, y)| *y)
            .fold(f32::NEG_INFINITY, f32::max);
        for y in min_y.floor() as i32..max_y.ceil() as i32 {
            let scan = y as f32 + 0.5;
            let mut crossings = Vec::new();
            for pair in mapped
                .iter()
                .zip(mapped.iter().cycle().skip(1))
                .take(mapped.len())
            {
                let (x1, y1) = *pair.0;
                let (x2, y2) = *pair.1;
                if (y1 <= scan && y2 > scan) || (y2 <= scan && y1 > scan) {
                    crossings.push(x1 + (scan - y1) / (y2 - y1) * (x2 - x1));
                }
            }
            crossings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            for pair in crossings.chunks(2) {
                if let [left, right] = pair {
                    for x in (*left).floor() as i32..(*right).ceil() as i32 {
                        let color = self.paint_at(paint, x as f32 + 0.5, scan);
                        self.blend(x, y, color, 1.0);
                    }
                }
            }
        }
    }

    fn stroke_polyline(&mut self, points: &[(f32, f32)], paint: &PaintStyle) {
        for pair in points.windows(2) {
            self.line(pair[0].0, pair[0].1, pair[1].0, pair[1].1, paint);
        }
    }

    fn arc_anticlockwise(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        start: f32,
        end: f32,
        anticlockwise: bool,
    ) {
        if radius < 0.0 || !radius.is_finite() {
            return;
        }
        let sweep = normalized_sweep(start, end, anticlockwise);
        self.append_elliptical_arc(cx, cy, radius, radius, 0.0, start, sweep);
    }

    /// Append points along an elliptical arc (used by `arc`, `ellipse`,
    /// `arcTo` tangent arcs and `roundRect` corners). Segment count scales
    /// with the arc length (~1 user unit per segment, clamped).
    fn append_elliptical_arc(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        rotation: f32,
        start: f32,
        sweep: f32,
    ) {
        let point = |angle: f32| -> Pt {
            let lx = angle.cos() * rx;
            let ly = angle.sin() * ry;
            let (cos_r, sin_r) = (rotation.cos(), rotation.sin());
            (cx + lx * cos_r - ly * sin_r, cy + lx * sin_r + ly * cos_r)
        };
        if sweep.abs() < f32::EPSILON {
            self.path.push(point(start));
            return;
        }
        let max_r = rx.abs().max(ry.abs());
        let full_steps = ((std::f32::consts::TAU * max_r).ceil() as i32).clamp(12, 512);
        let steps = ((sweep.abs() / std::f32::consts::TAU) * full_steps as f32)
            .ceil()
            .max(1.0) as i32;
        for step in 0..=steps {
            let angle = start + sweep * step as f32 / steps as f32;
            self.path.push(point(angle));
        }
    }

    fn ellipse_path(
        &mut self,
        x: f32,
        y: f32,
        rx: f32,
        ry: f32,
        rotation: f32,
        start: f32,
        end: f32,
        anticlockwise: bool,
    ) {
        if rx < 0.0 || ry < 0.0 || !rx.is_finite() || !ry.is_finite() {
            return;
        }
        let sweep = normalized_sweep(start, end, anticlockwise);
        self.append_elliptical_arc(x, y, rx, ry, rotation, start, sweep);
    }

    fn bezier_curve_to(&mut self, cp1x: f32, cp1y: f32, cp2x: f32, cp2y: f32, x: f32, y: f32) {
        let Some(p0) = self.path.last().copied() else {
            // No current point: `moveTo` semantics (start at the endpoint).
            self.path.push((x, y));
            return;
        };
        let mut points = Vec::new();
        flatten_cubic(p0, (cp1x, cp1y), (cp2x, cp2y), (x, y), 0.25, &mut points, 0);
        self.path.extend(points);
    }

    fn quadratic_curve_to(&mut self, cpx: f32, cpy: f32, x: f32, y: f32) {
        let Some(p0) = self.path.last().copied() else {
            self.path.push((x, y));
            return;
        };
        let mut points = Vec::new();
        flatten_quadratic(p0, (cpx, cpy), (x, y), 0.25, &mut points, 0);
        self.path.extend(points);
    }

    fn start_new_subpath(&mut self) {
        if self.path.len() > 1 {
            self.subpaths.push(std::mem::take(&mut self.path));
        } else {
            self.path.clear();
        }
    }

    fn round_rect_path(
        &mut self,
        mut x: f32,
        mut y: f32,
        mut w: f32,
        mut h: f32,
        corners: [(f32, f32); 4],
    ) {
        // corners: [top-left, top-right, bottom-right, bottom-left], (rx, ry)
        let mut corners = corners;
        for corner in &mut corners {
            corner.0 = corner.0.max(0.0);
            corner.1 = corner.1.max(0.0);
        }
        // Spec clamping: scale every radius down by the smallest factor
        // that makes adjacent corner radii fit each side.
        let (w_abs, h_abs) = (w.abs(), h.abs());
        let mut factor = 1.0f32;
        let check = |sum: f32, side: f32, factor: &mut f32| {
            if sum > side && sum > 0.0 {
                *factor = factor.min(side / sum);
            }
        };
        check(corners[0].0 + corners[1].0, w_abs, &mut factor);
        check(corners[1].1 + corners[2].1, h_abs, &mut factor);
        check(corners[2].0 + corners[3].0, w_abs, &mut factor);
        check(corners[3].1 + corners[0].1, h_abs, &mut factor);
        if factor < 1.0 {
            for corner in &mut corners {
                corner.0 *= factor;
                corner.1 *= factor;
            }
        }
        // Normalize negative sizes by mirroring the affected corners.
        if w < 0.0 {
            x += w;
            w = -w;
            corners.swap(0, 1);
            corners.swap(2, 3);
        }
        if h < 0.0 {
            y += h;
            h = -h;
            corners.swap(0, 3);
            corners.swap(1, 2);
        }
        self.start_new_subpath();
        let [tl, tr, br, bl] = corners;
        let half_pi = std::f32::consts::FRAC_PI_2;
        self.path.push((x + tl.0, y));
        // Top-right corner: -90deg .. 0deg
        self.append_elliptical_arc(x + w - tr.0, y + tr.1, tr.0, tr.1, 0.0, -half_pi, half_pi);
        // Bottom-right corner: 0deg .. 90deg
        self.append_elliptical_arc(x + w - br.0, y + h - br.1, br.0, br.1, 0.0, 0.0, half_pi);
        // Bottom-left corner: 90deg .. 180deg
        self.append_elliptical_arc(x + bl.0, y + h - bl.1, bl.0, bl.1, 0.0, half_pi, half_pi);
        // Top-left corner: 180deg .. 270deg (ends back at the start point)
        self.append_elliptical_arc(
            x + tl.0,
            y + tl.1,
            tl.0,
            tl.1,
            0.0,
            std::f32::consts::PI,
            half_pi,
        );
    }

    fn arc_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, radius: f32) {
        let Some(p0) = self.path.last().copied().or_else(|| {
            self.subpaths
                .last()
                .and_then(|subpath| subpath.last().copied())
        }) else {
            // No current point: behaves as moveTo(control point) per spec.
            self.path.push((x1, y1));
            return;
        };
        if radius <= 0.0 || !radius.is_finite() {
            self.path.push((x1, y1));
            return;
        }
        let p1 = (x1, y1);
        let u_raw = (p0.0 - p1.0, p0.1 - p1.1);
        let v_raw = (x2 - p1.0, y2 - p1.1);
        let u_len = (u_raw.0 * u_raw.0 + u_raw.1 * u_raw.1).sqrt();
        let v_len = (v_raw.0 * v_raw.0 + v_raw.1 * v_raw.1).sqrt();
        if u_len < 1e-9 || v_len < 1e-9 {
            self.path.push(p1);
            return;
        }
        let u = (u_raw.0 / u_len, u_raw.1 / u_len);
        let v = (v_raw.0 / v_len, v_raw.1 / v_len);
        let cross = u.0 * v.1 - u.1 * v.0;
        let dot = (u.0 * v.0 + u.1 * v.1).clamp(-1.0, 1.0);
        // Collinear (straight through or doubling back): line to p1.
        if cross.abs() < 1e-9 || dot.abs() > 1.0 - 1e-9 {
            self.path.push(p1);
            return;
        }
        let theta = dot.acos(); // angle between u and v, in (0, pi)
        let tangent_dist = radius / (theta * 0.5).tan();
        let t1 = (p1.0 + u.0 * tangent_dist, p1.1 + u.1 * tangent_dist);
        let bisector = (u.0 + v.0, u.1 + v.1);
        let b_len = (bisector.0 * bisector.0 + bisector.1 * bisector.1).sqrt();
        let centre_dist = radius / (theta * 0.5).sin();
        let centre = (
            p1.0 + bisector.0 / b_len * centre_dist,
            p1.1 + bisector.1 / b_len * centre_dist,
        );
        let start_angle = (t1.1 - centre.1).atan2(t1.0 - centre.0);
        // Sweep magnitude is pi - theta; its sign opposes the u->v cross
        // product (turning from the incoming tangent to the outgoing one).
        let sweep = -cross.signum() * (std::f32::consts::PI - theta);
        self.append_elliptical_arc(centre.0, centre.1, radius, radius, 0.0, start_angle, sweep);
    }

    /// Snapshot of the current path (including `subpaths`) without clearing
    /// it, for `clip()`.
    fn current_paths_snapshot(&self) -> Vec<Vec<Pt>> {
        let mut paths = self.subpaths.clone();
        if self.path.len() > 1 {
            paths.push(self.path.clone());
        }
        paths
    }

    /// Rasterise paths to a device-space coverage mask (0/255). User-space
    /// points are mapped through the current transform; each subpath is
    /// implicitly closed. `evenodd` selects the fill rule.
    fn rasterize_path_mask(&self, paths: &[Vec<Pt>], evenodd: bool) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut mask = vec![0u8; w * h];
        let mapped: Vec<Vec<Pt>> = paths
            .iter()
            .map(|subpath| subpath.iter().map(|&(x, y)| self.map(x, y)).collect())
            .collect();
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for subpath in &mapped {
            for &(_, y) in subpath {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
        if !min_y.is_finite() {
            return mask;
        }
        let y_start = (min_y.floor() as i32).max(0);
        let y_end = (max_y.ceil() as i32).min(h as i32);
        for row in y_start..y_end {
            let scan = row as f32 + 0.5;
            let mut crossings: Vec<(f32, i32)> = Vec::new();
            for subpath in &mapped {
                if subpath.len() < 2 {
                    continue;
                }
                for i in 0..subpath.len() {
                    let (x1, y1) = subpath[i];
                    let (x2, y2) = subpath[(i + 1) % subpath.len()];
                    if (y1 <= scan && y2 > scan) || (y2 <= scan && y1 > scan) {
                        let x = x1 + (scan - y1) / (y2 - y1) * (x2 - x1);
                        let winding = if y2 > y1 { 1 } else { -1 };
                        crossings.push((x, winding));
                    }
                }
            }
            if crossings.len() < 2 {
                continue;
            }
            crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut intervals: Vec<(f32, f32)> = Vec::new();
            if evenodd {
                for pair in crossings.chunks(2) {
                    if let [(left, _), (right, _)] = pair {
                        intervals.push((*left, *right));
                    }
                }
            } else {
                let mut winding: i32 = 0;
                for i in 0..crossings.len().saturating_sub(1) {
                    winding += crossings[i].1;
                    if winding != 0 {
                        intervals.push((crossings[i].0, crossings[i + 1].0));
                    }
                }
            }
            for (left, right) in intervals {
                let x_start = (left.floor() as i32).max(0);
                let x_end = (right.ceil() as i32).min(w as i32);
                for x in x_start..x_end {
                    mask[row as usize * w + x as usize] = 255;
                }
            }
        }
        mask
    }

    fn apply_clip(&mut self, evenodd: bool) {
        let paths = self.current_paths_snapshot();
        let mut mask = self.rasterize_path_mask(&paths, evenodd);
        if let Some(existing) = &self.clip_mask {
            for (slot, &cov) in mask.iter_mut().zip(existing.iter()) {
                *slot = (*slot).min(cov);
            }
        }
        self.clip_mask = Some(Rc::new(mask));
    }

    fn shadow_active(&self) -> bool {
        self.shadow_color.a > 0
    }

    /// Render `render` into a blank image, capture its alpha as a mask,
    /// restore the canvas, then composite the (box-blurred, offset) mask as
    /// the shadow. Approximation: the silhouette is the opaque shape mask
    /// regardless of the paint's own alpha, blur is a box blur whose radius
    /// is `shadowBlur` (scaled by the transform), and offsets are scaled
    /// but not translated by the transform.
    fn render_shadow<F>(&mut self, render: F)
    where
        F: FnOnce(&mut Self),
    {
        if !self.shadow_active() {
            return;
        }
        let blank =
            RgbaImage::from_pixel(self.width.max(1), self.height.max(1), Rgba([0, 0, 0, 0]));
        let original = std::mem::replace(&mut self.image, blank);
        let original_clip = self.clip_mask.take();
        let original_alpha = self.alpha;
        self.alpha = 1.0;
        render(self);
        let mut mask = vec![0u8; (self.width * self.height) as usize];
        for (idx, chunk) in self.image.as_raw().chunks_exact(4).enumerate() {
            if let Some(slot) = mask.get_mut(idx) {
                *slot = chunk[3];
            }
        }
        self.image = original;
        self.clip_mask = original_clip;
        self.alpha = original_alpha;
        self.composite_shadow(&mask);
    }

    fn composite_shadow(&mut self, mask: &[u8]) {
        if self.shadow_color.a == 0 {
            return;
        }
        let scale_x = self.transform.2.abs();
        let scale_y = self.transform.3.abs();
        let blur_scale = (scale_x + scale_y) * 0.5;
        let radius = ((self.shadow_blur.max(0.0) * blur_scale).round() as i32).clamp(0, 64);
        let blurred = if radius > 0 {
            box_blur_mask(mask, self.width, self.height, radius)
        } else {
            mask.to_vec()
        };
        let dx = (self.shadow_offset_x * scale_x).round() as i32;
        let dy = (self.shadow_offset_y * scale_y).round() as i32;
        let color = self.shadow_color;
        let w = self.width as i32;
        let h = self.height as i32;
        for y in 0..h {
            let src_y = y - dy;
            if src_y < 0 || src_y >= h {
                continue;
            }
            for x in 0..w {
                let src_x = x - dx;
                if src_x < 0 || src_x >= w {
                    continue;
                }
                let cov = blurred[src_y as usize * self.width as usize + src_x as usize];
                if cov == 0 {
                    continue;
                }
                self.blend(x, y, color, cov as f32 / 255.0);
            }
        }
    }

    fn flush_path(&mut self) -> Vec<Vec<(f32, f32)>> {
        let mut subpaths = std::mem::take(&mut self.subpaths);
        if self.path.len() > 1 {
            subpaths.push(std::mem::take(&mut self.path));
        } else {
            self.path.clear();
        }
        subpaths
    }

    fn measure(&self, fonts: &FontSet, text: &str) -> TextMetrics {
        let style = self.font.style();
        let font = fonts.font_for(&style);
        let size = style.font_size;
        let mut width = 0.0f32;
        let mut actual_ascent = 0.0f32;
        let mut actual_descent = 0.0f32;
        let mut previous: Option<char> = None;
        for ch in text.chars() {
            if ch == '\t' {
                width += font.metrics(' ', size).advance_width * 4.0;
                previous = None;
                continue;
            }
            if let Some(prev) = previous
                && let Some(kern) = font.horizontal_kern(prev, ch, size)
            {
                width += kern;
            }
            previous = Some(ch);
            let metrics = font.metrics(ch, size);
            width += metrics.advance_width;
            if metrics.height > 0 {
                actual_ascent = actual_ascent.max(metrics.ymin as f32 + metrics.height as f32);
                actual_descent = actual_descent.max(-(metrics.ymin as f32));
            }
        }
        let line = font.horizontal_line_metrics(size);
        let font_ascent = line.map(|metrics| metrics.ascent).unwrap_or(size * 0.8);
        let font_descent = line
            .map(|metrics| metrics.descent.abs())
            .unwrap_or(size * 0.2);
        TextMetrics {
            width,
            actual_ascent,
            actual_descent,
            font_ascent,
            font_descent,
        }
    }

    fn draw_text(
        &mut self,
        fonts: &FontSet,
        text: &str,
        x: f32,
        y: f32,
        paint: &PaintStyle,
        outlined: bool,
    ) {
        let style = self.font.style();
        let font = fonts.font_for(&style);
        let sy = self.transform.3.abs().max(0.01);
        let sx = self.transform.2.abs().max(0.01);
        let size = style.font_size * sy;
        let line = font.horizontal_line_metrics(size);
        let ascent = line.map(|metrics| metrics.ascent).unwrap_or(size * 0.8);
        let descent = line
            .map(|metrics| metrics.descent.abs())
            .unwrap_or(size * 0.2);
        let (dx, dy) = self.map(x, y);
        let baseline = dy
            + match self.text_baseline {
                TextBaseline::Alphabetic | TextBaseline::Ideographic => 0.0,
                TextBaseline::Top | TextBaseline::Hanging => ascent,
                TextBaseline::Middle => (ascent - descent) / 2.0,
                TextBaseline::Bottom => -descent,
            };
        let text_width = self.measure(fonts, text).width * sy;
        let start = dx
            - match self.text_align {
                TextAlign::Start | TextAlign::Left => 0.0,
                TextAlign::Center => text_width / 2.0,
                TextAlign::End | TextAlign::Right => text_width,
            };
        let horizontal_scale = (sx / sy).clamp(0.05, 20.0);
        let shear = if self.font.italic { 0.2 } else { 0.0 };
        let mut pen = start;
        let mut previous: Option<char> = None;
        for ch in text.chars() {
            if ch == '\t' {
                pen += font.metrics(' ', size).advance_width * 4.0 * horizontal_scale;
                previous = None;
                continue;
            }
            if let Some(prev) = previous
                && let Some(kern) = font.horizontal_kern(prev, ch, size)
            {
                pen += kern * horizontal_scale;
            }
            previous = Some(ch);
            let (metrics, bitmap) = font.rasterize(ch, size);
            if ch.is_whitespace() || metrics.width == 0 || metrics.height == 0 {
                pen += metrics.advance_width * horizontal_scale;
                continue;
            }
            let gx = pen + metrics.xmin as f32 * horizontal_scale;
            let gy = baseline - (metrics.height as f32 + metrics.ymin as f32);
            let dilation = if outlined {
                (self.line_width * sy / 2.0).max(0.5)
            } else {
                0.0
            };
            self.blit_glyph(
                &bitmap,
                metrics.width,
                metrics.height,
                gx,
                gy,
                paint,
                shear,
                dilation,
            );
            pen += metrics.advance_width * horizontal_scale;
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
        paint: &PaintStyle,
        shear: f32,
        dilation: f32,
    ) {
        for row in 0..height {
            let row_y = y + row as f32;
            let row_x = x + shear * (height - row) as f32;
            for col in 0..width {
                let coverage = bitmap[row * width + col];
                if coverage == 0 {
                    continue;
                }
                let base_alpha = coverage as f32 / 255.0;
                let gx = row_x + col as f32;
                if dilation <= 0.0 {
                    let color = self.paint_at(paint, gx + 0.5, row_y + 0.5);
                    self.blend(gx.round() as i32, row_y.round() as i32, color, base_alpha);
                    continue;
                }
                // Approximate glyph outlines by dilating the coverage mask.
                let radius = dilation.ceil() as i32;
                for oy in -radius..=radius {
                    for ox in -radius..=radius {
                        if ox * ox + oy * oy > radius * radius {
                            continue;
                        }
                        let px = gx.round() as i32 + ox;
                        let py = row_y.round() as i32 + oy;
                        let color = self.paint_at(paint, px as f32 + 0.5, py as f32 + 0.5);
                        self.blend(px, py, color, base_alpha * 0.7);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image(
        &mut self,
        source: &RgbaImage,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        dx: f32,
        dy: f32,
        dw: f32,
        dh: f32,
    ) {
        if source.width() == 0 || source.height() == 0 || sw <= 0.0 || sh <= 0.0 {
            return;
        }
        if dw <= 0.0 || dh <= 0.0 {
            return;
        }
        let (x0, y0) = self.map(dx, dy);
        let (x1, y1) = self.map(dx + dw, dy + dh);
        let left = x0.min(x1);
        let right = x0.max(x1);
        let top = y0.min(y1);
        let bottom = y0.max(y1);
        let span_x = (right - left).max(f32::EPSILON);
        let span_y = (bottom - top).max(f32::EPSILON);
        let px_left = left.floor().max(0.0) as u32;
        let px_right = right.ceil().min(self.width as f32) as u32;
        let px_top = top.floor().max(0.0) as u32;
        let px_bottom = bottom.ceil().min(self.height as f32) as u32;
        for py in px_top..px_bottom {
            let v = (py as f32 + 0.5 - top) / span_y;
            let src_y = sy + v * sh;
            let src_row = (src_y.floor().max(0.0) as u32).min(source.height() - 1);
            for px in px_left..px_right {
                let u = (px as f32 + 0.5 - left) / span_x;
                let src_x = sx + u * sw;
                if src_x < 0.0 || src_y < 0.0 {
                    continue;
                }
                let src_col = (src_x.floor() as u32).min(source.width() - 1);
                let pixel = *source.get_pixel(src_col, src_row);
                if pixel[3] == 0 {
                    continue;
                }
                let alpha = pixel[3] as f32 / 255.0;
                self.blend(
                    px as i32,
                    py as i32,
                    Color::rgba(pixel[0], pixel[1], pixel[2], 255),
                    alpha,
                );
            }
        }
    }
}

pub(crate) fn install_globals(context: &mut Context) -> JsResult<()> {
    let _ = context;
    Ok(())
}

pub(crate) fn js_get_context(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(node) = node_id_from_this(this, context) else {
        return Ok(JsValue::null());
    };
    let Some(document) = document_rc() else {
        return Ok(JsValue::null());
    };
    if document.borrow().tag_name(node) != Some("canvas") {
        return Ok(JsValue::null());
    }
    let kind = string_arg(args, 0, context).unwrap_or_default();
    if kind != "2d" {
        return Ok(JsValue::null());
    }
    ensure_canvas(node);
    build_context(node, context).map(JsValue::from)
}

fn ensure_canvas(node: NodeId) {
    let exists = with_state(|state| state.canvases.contains_key(&node)).unwrap_or(false);
    if exists {
        return;
    }
    let Some(document) = document_rc() else {
        return;
    };
    let (width, height) = {
        let document = document.borrow();
        let width = document
            .get_attribute(node, "width")
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(300)
            .clamp(1, 4096);
        let height = document
            .get_attribute(node, "height")
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(150)
            .clamp(1, 4096);
        (width, height)
    };
    with_state(|state| {
        state.canvases.insert(node, CanvasState::new(width, height));
    });
}

fn gradient_object(id: u64, context: &mut Context) -> JsObject {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from(GRADIENT_ID_KEY),
        JsValue::from(id as f64),
        Attribute::empty(),
    );
    object.property(
        JsString::from("addColorStop"),
        NativeFunction::from_fn_ptr(js_add_color_stop).to_js_function(&realm),
        Attribute::all(),
    );
    object.build()
}

fn build_context(node: NodeId, context: &mut Context) -> JsResult<JsObject> {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from(CANVAS_NODE_KEY),
        JsValue::from(node.index() as f64),
        Attribute::empty(),
    );
    for (name, function) in [
        (
            "fillRect",
            js_fill_rect as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
        ("strokeRect", js_stroke_rect),
        ("clearRect", js_clear_rect),
        ("beginPath", js_begin_path),
        ("moveTo", js_move_to),
        ("lineTo", js_line_to),
        ("closePath", js_close_path),
        ("rect", js_rect),
        ("arc", js_arc),
        ("ellipse", js_ellipse),
        ("bezierCurveTo", js_bezier_curve_to),
        ("quadraticCurveTo", js_quadratic_curve_to),
        ("roundRect", js_round_rect),
        ("arcTo", js_arc_to),
        ("clip", js_clip),
        ("getImageData", js_get_image_data),
        ("putImageData", js_put_image_data),
        ("createPattern", js_create_pattern),
        ("fill", js_fill),
        ("stroke", js_stroke),
        ("save", js_save),
        ("restore", js_restore),
        ("translate", js_translate),
        ("scale", js_scale),
        ("setTransform", js_set_transform),
        ("fillText", js_fill_text),
        ("strokeText", js_stroke_text),
        ("measureText", js_measure_text),
        ("createLinearGradient", js_create_linear_gradient),
        ("createRadialGradient", js_create_radial_gradient),
        ("drawImage", js_draw_image),
        ("toDataURL", js_to_data_url),
    ] {
        object.property(
            JsString::from(name),
            NativeFunction::from_fn_ptr(function).to_js_function(&realm),
            Attribute::all(),
        );
    }
    let accessors: [(
        &str,
        boa_engine::native_function::NativeFunctionPointer,
        boa_engine::native_function::NativeFunctionPointer,
    ); 10] = [
        ("fillStyle", js_get_fill_style, js_set_fill_style),
        ("strokeStyle", js_get_stroke_style, js_set_stroke_style),
        ("lineWidth", js_get_line_width, js_set_line_width),
        ("globalAlpha", js_get_alpha, js_set_alpha),
        ("font", js_get_font, js_set_font),
        ("textAlign", js_get_text_align, js_set_text_align),
        ("shadowColor", js_get_shadow_color, js_set_shadow_color),
        (
            "shadowOffsetX",
            js_get_shadow_offset_x,
            js_set_shadow_offset_x,
        ),
        (
            "shadowOffsetY",
            js_get_shadow_offset_y,
            js_set_shadow_offset_y,
        ),
        ("shadowBlur", js_get_shadow_blur, js_set_shadow_blur),
    ];
    for (name, get, set) in accessors {
        object.accessor(
            JsString::from(name),
            Some(NativeFunction::from_fn_ptr(get).to_js_function(&realm)),
            Some(NativeFunction::from_fn_ptr(set).to_js_function(&realm)),
            Attribute::all(),
        );
    }
    object.accessor(
        JsString::from("textBaseline"),
        Some(NativeFunction::from_fn_ptr(js_get_text_baseline).to_js_function(&realm)),
        Some(NativeFunction::from_fn_ptr(js_set_text_baseline).to_js_function(&realm)),
        Attribute::all(),
    );
    Ok(object.build())
}

fn canvas_node(this: &JsValue, context: &mut Context) -> Option<NodeId> {
    let object = this.as_object()?;
    let value = object.get(JsString::from(CANVAS_NODE_KEY), context).ok()?;
    let index = value.as_number()?;
    Some(NodeId::from_index(index as usize))
}

fn with_canvas<R>(
    this: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&mut CanvasState) -> R,
) -> Option<R> {
    let node = canvas_node(this, context)?;
    with_state(|state| state.canvases.get_mut(&node).map(f)).flatten()
}

fn number_arg(args: &[JsValue], index: usize) -> Option<f32> {
    args.get(index)
        .and_then(JsValue::as_number)
        .map(|value| value as f32)
}

fn js_fill_rect(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y), Some(width), Some(height)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
    ) {
        with_canvas(this, context, |canvas| {
            let fill = canvas.fill.clone();
            canvas.render_shadow(|canvas| {
                let silhouette = PaintStyle::Solid(Color::WHITE);
                canvas.fill_rect(x, y, width, height, &silhouette);
            });
            canvas.fill_rect(x, y, width, height, &fill);
        });
    }
    Ok(JsValue::undefined())
}

fn js_stroke_rect(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y), Some(width), Some(height)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
    ) {
        with_canvas(this, context, |canvas| {
            let stroke = canvas.stroke.clone();
            canvas.render_shadow(|canvas| {
                let silhouette = PaintStyle::Solid(Color::WHITE);
                canvas.stroke_rect(x, y, width, height, &silhouette);
            });
            canvas.stroke_rect(x, y, width, height, &stroke);
        });
    }
    Ok(JsValue::undefined())
}

fn js_clear_rect(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y), Some(width), Some(height)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
    ) {
        with_canvas(this, context, |canvas| {
            canvas.clear_rect(x, y, width, height)
        });
    }
    Ok(JsValue::undefined())
}

fn js_begin_path(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_canvas(this, context, |canvas| {
        canvas.path.clear();
        canvas.subpaths.clear();
    });
    Ok(JsValue::undefined())
}

fn js_move_to(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y)) = (number_arg(args, 0), number_arg(args, 1)) {
        with_canvas(this, context, |canvas| {
            if canvas.path.len() > 1 {
                canvas.subpaths.push(std::mem::take(&mut canvas.path));
            } else {
                canvas.path.clear();
            }
            canvas.path.push((x, y));
        });
    }
    Ok(JsValue::undefined())
}

fn js_line_to(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y)) = (number_arg(args, 0), number_arg(args, 1)) {
        with_canvas(this, context, |canvas| canvas.path.push((x, y)));
    }
    Ok(JsValue::undefined())
}

fn js_close_path(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_canvas(this, context, |canvas| {
        if let (Some(first), Some(last)) =
            (canvas.path.first().copied(), canvas.path.last().copied())
            && first != last
        {
            canvas.path.push(first);
        }
    });
    Ok(JsValue::undefined())
}

fn js_rect(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y), Some(width), Some(height)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
    ) {
        with_canvas(this, context, |canvas| {
            if canvas.path.len() > 1 {
                canvas.subpaths.push(std::mem::take(&mut canvas.path));
            } else {
                canvas.path.clear();
            }
            canvas.path.extend([
                (x, y),
                (x + width, y),
                (x + width, y + height),
                (x, y + height),
                (x, y),
            ]);
        });
    }
    Ok(JsValue::undefined())
}

fn bool_arg(args: &[JsValue], index: usize) -> bool {
    args.get(index).is_some_and(JsValue::to_boolean)
}

fn js_arc(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(cx), Some(cy), Some(radius), Some(start), Some(end)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
        number_arg(args, 4),
    ) {
        let anticlockwise = bool_arg(args, 5);
        with_canvas(this, context, |canvas| {
            canvas.arc_anticlockwise(cx, cy, radius, start, end, anticlockwise)
        });
    }
    Ok(JsValue::undefined())
}

fn js_ellipse(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y), Some(rx), Some(ry), Some(start), Some(end)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
        number_arg(args, 5),
        number_arg(args, 6),
    ) {
        let rotation = number_arg(args, 4).unwrap_or(0.0);
        let anticlockwise = bool_arg(args, 7);
        with_canvas(this, context, |canvas| {
            canvas.ellipse_path(x, y, rx, ry, rotation, start, end, anticlockwise);
        });
    }
    Ok(JsValue::undefined())
}

fn js_bezier_curve_to(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let (Some(cp1x), Some(cp1y), Some(cp2x), Some(cp2y), Some(x), Some(y)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
        number_arg(args, 4),
        number_arg(args, 5),
    ) {
        with_canvas(this, context, |canvas| {
            canvas.bezier_curve_to(cp1x, cp1y, cp2x, cp2y, x, y);
        });
    }
    Ok(JsValue::undefined())
}

fn js_quadratic_curve_to(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let (Some(cpx), Some(cpy), Some(x), Some(y)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
    ) {
        with_canvas(this, context, |canvas| {
            canvas.quadratic_curve_to(cpx, cpy, x, y);
        });
    }
    Ok(JsValue::undefined())
}

/// Parse one corner radius: a number, or a `{x, y}` DOMPointInit object.
fn parse_corner_radius(value: &JsValue, context: &mut Context) -> (f32, f32) {
    if let Some(number) = value.as_number() {
        let number = number as f32;
        return (number, number);
    }
    if let Some(object) = value.as_object() {
        let x = object
            .get(JsString::from("x"), context)
            .ok()
            .and_then(|value| value.as_number())
            .unwrap_or(0.0) as f32;
        let y = object
            .get(JsString::from("y"), context)
            .ok()
            .and_then(|value| value.as_number())
            .unwrap_or(0.0) as f32;
        return (x, y);
    }
    (0.0, 0.0)
}

/// Parse the `radii` argument of `roundRect`: a single number/{x,y}, or an
/// array of 1-4 such values mapped with the CSS corner pattern
/// (TL, TR+BL, BR for three; TL+BR, TR+BL for two).
fn parse_round_rect_radii(value: Option<&JsValue>, context: &mut Context) -> [(f32, f32); 4] {
    let Some(value) = value else {
        return [(0.0, 0.0); 4];
    };
    if let Some(object) = value.as_object()
        && let Some(length) = object
            .get(JsString::from("length"), context)
            .ok()
            .and_then(|value| value.as_number())
    {
        let count = (length as i64).clamp(0, 4) as usize;
        let mut entries: Vec<(f32, f32)> = Vec::new();
        for index in 0..count {
            match object.get(index, context) {
                Ok(entry) => entries.push(parse_corner_radius(&entry, context)),
                Err(_) => entries.push((0.0, 0.0)),
            }
        }
        return match entries.as_slice() {
            [] => [(0.0, 0.0); 4],
            [only] => [*only; 4],
            [first, second] => [*first, *second, *first, *second],
            [first, second, third] => [*first, *second, *third, *second],
            [first, second, third, fourth] => [*first, *second, *third, *fourth],
            _ => [(0.0, 0.0); 4],
        };
    }
    let corner = parse_corner_radius(value, context);
    [corner; 4]
}

fn js_round_rect(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y), Some(width), Some(height)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
    ) {
        let corners = parse_round_rect_radii(args.get(4), context);
        with_canvas(this, context, |canvas| {
            canvas.round_rect_path(x, y, width, height, corners);
        });
    }
    Ok(JsValue::undefined())
}

fn js_arc_to(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x1), Some(y1), Some(x2), Some(y2), Some(radius)) = (
        number_arg(args, 0),
        number_arg(args, 1),
        number_arg(args, 2),
        number_arg(args, 3),
        number_arg(args, 4),
    ) {
        with_canvas(this, context, |canvas| {
            canvas.arc_to(x1, y1, x2, y2, radius);
        });
    }
    Ok(JsValue::undefined())
}

fn js_clip(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let evenodd = string_arg(args, 0, context)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("evenodd"));
    with_canvas(this, context, |canvas| {
        canvas.apply_clip(evenodd);
    });
    Ok(JsValue::undefined())
}

fn js_fill(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_canvas(this, context, |canvas| {
        let paths = canvas.flush_path();
        let fill = canvas.fill.clone();
        canvas.render_shadow(|canvas| {
            let silhouette = PaintStyle::Solid(Color::WHITE);
            for path in &paths {
                canvas.fill_polygon(path, &silhouette);
            }
        });
        for path in paths {
            canvas.fill_polygon(&path, &fill);
        }
    });
    Ok(JsValue::undefined())
}

fn js_stroke(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_canvas(this, context, |canvas| {
        let paths = canvas.flush_path();
        let stroke = canvas.stroke.clone();
        canvas.render_shadow(|canvas| {
            let silhouette = PaintStyle::Solid(Color::WHITE);
            for path in &paths {
                canvas.stroke_polyline(path, &silhouette);
            }
        });
        for path in paths {
            canvas.stroke_polyline(&path, &stroke);
        }
    });
    Ok(JsValue::undefined())
}

fn js_save(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_canvas(this, context, |canvas| {
        canvas.saved.push(SavedState {
            fill: canvas.fill.clone(),
            stroke: canvas.stroke.clone(),
            line_width: canvas.line_width,
            alpha: canvas.alpha,
            transform: canvas.transform,
            font: canvas.font.clone(),
            text_align: canvas.text_align,
            text_baseline: canvas.text_baseline,
            clip_mask: canvas.clip_mask.clone(),
            shadow_color: canvas.shadow_color,
            shadow_offset_x: canvas.shadow_offset_x,
            shadow_offset_y: canvas.shadow_offset_y,
            shadow_blur: canvas.shadow_blur,
        });
    });
    Ok(JsValue::undefined())
}

fn js_restore(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_canvas(this, context, |canvas| {
        if let Some(saved) = canvas.saved.pop() {
            canvas.fill = saved.fill;
            canvas.stroke = saved.stroke;
            canvas.line_width = saved.line_width;
            canvas.alpha = saved.alpha;
            canvas.transform = saved.transform;
            canvas.font = saved.font;
            canvas.text_align = saved.text_align;
            canvas.text_baseline = saved.text_baseline;
            canvas.clip_mask = saved.clip_mask;
            canvas.shadow_color = saved.shadow_color;
            canvas.shadow_offset_x = saved.shadow_offset_x;
            canvas.shadow_offset_y = saved.shadow_offset_y;
            canvas.shadow_blur = saved.shadow_blur;
        }
    });
    Ok(JsValue::undefined())
}

fn js_translate(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y)) = (number_arg(args, 0), number_arg(args, 1)) {
        with_canvas(this, context, |canvas| {
            canvas.transform.0 += x * canvas.transform.2;
            canvas.transform.1 += y * canvas.transform.3;
        });
    }
    Ok(JsValue::undefined())
}

fn js_scale(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let (Some(x), Some(y)) = (number_arg(args, 0), number_arg(args, 1)) {
        with_canvas(this, context, |canvas| {
            canvas.transform.2 *= x;
            canvas.transform.3 *= y;
        });
    }
    Ok(JsValue::undefined())
}

fn js_set_transform(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if args.len() >= 6 {
        let values: Vec<f32> = args
            .iter()
            .filter_map(|value| value.as_number().map(|n| n as f32))
            .collect();
        if values.len() >= 6 {
            with_canvas(this, context, |canvas| {
                canvas.transform = (values[4], values[5], values[0], values[3]);
            });
        }
    }
    Ok(JsValue::undefined())
}

fn js_fill_text(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = string_arg(args, 0, context).unwrap_or_default();
    if let (Some(x), Some(y)) = (number_arg(args, 1), number_arg(args, 2)) {
        with_canvas(this, context, |canvas| {
            let fill = canvas.fill.clone();
            with_fonts(|fonts| {
                canvas.render_shadow(|canvas| {
                    let silhouette = PaintStyle::Solid(Color::WHITE);
                    canvas.draw_text(fonts, &text, x, y, &silhouette, false);
                });
                canvas.draw_text(fonts, &text, x, y, &fill, false);
            });
        });
    }
    Ok(JsValue::undefined())
}

fn js_stroke_text(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = string_arg(args, 0, context).unwrap_or_default();
    if let (Some(x), Some(y)) = (number_arg(args, 1), number_arg(args, 2)) {
        with_canvas(this, context, |canvas| {
            let stroke = canvas.stroke.clone();
            with_fonts(|fonts| {
                canvas.render_shadow(|canvas| {
                    let silhouette = PaintStyle::Solid(Color::WHITE);
                    canvas.draw_text(fonts, &text, x, y, &silhouette, true);
                });
                canvas.draw_text(fonts, &text, x, y, &stroke, true);
            });
        });
    }
    Ok(JsValue::undefined())
}

fn js_measure_text(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = string_arg(args, 0, context).unwrap_or_default();
    let metrics = with_canvas(this, context, |canvas| {
        with_fonts(|fonts| {
            let metrics = canvas.measure(fonts, &text);
            (
                metrics.width,
                metrics.actual_ascent,
                metrics.actual_descent,
                metrics.font_ascent,
                metrics.font_descent,
            )
        })
    });
    let (width, ascent, descent, font_ascent, font_descent) =
        metrics.unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0));
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from("width"),
        JsValue::from(width as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("actualBoundingBoxAscent"),
        JsValue::from(ascent as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("actualBoundingBoxDescent"),
        JsValue::from(descent as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("actualBoundingBoxLeft"),
        JsValue::from(0.0),
        Attribute::all(),
    );
    object.property(
        JsString::from("actualBoundingBoxRight"),
        JsValue::from(width as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("fontBoundingBoxAscent"),
        JsValue::from(font_ascent as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("fontBoundingBoxDescent"),
        JsValue::from(font_descent as f64),
        Attribute::all(),
    );
    Ok(JsValue::from(object.build()))
}

fn js_create_linear_gradient(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let x0 = number_arg(args, 0).unwrap_or(0.0);
    let y0 = number_arg(args, 1).unwrap_or(0.0);
    let x1 = number_arg(args, 2).unwrap_or(0.0);
    let y1 = number_arg(args, 3).unwrap_or(0.0);
    let gradient = register_gradient(GradientKind::Linear { x0, y0, x1, y1 });
    let id = gradient.borrow().id;
    Ok(JsValue::from(gradient_object(id, context)))
}

fn js_create_radial_gradient(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let x0 = number_arg(args, 0).unwrap_or(0.0);
    let y0 = number_arg(args, 1).unwrap_or(0.0);
    let r0 = number_arg(args, 2).unwrap_or(0.0).max(0.0);
    let x1 = number_arg(args, 3).unwrap_or(0.0);
    let y1 = number_arg(args, 4).unwrap_or(0.0);
    let r1 = number_arg(args, 5).unwrap_or(0.0).max(0.0);
    let gradient = register_gradient(GradientKind::Radial {
        x0,
        y0,
        r0,
        x1,
        y1,
        r1,
    });
    let id = gradient.borrow().id;
    Ok(JsValue::from(gradient_object(id, context)))
}

fn js_add_color_stop(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let Ok(id_value) = object.get(JsString::from(GRADIENT_ID_KEY), context) else {
        return Ok(JsValue::undefined());
    };
    let Some(id) = id_value.as_number() else {
        return Ok(JsValue::undefined());
    };
    let Some(offset) = number_arg(args, 0) else {
        return Ok(JsValue::undefined());
    };
    let Some(color) = string_arg(args, 1, context).and_then(|value| parse_color(&value)) else {
        return Ok(JsValue::undefined());
    };
    if let Some(gradient) = lookup_gradient(id as u64) {
        gradient.borrow_mut().add_stop(offset, color);
    }
    Ok(JsValue::undefined())
}

fn image_from_source(value: &JsValue, context: &mut Context) -> Option<RgbaImage> {
    let object = value.as_object()?;
    let node = if let Ok(nested) = object.get(JsString::from(CANVAS_NODE_KEY), context)
        && let Some(index) = nested.as_number()
    {
        NodeId::from_index(index as usize)
    } else {
        super::node_id_from_object(&object, context)?
    };
    if let Some(image) =
        with_state(|state| state.canvases.get(&node).map(|c| c.image.clone())).flatten()
    {
        return Some(image);
    }
    let document = document_rc()?;
    let (tag, src) = {
        let document = document.borrow();
        (
            document.tag_name(node).map(str::to_owned),
            document.get_attribute(node, "src").map(str::to_owned),
        )
    };
    if tag.as_deref() == Some("img") {
        let src = src?;
        if let Some(image) = decode_data_url_image(&src) {
            return Some(image);
        }
        let client = with_state(|state| state.client.clone()).flatten();
        let base = with_state(|state| state.base_url.clone())?;
        let url = base.join(&src).ok()?;
        let bytes = super::fetch::fetch_bytes_sync(url, client).ok()?;
        return image::load_from_memory(&bytes)
            .ok()
            .map(|image| image.to_rgba8());
    }
    None
}

fn decode_data_url_image(src: &str) -> Option<RgbaImage> {
    let src = src.trim();
    let comma = src.find(',')?;
    let meta = &src[..comma];
    if !meta.starts_with("data:") || !meta.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&src[comma + 1..])
        .ok()?;
    image::load_from_memory(&bytes)
        .ok()
        .map(|image| image.to_rgba8())
}

/// Read raw bytes from a typed array (any 8-bit kind, via its buffer) or a
/// plain array-like object with a `length`.
fn bytes_from_object(object: &JsObject, context: &mut Context) -> Option<Vec<u8>> {
    if let Ok(array) = JsUint8Array::from_object(object.clone())
        && let Ok(bytes) = array.to_vec(context)
    {
        return Some(bytes);
    }
    if let Ok(array) = JsTypedArray::from_object(object.clone()) {
        if let Ok(buffer_value) = array.buffer(context)
            && let Some(buffer_object) = buffer_value.as_object()
            && let Ok(buffer) = JsArrayBuffer::from_object(buffer_object)
            && let Some(all) = buffer.to_vec()
        {
            let offset = array.byte_offset(context).unwrap_or(0);
            let length = array.byte_length(context).unwrap_or(0);
            return all.get(offset..offset + length).map(|slice| slice.to_vec());
        }
        // Uint8ClampedArray and friends also expose indexed access.
        if let Ok(clamped) = JsUint8ClampedArray::from_object(object.clone()) {
            let bytes: Vec<u8> = clamped.iter(context).collect();
            return Some(bytes);
        }
    }
    let length = object
        .get(JsString::from("length"), context)
        .ok()?
        .as_number()? as usize;
    if length > 64 * 1024 * 1024 {
        return None;
    }
    let mut bytes = Vec::with_capacity(length);
    for index in 0..length {
        let item = object.get(index, context).ok()?;
        let number = item.as_number().unwrap_or(0.0);
        bytes.push(number.round().clamp(0.0, 255.0) as u8);
    }
    Some(bytes)
}

/// Extract `(width, height, rgba_bytes)` from an `ImageData`-shaped value
/// (an object with numeric `width`/`height` and an array-like `data`).
/// Short data is zero-padded as the spec requires for well-formed inputs.
fn read_image_data(value: &JsValue, context: &mut Context) -> Option<(u32, u32, Vec<u8>)> {
    let object = value.as_object()?;
    let width = object
        .get(JsString::from("width"), context)
        .ok()?
        .as_number()? as i64;
    let height = object
        .get(JsString::from("height"), context)
        .ok()?
        .as_number()? as i64;
    if width <= 0 || height <= 0 || width > 16384 || height > 16384 {
        return None;
    }
    let data = object.get(JsString::from("data"), context).ok()?;
    let data_object = data.as_object()?;
    let mut bytes = bytes_from_object(&data_object, context)?;
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    bytes.resize(expected, 0);
    Some((width as u32, height as u32, bytes))
}

fn make_image_data_object(
    width: u32,
    height: u32,
    bytes: Vec<u8>,
    context: &mut Context,
) -> JsResult<JsObject> {
    let data = JsUint8ClampedArray::from_iter(bytes.into_iter(), context)?;
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from("width"),
        JsValue::from(width as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("height"),
        JsValue::from(height as f64),
        Attribute::all(),
    );
    object.property(
        JsString::from("data"),
        JsValue::from(data),
        Attribute::all(),
    );
    object.property(
        JsString::from("colorSpace"),
        js_string_value("srgb"),
        Attribute::all(),
    );
    Ok(object.build())
}

fn trunc_i32(value: f32) -> i32 {
    if value.is_nan() || value.is_infinite() {
        0
    } else {
        value.trunc().clamp(i32::MIN as f32, i32::MAX as f32) as i32
    }
}

fn js_get_image_data(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut sx = trunc_i32(number_arg(args, 0).unwrap_or(0.0));
    let mut sy = trunc_i32(number_arg(args, 1).unwrap_or(0.0));
    let mut sw = trunc_i32(number_arg(args, 2).unwrap_or(0.0));
    let mut sh = trunc_i32(number_arg(args, 3).unwrap_or(0.0));
    if sw < 0 {
        sx += sw;
        sw = -sw;
    }
    if sh < 0 {
        sy += sh;
        sh = -sh;
    }
    // Bound the allocation for absurd rectangles (canvas itself is capped
    // at 4096x4096 by construction).
    let max_pixels: i64 = 16 * 1024 * 1024;
    if (sw as i64) * (sh as i64) > max_pixels && sw > 0 {
        sh = (max_pixels / sw as i64) as i32;
    }
    let (width_u, height_u) = (sw.max(0) as u32, sh.max(0) as u32);
    let extracted = with_canvas(this, context, |canvas| {
        let mut bytes = vec![0u8; (width_u as usize) * (height_u as usize) * 4];
        for row in 0..height_u as i32 {
            let src_y = sy + row;
            if src_y < 0 || src_y >= canvas.height as i32 {
                continue;
            }
            for col in 0..width_u as i32 {
                let src_x = sx + col;
                if src_x < 0 || src_x >= canvas.width as i32 {
                    continue;
                }
                let pixel = canvas.image.get_pixel(src_x as u32, src_y as u32);
                let offset = ((row as u32 * width_u + col as u32) * 4) as usize;
                bytes[offset..offset + 4].copy_from_slice(&pixel.0);
            }
        }
        bytes
    });
    let bytes = extracted.unwrap_or_default();
    Ok(JsValue::from(make_image_data_object(
        width_u, height_u, bytes, context,
    )?))
}

fn js_put_image_data(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(value) = args.first() else {
        return Ok(JsValue::undefined());
    };
    let Some((img_w, img_h, bytes)) = read_image_data(value, context) else {
        return Ok(JsValue::undefined());
    };
    let dx = trunc_i32(number_arg(args, 1).unwrap_or(0.0));
    let dy = trunc_i32(number_arg(args, 2).unwrap_or(0.0));
    let mut dirty_x = trunc_i32(number_arg(args, 3).unwrap_or(0.0));
    let mut dirty_y = trunc_i32(number_arg(args, 4).unwrap_or(0.0));
    let mut dirty_w = trunc_i32(number_arg(args, 5).unwrap_or(img_w as f32));
    let mut dirty_h = trunc_i32(number_arg(args, 6).unwrap_or(img_h as f32));
    if dirty_w < 0 {
        dirty_x += dirty_w;
        dirty_w = -dirty_w;
    }
    if dirty_h < 0 {
        dirty_y += dirty_h;
        dirty_h = -dirty_h;
    }
    // Intersect the dirty rectangle with the image rectangle.
    let src_x0 = dirty_x.max(0);
    let src_y0 = dirty_y.max(0);
    let src_x1 = (dirty_x + dirty_w).min(img_w as i32);
    let src_y1 = (dirty_y + dirty_h).min(img_h as i32);
    if src_x1 <= src_x0 || src_y1 <= src_y0 {
        return Ok(JsValue::undefined());
    }
    let dest_x0 = dx + (src_x0 - dirty_x);
    let dest_y0 = dy + (src_y0 - dirty_y);
    with_canvas(this, context, |canvas| {
        for src_y in src_y0..src_y1 {
            let dest_y = dest_y0 + (src_y - src_y0);
            if dest_y < 0 || dest_y >= canvas.height as i32 {
                continue;
            }
            for src_x in src_x0..src_x1 {
                let dest_x = dest_x0 + (src_x - src_x0);
                if dest_x < 0 || dest_x >= canvas.width as i32 {
                    continue;
                }
                let offset = ((src_y as u32 * img_w + src_x as u32) * 4) as usize;
                let Some(rgba) = bytes.get(offset..offset + 4) else {
                    continue;
                };
                // putImageData replaces pixels directly: no blending, and
                // (per spec) no transform, clip or globalAlpha applies.
                canvas.image.put_pixel(
                    dest_x as u32,
                    dest_y as u32,
                    Rgba([rgba[0], rgba[1], rgba[2], rgba[3]]),
                );
            }
        }
    });
    Ok(JsValue::undefined())
}

fn pattern_object(pattern: &CanvasPattern, context: &mut Context) -> JsObject {
    let realm = context.realm().clone();
    let mut object = ObjectInitializer::new(context);
    object.property(
        JsString::from(PATTERN_ID_KEY),
        JsValue::from(pattern.id as f64),
        Attribute::empty(),
    );
    object.property(
        JsString::from("setTransform"),
        NativeFunction::from_fn_ptr(js_pattern_set_transform).to_js_function(&realm),
        Attribute::all(),
    );
    object.build()
}

/// `CanvasPattern.setTransform` is accepted and ignored: patterns are
/// sampled in user space, so a pattern transform would only re-anchor the
/// tile origin, which this implementation does not model.
fn js_pattern_set_transform(
    this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Ok(this.clone())
}

fn js_create_pattern(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let _ = this;
    let Some(value) = args.first() else {
        return Ok(JsValue::null());
    };
    // Prefer an ImageData-shaped source when present; otherwise fall back
    // to canvas / <img> element sources via the drawImage plumbing.
    let image = if let Some(object) = value.as_object()
        && object
            .get(JsString::from("data"), context)
            .is_ok_and(|value| !value.is_undefined())
        && let Some((width, height, bytes)) = read_image_data(value, context)
    {
        RgbaImage::from_raw(width, height, bytes)
    } else {
        image_from_source(value, context)
    };
    let Some(image) = image else {
        return Ok(JsValue::null());
    };
    if image.width() == 0 || image.height() == 0 {
        return Ok(JsValue::null());
    }
    let repetition = match string_arg(args, 1, context)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "no-repeat" => PatternRepetition::NoRepeat,
        "repeat-x" => PatternRepetition::RepeatX,
        "repeat-y" => PatternRepetition::RepeatY,
        _ => PatternRepetition::Repeat,
    };
    let pattern = register_pattern(image, repetition);
    Ok(JsValue::from(pattern_object(&pattern, context)))
}

fn js_draw_image(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(source) = args
        .first()
        .and_then(|value| image_from_source(value, context))
    else {
        return Ok(JsValue::undefined());
    };
    let source_width = source.width() as f32;
    let source_height = source.height() as f32;
    let (sx, sy, sw, sh, dx, dy, dw, dh) = if args.len() >= 9 {
        let sx = number_arg(args, 1).unwrap_or(0.0);
        let sy = number_arg(args, 2).unwrap_or(0.0);
        let sw = number_arg(args, 3).unwrap_or(source_width).max(0.0);
        let sh = number_arg(args, 4).unwrap_or(source_height).max(0.0);
        (
            sx,
            sy,
            sw,
            sh,
            number_arg(args, 5).unwrap_or(0.0),
            number_arg(args, 6).unwrap_or(0.0),
            number_arg(args, 7).unwrap_or(sw),
            number_arg(args, 8).unwrap_or(sh),
        )
    } else if args.len() >= 5 {
        (
            0.0,
            0.0,
            source_width,
            source_height,
            number_arg(args, 1).unwrap_or(0.0),
            number_arg(args, 2).unwrap_or(0.0),
            number_arg(args, 3).unwrap_or(source_width),
            number_arg(args, 4).unwrap_or(source_height),
        )
    } else {
        (
            0.0,
            0.0,
            source_width,
            source_height,
            number_arg(args, 1).unwrap_or(0.0),
            number_arg(args, 2).unwrap_or(0.0),
            source_width,
            source_height,
        )
    };
    with_canvas(this, context, |canvas| {
        canvas.render_shadow(|canvas| {
            canvas.draw_image(&source, sx, sy, sw, sh, dx, dy, dw, dh);
        });
        canvas.draw_image(&source, sx, sy, sw, sh, dx, dy, dw, dh);
    });
    Ok(JsValue::undefined())
}

pub(crate) fn js_element_to_data_url(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let kind = string_arg(args, 0, context).unwrap_or_else(|| "image/png".to_owned());
    let Some(node) = node_id_from_this(this, context) else {
        return Ok(js_string_value("data:,"));
    };
    let image =
        with_state(|state| state.canvases.get(&node).map(|canvas| canvas.image.clone())).flatten();
    let Some(image) = image else {
        return Ok(js_string_value("data:,"));
    };
    Ok(js_string_value(&encode_data_url(&kind, &image)))
}

fn js_to_data_url(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = string_arg(args, 0, context).unwrap_or_else(|| "image/png".to_owned());
    let Some(node) = canvas_node(this, context) else {
        return Ok(js_string_value("data:,"));
    };
    let image =
        with_state(|state| state.canvases.get(&node).map(|canvas| canvas.image.clone())).flatten();
    let Some(image) = image else {
        return Ok(js_string_value("data:,"));
    };
    Ok(js_string_value(&encode_data_url(&kind, &image)))
}

fn encode_data_url(kind: &str, image: &RgbaImage) -> String {
    let Some(bytes) = png_bytes(image) else {
        return "data:,".to_owned();
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mime = if kind.contains("jpeg") {
        "image/jpeg"
    } else {
        "image/png"
    };
    format!("data:{mime};base64,{encoded}")
}

fn png_bytes(image: &RgbaImage) -> Option<Vec<u8>> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    image.write_to(&mut cursor, image::ImageFormat::Png).ok()?;
    Some(cursor.into_inner())
}

fn style_from_value(value: &JsValue, context: &mut Context) -> Option<PaintStyle> {
    if let Some(object) = value.as_object() {
        if let Some(id) = object
            .get(JsString::from(GRADIENT_ID_KEY), context)
            .ok()
            .and_then(|value| value.as_number())
            && let Some(gradient) = lookup_gradient(id as u64)
        {
            return Some(PaintStyle::Gradient(gradient));
        }
        if let Some(id) = object
            .get(JsString::from(PATTERN_ID_KEY), context)
            .ok()
            .and_then(|value| value.as_number())
            && let Some(pattern) = lookup_pattern(id as u64)
        {
            return Some(PaintStyle::Pattern(pattern));
        }
        // Pattern/gradient objects are handled above; other objects are
        // not valid styles and fall through to the string attempt, which
        // will simply fail to parse.
    }
    let text = value.to_string(context).ok()?.to_std_string_escaped();
    parse_color(&text).map(PaintStyle::Solid)
}

fn style_value(paint: &PaintStyle, context: &mut Context) -> JsValue {
    match paint {
        PaintStyle::Solid(color) => {
            js_string_value(&format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b))
        }
        PaintStyle::Gradient(gradient) => {
            let id = gradient.borrow().id;
            JsValue::from(gradient_object(id, context))
        }
        PaintStyle::Pattern(pattern) => JsValue::from(pattern_object(pattern, context)),
    }
}

fn js_get_fill_style(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let paint = with_canvas(this, context, |canvas| canvas.fill.clone())
        .unwrap_or(PaintStyle::Solid(Color::BLACK));
    Ok(style_value(&paint, context))
}

fn js_get_stroke_style(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let paint = with_canvas(this, context, |canvas| canvas.stroke.clone())
        .unwrap_or(PaintStyle::Solid(Color::BLACK));
    Ok(style_value(&paint, context))
}

fn set_style(this: &JsValue, args: &[JsValue], context: &mut Context, fill: bool) {
    let Some(value) = args.first() else {
        return;
    };
    let Some(paint) = style_from_value(value, context) else {
        return;
    };
    with_canvas(this, context, |canvas| {
        if fill {
            canvas.fill = paint;
        } else {
            canvas.stroke = paint;
        }
    });
}

fn js_set_fill_style(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    set_style(this, args, context, true);
    Ok(JsValue::undefined())
}

fn js_set_stroke_style(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    set_style(this, args, context, false);
    Ok(JsValue::undefined())
}

fn js_get_line_width(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let width = with_canvas(this, context, |canvas| canvas.line_width).unwrap_or(1.0);
    Ok(JsValue::from(width as f64))
}

fn js_set_line_width(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(width) = number_arg(args, 0) {
        with_canvas(this, context, |canvas| canvas.line_width = width.max(0.0));
    }
    Ok(JsValue::undefined())
}

fn js_get_alpha(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let alpha = with_canvas(this, context, |canvas| canvas.alpha).unwrap_or(1.0);
    Ok(JsValue::from(alpha as f64))
}

fn js_set_alpha(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(alpha) = number_arg(args, 0) {
        with_canvas(this, context, |canvas| canvas.alpha = alpha.clamp(0.0, 1.0));
    }
    Ok(JsValue::undefined())
}

fn js_get_font(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let font = with_canvas(this, context, |canvas| canvas.font.source.clone())
        .unwrap_or_else(|| "10px sans-serif".to_owned());
    Ok(js_string_value(&font))
}

fn js_set_font(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(value) = string_arg(args, 0, context)
        && let Some(font) = parse_canvas_font(&value)
    {
        with_canvas(this, context, |canvas| canvas.font = font);
    }
    Ok(JsValue::undefined())
}

fn js_get_text_align(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let align = with_canvas(this, context, |canvas| canvas.text_align).unwrap_or(TextAlign::Start);
    let value = match align {
        TextAlign::Start | TextAlign::Left => "start",
        TextAlign::Center => "center",
        TextAlign::End | TextAlign::Right => "end",
    };
    Ok(js_string_value(value))
}

fn js_set_text_align(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(value) = string_arg(args, 0, context) else {
        return Ok(JsValue::undefined());
    };
    let align = match value.trim().to_ascii_lowercase().as_str() {
        "start" => TextAlign::Start,
        "left" => TextAlign::Left,
        "center" => TextAlign::Center,
        "right" => TextAlign::Right,
        "end" => TextAlign::End,
        _ => return Ok(JsValue::undefined()),
    };
    with_canvas(this, context, |canvas| canvas.text_align = align);
    Ok(JsValue::undefined())
}

fn js_get_text_baseline(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let baseline = with_canvas(this, context, |canvas| canvas.text_baseline)
        .unwrap_or(TextBaseline::Alphabetic);
    let value = match baseline {
        TextBaseline::Alphabetic => "alphabetic",
        TextBaseline::Top => "top",
        TextBaseline::Hanging => "hanging",
        TextBaseline::Middle => "middle",
        TextBaseline::Bottom => "bottom",
        TextBaseline::Ideographic => "ideographic",
    };
    Ok(js_string_value(value))
}

fn js_set_text_baseline(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(value) = string_arg(args, 0, context) else {
        return Ok(JsValue::undefined());
    };
    let baseline = match value.trim().to_ascii_lowercase().as_str() {
        "alphabetic" => TextBaseline::Alphabetic,
        "top" => TextBaseline::Top,
        "hanging" => TextBaseline::Hanging,
        "middle" => TextBaseline::Middle,
        "bottom" => TextBaseline::Bottom,
        "ideographic" => TextBaseline::Ideographic,
        _ => return Ok(JsValue::undefined()),
    };
    with_canvas(this, context, |canvas| canvas.text_baseline = baseline);
    Ok(JsValue::undefined())
}

fn js_get_shadow_color(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let color =
        with_canvas(this, context, |canvas| canvas.shadow_color).unwrap_or(Color::TRANSPARENT);
    if color.a == 255 {
        return Ok(js_string_value(&format!(
            "#{:02x}{:02x}{:02x}",
            color.r, color.g, color.b
        )));
    }
    let alpha = format!("{:.3}", color.a as f32 / 255.0);
    let alpha = alpha.trim_end_matches('0').trim_end_matches('.');
    Ok(js_string_value(&format!(
        "rgba({}, {}, {}, {})",
        color.r, color.g, color.b, alpha
    )))
}

fn js_set_shadow_color(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(value) = string_arg(args, 0, context).and_then(|value| parse_color(&value)) else {
        return Ok(JsValue::undefined());
    };
    with_canvas(this, context, |canvas| canvas.shadow_color = value);
    Ok(JsValue::undefined())
}

fn js_get_shadow_offset_x(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = with_canvas(this, context, |canvas| canvas.shadow_offset_x).unwrap_or(0.0);
    Ok(JsValue::from(value as f64))
}

fn js_set_shadow_offset_x(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let Some(value) = number_arg(args, 0)
        && value.is_finite()
    {
        with_canvas(this, context, |canvas| canvas.shadow_offset_x = value);
    }
    Ok(JsValue::undefined())
}

fn js_get_shadow_offset_y(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = with_canvas(this, context, |canvas| canvas.shadow_offset_y).unwrap_or(0.0);
    Ok(JsValue::from(value as f64))
}

fn js_set_shadow_offset_y(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let Some(value) = number_arg(args, 0)
        && value.is_finite()
    {
        with_canvas(this, context, |canvas| canvas.shadow_offset_y = value);
    }
    Ok(JsValue::undefined())
}

fn js_get_shadow_blur(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = with_canvas(this, context, |canvas| canvas.shadow_blur).unwrap_or(0.0);
    Ok(JsValue::from(value as f64))
}

fn js_set_shadow_blur(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let Some(value) = number_arg(args, 0)
        && value.is_finite()
    {
        with_canvas(this, context, |canvas| canvas.shadow_blur = value.max(0.0));
    }
    Ok(JsValue::undefined())
}

/// Parse the canvas `font` shorthand: `[style] [weight] <size>px <family>`.
fn parse_canvas_font(value: &str) -> Option<CanvasFont> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut weight: u16 = 400;
    let mut italic = false;
    let mut size: Option<f32> = None;
    let mut family_parts: Vec<&str> = Vec::new();
    for token in value.split_whitespace() {
        if size.is_some() {
            family_parts.push(token);
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "italic" || lower == "oblique" {
            italic = true;
            continue;
        }
        if lower == "bold" {
            weight = 700;
            continue;
        }
        if lower == "normal" {
            continue;
        }
        if let Some(number) = lower.strip_suffix("px")
            && let Ok(parsed) = number.trim().parse::<f32>()
        {
            if parsed > 0.0 {
                size = Some(parsed);
            }
            continue;
        }
        if let Some(number) = lower.strip_suffix("pt")
            && let Ok(parsed) = number.trim().parse::<f32>()
        {
            if parsed > 0.0 {
                size = Some(parsed * 4.0 / 3.0);
            }
            continue;
        }
        if let Ok(parsed) = lower.parse::<f32>() {
            if (100.0..1000.0).contains(&parsed) && parsed >= 100.0 {
                weight = parsed as u16;
            } else if (1.0..=500.0).contains(&parsed) {
                size = Some(parsed);
            }
            continue;
        }
    }
    let size = size?;
    let family = if family_parts.is_empty() {
        "sans-serif".to_owned()
    } else {
        family_parts
            .join(" ")
            .trim_matches('"')
            .trim_matches('\'')
            .to_owned()
    };
    Some(CanvasFont {
        size,
        weight,
        italic,
        family,
        source: value.to_owned(),
    })
}

pub(crate) fn parse_color(value: &str) -> Option<Color> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("transparent") {
        return Some(Color::TRANSPARENT);
    }
    if let Some(hex) = value.strip_prefix('#') {
        let digits: Vec<u8> = hex
            .chars()
            .filter_map(|character| character.to_digit(16).map(|digit| digit as u8))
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
                a: (alpha.clamp(0.0, 1.0) * 255.0) as u8,
            });
        }
    }
    Some(match value.to_ascii_lowercase().as_str() {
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
        _ => return None,
    })
}

pub(crate) fn reset_canvas(node: NodeId) {
    with_state(|state| state.canvases.remove(&node));
}

pub(crate) fn snapshot_canvases() -> HashMap<NodeId, RgbaImage> {
    with_state(|state| {
        state
            .canvases
            .iter()
            .map(|(node, canvas)| (*node, canvas.image.clone()))
            .collect()
    })
    .unwrap_or_default()
}
