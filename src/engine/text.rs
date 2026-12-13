//! Font loading, text measurement and glyph metrics.

use std::sync::OnceLock;

use fontdue::{Font, FontSettings};

use super::css::{ComputedStyle, FontStyle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Sans,
    Serif,
    Mono,
}

impl Family {
    fn for_style(style: &ComputedStyle) -> Self {
        for name in style.font_family.split(',') {
            let name = name
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_ascii_lowercase();
            if name.contains("mono") || name.contains("courier") || name.contains("consolas") {
                return Family::Mono;
            }
            if name == "sans-serif"
                || name.contains("arial")
                || name.contains("helvetica")
                || name.contains("roboto")
                || name.contains("dejavu sans")
            {
                return Family::Sans;
            }
            if name == "serif"
                || name.contains("times")
                || name.contains("georgia")
                || name.contains("garamond")
                || name.contains("dejavu serif")
            {
                return Family::Serif;
            }
        }
        Family::Sans
    }
}

/// Normalise a family name for matching: strip surrounding quotes, fold
/// case and collapse runs of whitespace to single spaces.
pub fn normalise_family(name: &str) -> String {
    let unquoted = name.trim().trim_matches('"').trim_matches('\'').trim();
    unquoted
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Font registry for one render: the embedded DejaVu families (used as the
/// fallback for every family the registry does not know) plus any web
/// fonts registered from `@font-face` rules via [`FontSet::register_face`].
///
/// `FontSet::embedded()` is unchanged for existing callers (layout/paint/
/// canvas/OCR all receive it as a `&FontSet`); a per-render set with web
/// faces is threaded through `render_page` instead. Format support is
/// exactly what fontdue can decode — TrueType/OpenType outlines; anything
/// else (WOFF/WOFF2, junk bytes) fails to parse and the caller falls back
/// to the embedded faces.
pub struct FontSet {
    faces: Vec<RegisteredFace>,
}

struct RegisteredFace {
    /// Normalised family key (see [`normalise_family`]).
    family: String,
    weight: u16,
    italic: bool,
    font: Font,
}

struct FontPair {
    regular: Font,
    bold: Font,
}

impl FontPair {
    fn load(regular: &[u8], bold: &[u8]) -> Self {
        Self {
            regular: Font::from_bytes(regular, FontSettings::default())
                .expect("embedded font must be valid"),
            bold: Font::from_bytes(bold, FontSettings::default())
                .expect("embedded font must be valid"),
        }
    }

    fn font(&self, weight: u16) -> &Font {
        if weight >= 600 {
            &self.bold
        } else {
            &self.regular
        }
    }
}

fn sans_pair() -> &'static FontPair {
    static PAIR: OnceLock<FontPair> = OnceLock::new();
    PAIR.get_or_init(|| {
        FontPair::load(
            &include_bytes!("../../assets/fonts/DejaVuSans.ttf")[..],
            &include_bytes!("../../assets/fonts/DejaVuSans-Bold.ttf")[..],
        )
    })
}

fn serif_pair() -> &'static FontPair {
    static PAIR: OnceLock<FontPair> = OnceLock::new();
    PAIR.get_or_init(|| {
        FontPair::load(
            &include_bytes!("../../assets/fonts/DejaVuSerif.ttf")[..],
            &include_bytes!("../../assets/fonts/DejaVuSerif-Bold.ttf")[..],
        )
    })
}

fn mono_pair() -> &'static FontPair {
    static PAIR: OnceLock<FontPair> = OnceLock::new();
    PAIR.get_or_init(|| {
        FontPair::load(
            &include_bytes!("../../assets/fonts/DejaVuSansMono.ttf")[..],
            &include_bytes!("../../assets/fonts/DejaVuSansMono-Bold.ttf")[..],
        )
    })
}

impl Default for FontSet {
    fn default() -> Self {
        Self { faces: Vec::new() }
    }
}

impl FontSet {
    pub fn embedded() -> &'static FontSet {
        static EMBEDDED: FontSet = FontSet { faces: Vec::new() };
        &EMBEDDED
    }

    /// Parse `bytes` (TTF/OTF as decoded by fontdue) and register it as a
    /// face of `family` at `weight`/`italic`. Returns `false` — registering
    /// nothing — when the bytes are undecodable or the family is empty, so
    /// callers can fall back to the embedded fonts. A face with the same
    /// (family, weight, italic) key replaces the previously registered one,
    /// mirroring later `@font-face` rules winning over earlier ones.
    pub fn register_face(&mut self, family: &str, weight: u16, italic: bool, bytes: &[u8]) -> bool {
        let family = normalise_family(family);
        if family.is_empty() {
            return false;
        }
        let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) else {
            return false;
        };
        if let Some(existing) = self
            .faces
            .iter_mut()
            .find(|face| face.family == family && face.weight == weight && face.italic == italic)
        {
            existing.font = font;
        } else {
            self.faces.push(RegisteredFace {
                family,
                weight,
                italic,
                font,
            });
        }
        true
    }

    /// Number of web faces registered so far (embedded faces excluded).
    pub fn registered_faces(&self) -> usize {
        self.faces.len()
    }

    /// Best registered face for `style`, if any. Exact normalised-family
    /// matches are tried first (per requested family, in list order), then
    /// containment matches (a registered family contained in a requested
    /// name, or vice versa). Within a family, faces matching the requested
    /// style win, then the closest weight (>= 600 ties prefer the heavier
    /// face, lighter requests prefer the lighter face). An italic request
    /// with only upright faces returns an upright face; the painter still
    /// applies its synthesised shear as it does for embedded fonts.
    fn registered_for(&self, style: &ComputedStyle) -> Option<&Font> {
        if self.faces.is_empty() {
            return None;
        }
        let names: Vec<String> = style
            .font_family
            .split(',')
            .map(normalise_family)
            .filter(|name| !name.is_empty())
            .collect();
        let want_italic = style.font_style == FontStyle::Italic;
        for containment in [false, true] {
            for name in &names {
                let best = self
                    .faces
                    .iter()
                    .filter(|face| {
                        if containment {
                            face.family.contains(name.as_str())
                                || name.contains(face.family.as_str())
                        } else {
                            face.family == *name
                        }
                    })
                    .min_by_key(|face| {
                        // Style tier first, then weight distance; the last
                        // component breaks distance ties toward the heavier
                        // face for bold requests and the lighter otherwise.
                        let style_tier = u8::from(face.italic != want_italic);
                        let distance = face.weight.abs_diff(style.font_weight);
                        let tie = if style.font_weight >= 600 {
                            u32::MAX - u32::from(face.weight)
                        } else {
                            u32::from(face.weight)
                        };
                        (style_tier, distance, tie)
                    });
                if let Some(face) = best {
                    return Some(&face.font);
                }
            }
        }
        None
    }

    pub fn font_for(&self, style: &ComputedStyle) -> &Font {
        if let Some(font) = self.registered_for(style) {
            return font;
        }
        let pair = match Family::for_style(style) {
            Family::Sans => sans_pair(),
            Family::Serif => serif_pair(),
            Family::Mono => mono_pair(),
        };
        pair.font(style.font_weight)
    }

    pub fn advance(&self, ch: char, style: &ComputedStyle) -> f32 {
        self.font_for(style)
            .metrics(ch, style.font_size)
            .advance_width
    }

    pub fn text_width(&self, text: &str, style: &ComputedStyle) -> f32 {
        let font = self.font_for(style);
        text.chars()
            .map(|ch| {
                if ch == '\t' {
                    font.metrics(' ', style.font_size).advance_width * 4.0
                } else {
                    font.metrics(ch, style.font_size).advance_width
                }
            })
            .sum()
    }

    pub fn ascent(&self, style: &ComputedStyle) -> f32 {
        self.font_for(style)
            .horizontal_line_metrics(style.font_size)
            .map(|metrics| metrics.ascent)
            .unwrap_or(style.font_size * 0.8)
    }

    pub fn descent(&self, style: &ComputedStyle) -> f32 {
        self.font_for(style)
            .horizontal_line_metrics(style.font_size)
            .map(|metrics| metrics.descent.abs())
            .unwrap_or(style.font_size * 0.2)
    }
}
