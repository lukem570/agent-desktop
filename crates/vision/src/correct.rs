//! Correcting letters that Tesseract confuses, by their height and shape.

use image::GrayImage;

use crate::{Line, Rect, ocr::Word};

/// Letters that look the same in upper and lower case, except for their height.
const SAME_SHAPE: &str = "CcOoSsUuVvWwXxZz";
/// Lower case letters are at most this high, compared to upper case ones.
const LOWER_HEIGHT: f32 = 0.87;
/// Darkness from which a pixel belongs to a letter.
const INK: u8 = 50;

/// `flat` shows the text dark on white.
pub fn correct(lines: &mut [Line], flat: &GrayImage) {
    for line in lines {
        let full_height = line.words.iter().filter(|word| has_full_height(word));
        let full_height = full_height.map(|word| word.height).fold(0.0, f32::max);
        for word in &mut line.words {
            let ends = |c: char| !c.is_alphanumeric();
            let is_same_shape =
                |text: &str| !text.is_empty() && text.chars().all(|c| SAME_SHAPE.contains(c));
            if is_same_shape(word.text.trim_matches(ends))
                && word.height <= LOWER_HEIGHT * full_height
            {
                word.text = word.text.to_lowercase();
            }
            word.text = correct_letters(&word.text);
            if word.text.contains(['6', '8']) {
                word.text = correct_zeros(&word.text, word.rect, flat);
            }
        }
    }
}

/// Replaces zeros in words. "0K" and "S0S" are words, but "0", "0x1F" and "F0" can be
/// numbers.
fn correct_letters(text: &str) -> String {
    let is_word = text.chars().all(|c| c.is_ascii_uppercase() || c == '0' || !c.is_alphanumeric())
        && text.chars().any(|c| c.is_ascii_uppercase())
        && !text.ends_with('0');
    if is_word { text.replace('0', "O") } else { text.to_owned() }
}

/// Whether a word contains letters that are certainly as high as upper case ones.
fn has_full_height(word: &Word) -> bool {
    let is_high = |c: char| {
        c.is_ascii_digit()
            || "bdfhkl".contains(c)
            || (c.is_ascii_uppercase() && !SAME_SHAPE.contains(c))
    };
    word.text.chars().any(is_high)
}

/// Many fonts for code have a dot in the zero, which then looks like an 8 or 6.
fn correct_zeros(text: &str, rect: Rect, flat: &GrayImage) -> String {
    let glyphs = split(rect, flat);
    if glyphs.len() != text.chars().count() {
        return text.to_owned();
    }
    let letters = text.chars().zip(glyphs);
    letters
        .map(|(c, glyph)| if "68".contains(c) && has_dot(glyph, flat) { '0' } else { c })
        .collect()
}

fn ink(flat: &GrayImage, x: i32, y: i32) -> u8 {
    let pixel = u32::try_from(x).ok().zip(u32::try_from(y).ok());
    pixel.and_then(|(x, y)| flat.get_pixel_checked(x, y)).map_or(0, |pixel| 255 - pixel.0[0])
}

/// The letters of a word, if there are gaps between them.
fn split(rect: Rect, flat: &GrayImage) -> Vec<Rect> {
    let rows = rect.y - 1..rect.bottom() + 1;
    let mut glyphs: Vec<Rect> = Vec::new();
    let mut is_inside = false;
    for x in rect.x - 1..=rect.right() + 1 {
        let mut inked = rows.clone().filter(|y| ink(flat, x, *y) >= INK);
        let (first, last) = (inked.next(), inked.next_back());
        if let Some(top) = first {
            let bottom = last.unwrap_or(top) + 1;
            let column = Rect { x, y: top, width: 1, height: bottom - top };
            match glyphs.last_mut() {
                Some(glyph) if is_inside => *glyph = glyph.union(column),
                _ => glyphs.push(column),
            }
        }
        is_inside = first.is_some();
    }
    glyphs
}

/// Whether the middle row crosses the left side, a separate dot and the right side.
fn has_dot(glyph: Rect, flat: &GrayImage) -> bool {
    if glyph.width < 5 {
        return false;
    }
    let middle = glyph.y + glyph.height / 2;
    let rows = if glyph.height % 2 == 0 { middle - 1..=middle } else { middle..=middle };
    let count = rows.clone().count() as f32;
    let row: Vec<f32> = (glyph.x..glyph.right())
        .map(|x| rows.clone().map(|y| ink(flat, x, y) as f32).sum::<f32>() / count)
        .collect();
    let third = row.len() / 3;
    let peak = |from: usize, to: usize| {
        (from..to).max_by(|a, b| row[*a].total_cmp(&row[*b])).unwrap_or(from)
    };
    let (left, dot, right) = (
        peak(0, third + 1),
        peak(third + 1, row.len() - third - 1),
        peak(row.len() - third - 1, row.len()),
    );
    let lowest = |from: usize, to: usize| row[from..=to].iter().copied().fold(f32::MAX, f32::min);
    let is_gap = |from: usize, to: usize| lowest(from, to) < 0.75 * row[from].min(row[to]);
    let sides = row[left].min(row[right]);
    left < dot
        && dot < right
        && row[dot] > 0.3 * sides
        && sides > 0.6 * row[left].max(row[right]).max(row[dot])
        && is_gap(left, dot)
        && is_gap(dot, right)
}

#[cfg(test)]
mod tests {
    use image::Luma;

    use super::*;

    fn word(text: &str, height: f32) -> Word {
        Word { text: text.into(), rect: Rect::default(), height, confidence: 90.0 }
    }

    fn corrected(words: &[(&str, f32)]) -> String {
        let words = words.iter().map(|(text, height)| word(text, *height)).collect();
        let mut lines = [Line { words }];
        correct(&mut lines, &GrayImage::new(1, 1));
        lines[0].text()
    }

    #[test]
    fn case_follows_the_height() {
        assert_eq!(corrected(&[("X:", 7.6), ("1024", 10.0)]), "x: 1024");
        assert_eq!(corrected(&[("X:", 10.0), ("1024", 10.0)]), "X: 1024");
        assert_eq!(corrected(&[("X", 7.0)]), "X");
        assert_eq!(corrected(&[("Exit", 7.0), ("Help", 10.0)]), "Exit Help");
    }

    #[test]
    fn zeros_in_words_are_letters() {
        assert_eq!(corrected(&[("0K", 10.0), ("S0S!", 10.0)]), "OK SOS!");
        for text in ["0", "0x1F", "007", "0.5", "10", "F0", "A0B1"] {
            assert_eq!(corrected(&[(text, 10.0)]), text);
        }
    }

    #[test]
    fn zeros_with_a_dot_are_not_eights() {
        let draw = |rows: &[&str]| {
            GrayImage::from_fn(20, 9, |x, y| {
                let row = rows.get((y as usize).wrapping_sub(1)).copied().unwrap_or_default();
                let is_ink = row.as_bytes().get((x as usize).wrapping_sub(2)) == Some(&b'#');
                Luma([if is_ink { 0 } else { 255 }])
            })
        };
        let rect = Rect { x: 2, y: 1, width: 5, height: 7 };
        let zero = draw(&[" ### ", "#   #", "#   #", "# # #", "#   #", "#   #", " ### "]);
        let eight = draw(&[" ### ", "#   #", "#   #", " ### ", "#   #", "#   #", " ### "]);
        assert_eq!(correct_zeros("8", rect, &zero), "0");
        assert_eq!(correct_zeros("8", rect, &eight), "8");
    }
}
