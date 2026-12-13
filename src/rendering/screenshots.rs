//! Screenshot encoding, cropping and comparison helpers.

use std::path::Path;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, ImageEncoder, RgbaImage, imageops};

use crate::engine::layout::Rect;
use crate::utils::{NxError, Result};

/// Menyoki-style defaults: fast PNG compression with the Sub filter.
pub(crate) const DEFAULT_PNG_COMPRESSION: CompressionType = CompressionType::Fast;
pub(crate) const DEFAULT_PNG_FILTER: FilterType = FilterType::Sub;

pub(crate) fn crop(image: &RgbaImage, rect: Rect) -> Option<RgbaImage> {
    let width = image.width() as f32;
    let height = image.height() as f32;
    let x = rect.x.floor().clamp(0.0, width) as u32;
    let y = rect.y.floor().clamp(0.0, height) as u32;
    let right = rect.right().ceil().clamp(0.0, width) as u32;
    let bottom = rect.bottom().ceil().clamp(0.0, height) as u32;
    if right <= x || bottom <= y {
        return None;
    }
    Some(imageops::crop_imm(image, x, y, right - x, bottom - y).to_image())
}

pub(crate) fn save_png(image: &RgbaImage, path: &Path) -> Result<()> {
    let bytes = png_bytes(image)?;
    std::fs::write(path, bytes).map_err(NxError::Io)
}

pub(crate) fn save_webp(image: &RgbaImage, path: &Path) -> Result<()> {
    let bytes = webp_bytes(image)?;
    std::fs::write(path, bytes).map_err(NxError::Io)
}

pub(crate) fn save_jpeg(image: &RgbaImage, path: &Path, quality: u8) -> Result<()> {
    let rgb = image::DynamicImage::ImageRgba8(image.clone()).to_rgb8();
    let file = std::fs::File::create(path).map_err(NxError::Io)?;
    let mut encoder = JpegEncoder::new_with_quality(file, quality.clamp(1, 100));
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|error| NxError::Image(format!("{}: {error}", path.display())))
}

pub(crate) fn png_bytes(image: &RgbaImage) -> Result<Vec<u8>> {
    png_bytes_with(image, DEFAULT_PNG_COMPRESSION, DEFAULT_PNG_FILTER)
}

pub(crate) fn png_bytes_with(
    image: &RgbaImage,
    compression: CompressionType,
    filter: FilterType,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    PngEncoder::new_with_quality(&mut bytes, compression, filter)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| NxError::Image(error.to_string()))?;
    Ok(bytes)
}

pub(crate) fn webp_bytes(image: &RgbaImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    WebPEncoder::new_lossless(&mut bytes)
        .encode(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| NxError::Image(error.to_string()))?;
    Ok(bytes)
}

pub(crate) fn jpeg_bytes(image: &RgbaImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = image::DynamicImage::ImageRgba8(image.clone()).to_rgb8();
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, quality.clamp(1, 100));
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|error| NxError::Image(error.to_string()))?;
    Ok(bytes)
}

/// Resize a screenshot using a triangular filter.
pub(crate) fn resize(image: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    imageops::resize(
        image,
        width.max(1),
        height.max(1),
        imageops::FilterType::Triangle,
    )
}

/// A bounding box of changed pixels returned by [`diff_regions`].
#[derive(Clone, Copy, Debug)]
pub struct DiffRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: u64,
}

/// Outcome of comparing two screenshots, keeping the raw and filtered
/// changed fractions apart.
///
/// * `ratio` / `changed_pixels` count *every* changed pixel (per-channel
///   delta over `threshold`), before any filtering. This is the historical
///   `diff_regions` ratio and is kept for compatibility.
/// * `filtered_ratio` / `filtered_changed_pixels` count only changed pixels
///   that survive filtering: pixels inside `ignore_rects` are excluded, and
///   grouped regions with fewer than `min_pixels` changed pixels are
///   dropped. `filtered_changed_pixels` is the sum of `pixels` over the
///   kept `regions`, so `filtered_ratio` is the fraction of the image made
///   up by kept regions. Scattered sub-`min_pixels` noise therefore reports
///   a raw ratio above zero with a filtered ratio of zero.
#[derive(Clone, Debug)]
pub struct DiffOutcome {
    pub ratio: f32,
    pub filtered_ratio: f32,
    pub regions: Vec<DiffRegion>,
    /// Raw changed-pixel count; kept for callers/tests that need the count
    /// behind `ratio` without re-deriving it from the fraction.
    #[allow(dead_code)]
    pub changed_pixels: u64,
    pub filtered_changed_pixels: u64,
}

impl DiffOutcome {
    /// Whether the filtered pixels alone amount to a real change: at least
    /// one kept region exists, i.e. the filtered count reaches
    /// `min_pixels` (and is non-zero when `min_pixels` is 0). Never compare
    /// a 0..=1 ratio against the per-channel `threshold` (0..=255).
    pub fn filtered_success(&self, min_pixels: u64) -> bool {
        self.filtered_changed_pixels >= min_pixels.max(1)
    }
}

/// Compare two equally sized images and return the differing fraction plus
/// grouped bounding boxes of changed areas. Pixels differing by more than
/// `threshold` in any channel are grouped on a coarse grid so a moving caret
/// or subpixel text jitter does not produce hundreds of tiny regions.
///
/// The returned ratio is the raw fraction (every changed pixel); regions
/// with fewer than `min_pixels` changed pixels are dropped from the list.
/// Callers that also need the filtered fraction or ignore rectangles should
/// use [`diff_regions_with_ignore`].
pub(crate) fn diff_regions(
    a: &RgbaImage,
    b: &RgbaImage,
    threshold: u8,
    min_pixels: u64,
) -> (f32, Vec<DiffRegion>) {
    let outcome = diff_regions_with_ignore(a, b, threshold, min_pixels, &[]);
    (outcome.ratio, outcome.regions)
}

/// Like [`diff_regions`], but also returns the filtered changed fraction and
/// excludes pixels inside `ignore_rects` (CSS-pixel rectangles in image
/// coordinates, clamped to the image) from both the filtered count and the
/// grouped regions. The raw `ratio` still counts every changed pixel,
/// including ignored and sub-`min_pixels` ones.
///
/// Region grouping (16px cells, 4-connected flood fill, `min_pixels`
/// drop, descending sort) is otherwise identical to [`diff_regions`].
pub(crate) fn diff_regions_with_ignore(
    a: &RgbaImage,
    b: &RgbaImage,
    threshold: u8,
    min_pixels: u64,
    ignore_rects: &[Rect],
) -> DiffOutcome {
    if a.width() != b.width() || a.height() != b.height() {
        // Size mismatch is a wholesale change; ignore rects cannot be
        // mapped onto a differently sized image.
        let pixels =
            (a.width() as u64 * a.height() as u64).max(b.width() as u64 * b.height() as u64);
        return DiffOutcome {
            ratio: 1.0,
            filtered_ratio: 1.0,
            regions: vec![DiffRegion {
                x: 0,
                y: 0,
                width: a.width().max(b.width()),
                height: a.height().max(b.height()),
                pixels: 0,
            }],
            changed_pixels: pixels,
            filtered_changed_pixels: pixels,
        };
    }
    // Clamp ignore rects to integer pixel ranges [x0, x1) x [y0, y1),
    // mirroring `crop`. Non-finite or empty rects are dropped.
    let width = a.width() as f32;
    let height = a.height() as f32;
    let mut ignored: Vec<(u32, u32, u32, u32)> = Vec::new();
    for rect in ignore_rects {
        if !rect.x.is_finite()
            || !rect.y.is_finite()
            || !rect.width.is_finite()
            || !rect.height.is_finite()
            || rect.width <= 0.0
            || rect.height <= 0.0
        {
            continue;
        }
        let x0 = rect.x.floor().clamp(0.0, width) as u32;
        let y0 = rect.y.floor().clamp(0.0, height) as u32;
        let x1 = rect.right().ceil().clamp(0.0, width) as u32;
        let y1 = rect.bottom().ceil().clamp(0.0, height) as u32;
        if x1 > x0 && y1 > y0 {
            ignored.push((x0, y0, x1, y1));
        }
    }
    let is_ignored = |x: u32, y: u32| {
        ignored
            .iter()
            .any(|&(x0, y0, x1, y1)| x >= x0 && x < x1 && y >= y0 && y < y1)
    };

    const CELL: u32 = 16;
    let cells_x = a.width().div_ceil(CELL);
    let cells_y = a.height().div_ceil(CELL);
    let mut counts = vec![0u64; (cells_x * cells_y) as usize];
    let mut changed = 0u64;
    for (y, (_, row)) in a.enumerate_rows().enumerate() {
        let y = y as u32;
        for (x, _, pa) in row {
            let pb = b.get_pixel(x, y);
            if pa
                .0
                .iter()
                .zip(pb.0.iter())
                .any(|(left, right)| left.abs_diff(*right) > threshold)
            {
                changed += 1;
                if is_ignored(x, y) {
                    continue;
                }
                let index = (y as u32 / CELL * cells_x + x / CELL) as usize;
                counts[index] += 1;
            }
        }
    }
    let total = (a.width() as u64) * (a.height() as u64);
    let ratio = if total == 0 {
        0.0
    } else {
        changed as f32 / total as f32
    };

    let mut visited = vec![false; counts.len()];
    let mut regions = Vec::new();
    let mut filtered_changed = 0u64;
    for start in 0..counts.len() {
        if visited[start] || counts[start] == 0 {
            continue;
        }
        let mut stack = vec![start];
        visited[start] = true;
        let mut min_cx = cells_x;
        let mut min_cy = cells_y;
        let mut max_cx = 0u32;
        let mut max_cy = 0u32;
        let mut pixels = 0u64;
        while let Some(index) = stack.pop() {
            let cx = index as u32 % cells_x;
            let cy = index as u32 / cells_x;
            min_cx = min_cx.min(cx);
            min_cy = min_cy.min(cy);
            max_cx = max_cx.max(cx);
            max_cy = max_cy.max(cy);
            pixels += counts[index];
            for (nx, ny) in [
                (cx, cy.wrapping_sub(1)),
                (cx, cy + 1),
                (cx.wrapping_sub(1), cy),
                (cx + 1, cy),
            ] {
                if nx < cells_x && ny < cells_y {
                    let next = (ny * cells_x + nx) as usize;
                    if !visited[next] && counts[next] > 0 {
                        visited[next] = true;
                        stack.push(next);
                    }
                }
            }
        }
        if pixels < min_pixels {
            continue;
        }
        filtered_changed += pixels;
        let x = min_cx * CELL;
        let y = min_cy * CELL;
        let right = ((max_cx + 1) * CELL).min(a.width());
        let bottom = ((max_cy + 1) * CELL).min(a.height());
        regions.push(DiffRegion {
            x,
            y,
            width: right.saturating_sub(x),
            height: bottom.saturating_sub(y),
            pixels,
        });
    }
    regions.sort_by_key(|region| region.pixels);
    regions.reverse();
    let filtered_ratio = if total == 0 {
        0.0
    } else {
        filtered_changed as f32 / total as f32
    };
    DiffOutcome {
        ratio,
        filtered_ratio,
        regions,
        changed_pixels: changed,
        filtered_changed_pixels: filtered_changed,
    }
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};

    use super::*;

    fn block_image() -> (RgbaImage, RgbaImage) {
        let before = RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255]));
        let mut after = before.clone();
        for y in 10..20 {
            for x in 12..24 {
                after.put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        (before, after)
    }

    #[test]
    fn identical_images_have_zero_raw_and_filtered_ratios() {
        let (before, _) = block_image();
        let outcome = diff_regions_with_ignore(&before, &before.clone(), 8, 10, &[]);
        assert_eq!(outcome.ratio, 0.0);
        assert_eq!(outcome.filtered_ratio, 0.0);
        assert_eq!(outcome.changed_pixels, 0);
        assert_eq!(outcome.filtered_changed_pixels, 0);
        assert!(outcome.regions.is_empty());
        assert!(!outcome.filtered_success(10));
    }

    #[test]
    fn scattered_noise_below_min_pixels_is_raw_only() {
        let before = RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255]));
        let mut after = before.clone();
        // Isolated single pixels in separate 16px cells, far apart.
        for (x, y) in [(2, 2), (40, 2), (2, 40), (40, 40), (24, 24)] {
            after.put_pixel(x, y, Rgba([0, 0, 0, 255]));
        }
        let outcome = diff_regions_with_ignore(&before, &after, 8, 10, &[]);
        assert!(outcome.ratio > 0.0, "raw ratio counts every changed pixel");
        assert_eq!(outcome.changed_pixels, 5);
        assert_eq!(outcome.filtered_ratio, 0.0);
        assert_eq!(outcome.filtered_changed_pixels, 0);
        assert!(outcome.regions.is_empty());
        assert!(!outcome.filtered_success(10));
    }

    #[test]
    fn solid_block_counts_in_both_ratios() {
        let (before, after) = block_image();
        let outcome = diff_regions_with_ignore(&before, &after, 8, 10, &[]);
        assert!(outcome.ratio > 0.0);
        assert!(outcome.filtered_ratio > 0.0);
        assert_eq!(outcome.changed_pixels, 120);
        assert_eq!(outcome.filtered_changed_pixels, 120);
        assert_eq!(outcome.filtered_ratio, outcome.ratio);
        assert_eq!(outcome.regions.len(), 1);
        assert!(outcome.filtered_success(10));
    }

    #[test]
    fn ignore_rect_covering_the_block_filters_it_out() {
        let (before, after) = block_image();
        let ignore = [Rect {
            x: 12.0,
            y: 10.0,
            width: 12.0,
            height: 10.0,
        }];
        let outcome = diff_regions_with_ignore(&before, &after, 8, 10, &ignore);
        assert!(
            outcome.ratio > 0.0,
            "raw ratio is unaffected by ignore rects"
        );
        assert_eq!(outcome.filtered_ratio, 0.0);
        assert_eq!(outcome.filtered_changed_pixels, 0);
        assert!(outcome.regions.is_empty());
        assert!(!outcome.filtered_success(10));
    }

    #[test]
    fn ignore_rect_is_clamped_to_the_image() {
        let (before, after) = block_image();
        // Extends past every edge; also covers negative-origin rects.
        let ignore = [
            Rect {
                x: -50.0,
                y: -50.0,
                width: 200.0,
                height: 200.0,
            },
            Rect {
                x: f32::NAN,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 10.0,
            },
        ];
        let outcome = diff_regions_with_ignore(&before, &after, 8, 10, &ignore);
        assert_eq!(outcome.filtered_changed_pixels, 0);
        assert!(outcome.regions.is_empty());
    }

    #[test]
    fn legacy_diff_regions_wrapper_keeps_raw_ratio_semantics() {
        let (before, after) = block_image();
        let (ratio, regions) = diff_regions(&before, &after, 8, 10);
        assert!(ratio > 0.0);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].pixels, 120);
    }
}

/// Fraction of pixels differing by more than 8 in any channel.
pub(crate) fn diff(a: &RgbaImage, b: &RgbaImage) -> f32 {
    if a.width() != b.width() || a.height() != b.height() {
        return 1.0;
    }
    let total = (a.width() * a.height()) as f32;
    if total == 0.0 {
        return 0.0;
    }
    let mut differing = 0u64;
    for (pa, pb) in a.pixels().zip(b.pixels()) {
        if pa
            .0
            .iter()
            .zip(pb.0.iter())
            .any(|(x, y)| x.abs_diff(*y) > 8)
        {
            differing += 1;
        }
    }
    differing as f32 / total
}
