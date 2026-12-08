//! 0.6.4 formula primitives and their serial custom-pattern dependency.
//! Stage-diff callers can supply hit sets; production evaluates lazily.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, OnceLock};

use babeldoc_font_core::FontMapper;
use babeldoc_ir::{BoundingBox, FontPool, ParagraphFinderIrPage, XobjId};
use regex::Regex;

use super::layout_helper::{CharacterLike, formular_height_ignore_char};

#[path = "formula_patterns.rs"]
mod formula_patterns;

static FORMULA_CHARACTER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9\[\]•]").expect("literal formula character regex"));

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormulaHelperError {
    EmptyCharacterList,
    MissingVisualBox,
    MissingCoordinate(&'static str),
    InvalidBase64,
    Base64PatternTypeError,
}

impl std::fmt::Display for FormulaHelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyCharacterList => f.write_str("min() iterable argument is empty"),
            Self::MissingVisualBox => f.write_str("formula character has no visual_bbox.box"),
            Self::MissingCoordinate(name) => write!(f, "formula helper input is missing {name}"),
            Self::InvalidBase64 => f.write_str("invalid base64-encoded formula font name"),
            Self::Base64PatternTypeError => {
                f.write_str("cannot use a string pattern on a bytes-like object")
            }
        }
    }
}

impl std::error::Error for FormulaHelperError {}

/// Evaluated only at serial consumer boundaries, after the reference guards.
/// Implementations must never be used by a CPU parallel worker.
pub trait FormulaPatternMatcher: Send + Sync + std::fmt::Debug {
    fn font(&self, name: &str) -> Result<bool, crate::StageError>;
    fn character(&self, text: &str) -> Result<bool, crate::StageError>;
    fn has_character_pattern(&self) -> bool {
        true
    }
}

pub fn start_char_with_matcher(
    text: &str,
    mapper: &impl FontCoverage,
    hit: Option<bool>,
    matcher: Option<&dyn FormulaPatternMatcher>,
) -> Result<bool, crate::StageError> {
    // These guards also decide whether Python may compile the custom regex.
    if matcher.is_some_and(|m| m.has_character_pattern())
        && !text.is_empty()
        && !text.contains("(cid:")
        && mapper.has_char(text)
    {
        if let Some(matcher) = matcher {
            return Ok(is_formulas_start_char(
                text,
                mapper,
                Some(matcher.character(text)?),
            ));
        }
    }
    Ok(is_formulas_start_char(text, mapper, hit))
}

pub fn font_with_matcher(
    name: &str,
    hits: Option<&BTreeSet<String>>,
    matcher: Option<&dyn FormulaPatternMatcher>,
) -> Result<bool, crate::StageError> {
    match matcher {
        Some(matcher) => matcher.font(name),
        None => is_formulas_font(name, hits).map_err(Into::into),
    }
}

pub trait FontCoverage {
    fn has_char(&self, character: &str) -> bool;
}

impl FontCoverage for FontMapper {
    fn has_char(&self, character: &str) -> bool {
        FontMapper::has_char(self, character)
    }
}

pub fn is_formulas_start_char(
    character: &str,
    font_mapper: &impl FontCoverage,
    character_pattern_hit: Option<bool>,
) -> bool {
    if character.is_empty() {
        return false;
    }
    if character.contains("(cid:") {
        return true;
    }
    if !font_mapper.has_char(character) {
        if character.chars().count() > 1
            && character
                .chars()
                .all(|ch| font_mapper.has_char(&ch.to_string()))
        {
            return false;
        }
        return true;
    }
    if character_pattern_hit == Some(true) {
        return true;
    }
    let first = character.chars().next().expect("nonempty checked");
    let cp = first as u32;
    if character != " "
        && (matches!(
            unicode_category(cp),
            Some("Mn" | "Sk" | "Sm" | "Zl" | "Zp" | "Zs" | "Co")
        ) || (0x370..0x400).contains(&cp))
    {
        return true;
    }
    FORMULA_CHARACTER_REGEX.is_match(character)
}

fn unicode_category(codepoint: u32) -> Option<&'static str> {
    let character = char::from_u32(codepoint)?;
    ["Mn", "Sk", "Sm", "Zl", "Zp", "Zs", "Co"]
        .into_iter()
        .find(|category| super::layout_helper::unicode::category_is(character, category))
}

pub fn is_formulas_middle_char(
    character: &str,
    font_mapper: &impl FontCoverage,
    character_pattern_hit: Option<bool>,
) -> bool {
    is_formulas_start_char(character, font_mapper, character_pattern_hit)
        || character.starts_with(',')
}

pub fn collect_page_formula_font_ids(
    page: &ParagraphFinderIrPage,
    font_pool: &FontPool,
    custom_font_pattern_hits: Option<&BTreeSet<String>>,
) -> Result<(BTreeSet<String>, BTreeMap<XobjId, BTreeSet<String>>), FormulaHelperError> {
    let mut page_ids = BTreeSet::new();
    for &font_id in page.fonts() {
        let Some(font) = font_pool.try_get(font_id) else {
            continue;
        };
        if is_formulas_font(&font.name, custom_font_pattern_hits)? {
            page_ids.insert(font.source_key.clone());
        }
    }
    let mut xobject_ids = BTreeMap::new();
    for xobject in page.xobjects() {
        let mut current = page_ids.clone();
        for &font_id in xobject.fonts() {
            let Some(font) = font_pool.try_get(font_id) else {
                continue;
            };
            if is_formulas_font(&font.name, custom_font_pattern_hits)? {
                current.insert(font.source_key.clone());
            } else {
                current.remove(&font.source_key);
            }
        }
        xobject_ids.insert(*xobject.xobj_id(), current);
    }
    Ok((page_ids, xobject_ids))
}

pub fn is_formulas_font(
    font_name: &str,
    custom_font_pattern_hits: Option<&BTreeSet<String>>,
) -> Result<bool, FormulaHelperError> {
    static PRECISE: OnceLock<Regex> = OnceLock::new();
    static EXCLUDE: OnceLock<Regex> = OnceLock::new();
    static DEFAULT_BROAD: OnceLock<Regex> = OnceLock::new();
    let precise = PRECISE.get_or_init(|| {
        Regex::new(formula_patterns::PRECISE_FORMULA_FONT_PATTERN)
            .expect("literal precise font regex")
    });
    let exclude = EXCLUDE.get_or_init(|| {
        Regex::new(formula_patterns::PATTERN_TEXT).expect("literal font exclusion regex")
    });
    let default_broad = DEFAULT_BROAD.get_or_init(|| {
        Regex::new(formula_patterns::DEFAULT_BROAD_PATTERN).expect("literal broad font regex")
    });

    let (font, base64_name) = if let Some(encoded) = font_name.strip_prefix("BASE64:") {
        let decoded = base64_decode_python_tolerant(encoded)?;
        let suffix = decoded
            .rsplit(|byte| *byte == b'+')
            .next()
            .unwrap_or_default();
        (String::from_utf8_lossy(suffix).into_owned(), true)
    } else {
        let suffix = font_name.rsplit('+').next().unwrap_or_default();
        (suffix.to_owned(), false)
    };
    if font.is_empty() {
        return Ok(false);
    }
    if base64_name {
        return Err(FormulaHelperError::Base64PatternTypeError);
    }
    if python_match(precise, &font) {
        return Ok(true);
    }
    if python_match(exclude, &font) {
        return Ok(false);
    }
    if let Some(hits) = custom_font_pattern_hits {
        return Ok(hits.contains(&font));
    }
    Ok(python_match(default_broad, &font))
}

fn python_match(pattern: &Regex, text: &str) -> bool {
    pattern
        .find(text)
        .is_some_and(|matched| matched.start() == 0)
        || text
            .strip_suffix('\n')
            .is_some_and(|without_final_newline| {
                pattern
                    .find(without_final_newline)
                    .is_some_and(|matched| matched.start() == 0)
            })
}

fn base64_decode_python_tolerant(input: &str) -> Result<Vec<u8>, FormulaHelperError> {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut cleaned = Vec::new();
    for byte in input.bytes() {
        if byte == b'=' || alphabet.contains(&byte) {
            cleaned.push(byte);
        }
    }
    let data_len = cleaned.iter().take_while(|byte| **byte != b'=').count();
    if data_len % 4 == 1 {
        return Err(FormulaHelperError::InvalidBase64);
    }
    let mut bits = 0u32;
    let mut bit_count = 0u8;
    let mut output = Vec::new();
    for byte in cleaned.into_iter().take(data_len) {
        let value = alphabet
            .iter()
            .position(|candidate| *candidate == byte)
            .ok_or(FormulaHelperError::InvalidBase64)? as u32;
        bits = (bits << 6) | value;
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            output.push((bits >> bit_count) as u8);
        }
    }
    Ok(output)
}

pub fn compute_formula_bounding_box<C: CharacterLike>(
    characters: &[C],
) -> Result<BoundingBox, FormulaHelperError> {
    if characters.is_empty() {
        return Err(FormulaHelperError::EmptyCharacterList);
    }
    let mut xs = Vec::with_capacity(characters.len());
    let mut ys = Vec::with_capacity(characters.len());
    let mut eligible_ys = Vec::new();
    for character in characters {
        let visual = character
            .char_visual_bbox()
            .ok_or(FormulaHelperError::MissingVisualBox)?;
        xs.push((visual.x, visual.x2));
        ys.push((visual.y, visual.y2));
        if !formular_height_ignore_char(character) {
            eligible_ys.push((visual.y, visual.y2));
        }
    }
    let min_x = xs.iter().map(|x| x.0).fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max);
    let ys_for_box = if eligible_ys.is_empty() {
        &ys
    } else {
        &eligible_ys
    };
    let min_y = ys_for_box.iter().map(|y| y.0).fold(f64::INFINITY, f64::min);
    let max_y = ys_for_box
        .iter()
        .map(|y| y.1)
        .fold(f64::NEG_INFINITY, f64::max);
    Ok(BoundingBox {
        x: min_x,
        y: min_y,
        x2: max_x,
        y2: max_y,
    })
}

/// Python re.match(r"^\(cid:\d+\)$", text), including its final-LF anchor.
pub fn is_cid_character(text: &str) -> bool {
    static CID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\(cid:\d+\)$").unwrap());
    CID.is_match(text) || text.strip_suffix('\n').is_some_and(|s| CID.is_match(s))
}

const FLOATING_ACCENT_CHARS: &[char] = &[
    'ˆ', '˜', '¯', '˙', '¨', 'ˇ', '˘', '´', '`', '^', '~',
];

/// Strips subset prefix (`ABCDEF+`) and decodes `BASE64:` font names when present.
pub fn clean_font_name(font_name: &str) -> String {
    if let Some(encoded) = font_name.strip_prefix("BASE64:") {
        if let Ok(decoded) = base64_decode_python_tolerant(encoded) {
            let suffix = decoded
                .rsplit(|byte| *byte == b'+')
                .next()
                .unwrap_or_default();
            return String::from_utf8_lossy(suffix).into_owned();
        }
    }
    font_name
        .rsplit('+')
        .next()
        .unwrap_or(font_name)
        .to_owned()
}

/// Returns true for small diacritic/accent glyphs (such as CMR10 `ˆ` U+02C6)
/// that sit above a base character and can detach during line splitting.
pub fn is_floating_accent(character: &impl CharacterLike) -> bool {
    let Some(text) = character.char_unicode_cow() else {
        return false;
    };
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() || ch.is_whitespace() {
        return false;
    }
    let Some(vb) = character.char_visual_bbox() else {
        return false;
    };
    if (vb.y2 - vb.y) > 4.5 || (vb.x2 - vb.x) > 9.0 {
        return false;
    }
    FLOATING_ACCENT_CHARS.contains(&ch)
        || super::layout_helper::unicode::category_is(ch, "Mn")
        || super::layout_helper::unicode::category_is(ch, "Sk")
}

/// Finds the nearby base glyph directly underneath a floating accent at `idx`.
pub fn find_accent_base<C: CharacterLike>(idx: usize, chars: &[C]) -> Option<usize> {
    let cvb = chars.get(idx)?.char_visual_bbox()?;
    let cx = 0.5 * (cvb.x + cvb.x2);
    let cw = cvb.x2 - cvb.x;
    let lo = idx.saturating_sub(6);
    let hi = (idx + 7).min(chars.len());
    let mut best: Option<(usize, u8, f64)> = None;
    for (k, base) in chars.iter().enumerate().take(hi).skip(lo) {
        if k == idx {
            continue;
        }
        let Some(btext) = base.char_unicode_cow() else {
            continue;
        };
        if btext.is_empty()
            || btext.chars().all(char::is_whitespace)
            || is_floating_accent(base)
        {
            continue;
        }
        let Some(bvb) = base.char_visual_bbox() else {
            continue;
        };
        let bx = 0.5 * (bvb.x + bvb.x2);
        let bw = bvb.x2 - bvb.x;
        let x_overlap = cvb.x2.min(bvb.x2) - cvb.x.max(bvb.x);
        if x_overlap < -1.5 && (cx - bx).abs() > bw.max(cw) * 0.75 + 1.5 {
            continue;
        }
        let y_gap = cvb.y - bvb.y2;
        if !((-2.0..=4.5).contains(&y_gap) && cvb.y2 > bvb.y2 - 0.5 && bvb.y < cvb.y) {
            continue;
        }
        let priority = if k.abs_diff(idx) == 1 { 0u8 } else { 1u8 };
        let dist = (cx - bx).abs() + y_gap.abs();
        let is_better = match best {
            None => true,
            Some((_, bp, bd)) => {
                priority < bp || (priority == bp && dist.total_cmp(&bd).is_lt())
            }
        };
        if is_better {
            best = Some((k, priority, dist));
        }
    }
    best.map(|(k, _, _)| k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::layout_helper::CharacterInput;

    fn make_char(text: &str, x: f64, y: f64, x2: f64, y2: f64) -> CharacterInput {
        let b = BoundingBox { x, y, x2, y2 };
        CharacterInput {
            bounding_box: Some(b),
            visual_bbox: Some(b),
            char_unicode: Some(text.to_owned()),
            is_synthetic_space: text == " ",
        }
    }

    #[test]
    fn clean_font_name_strips_subset_prefix() {
        assert_eq!(clean_font_name("ABCDEF+CMBX10"), "CMBX10");
        assert_eq!(clean_font_name("CMR10"), "CMR10");
    }

    #[test]
    fn floating_hat_matches_underlying_ell() {
        let chars = vec![
            make_char("n", 100.0, 400.0, 105.0, 405.0),
            make_char("ˆ", 108.5, 408.2, 111.5, 410.2),
            make_char("ℓ", 108.0, 400.0, 112.0, 407.1),
        ];
        assert!(!is_floating_accent(&chars[0]));
        assert!(is_floating_accent(&chars[1]));
        assert!(!is_floating_accent(&chars[2]));
        assert_eq!(find_accent_base(1, &chars), Some(2));
    }
}
