//! Drawing numbered marks.

use image::{Rgb, RgbImage};

use crate::Rect;

/// Digits, 3 by 5 pixels, one row per number, highest bit on the left.
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 2, 2, 2],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];
const SCALE: i32 = 2;
/// Background colors of the numbers. White digits are readable on all of them.
const COLORS: [[u8; 3]; 5] =
    [[200, 30, 30], [20, 90, 200], [15, 120, 50], [140, 40, 160], [170, 80, 0]];

/// Draws an outline and a number, from 1, for each rectangle.
pub fn draw_marks(image: &mut RgbImage, rects: &[Rect]) {
    let mut labels: Vec<Rect> = Vec::new();
    for (index, rect) in rects.iter().enumerate() {
        let color = COLORS[index % COLORS.len()];
        for x in rect.x - 1..=rect.right() {
            put(image, x, rect.y - 1, color);
            put(image, x, rect.bottom(), color);
        }
        for y in rect.y - 1..=rect.bottom() {
            put(image, rect.x - 1, y, color);
            put(image, rect.right(), y, color);
        }

        let digits = (index + 1).to_string();
        let width = digits.len() as i32 * 4 * SCALE + SCALE;
        let height = 7 * SCALE;
        // Prefer places that cover neither the control nor another number.
        let places = [
            (rect.x - 1 - width, rect.y - 1),
            (rect.x - 1, rect.y - 1 - height),
            (rect.right() + 1, rect.y - 1),
            (rect.x - 1, rect.bottom() + 1),
            (rect.right() + 1 - width, rect.y - 1 - height),
        ];
        let screen =
            Rect { x: 0, y: 0, width: image.width() as i32, height: image.height() as i32 };
        let label = places.map(|(x, y)| Rect { x, y, width, height });
        let cost = |label: &Rect| {
            let hidden = label.area() - label.intersection(screen).map_or(0, Rect::area);
            let covered = |others: &[Rect]| -> i64 {
                others.iter().filter_map(|other| other.intersection(*label)).map(Rect::area).sum()
            };
            hidden * 10 + covered(&labels) * 5 + covered(rects)
        };
        let label = label.into_iter().min_by_key(cost).unwrap();
        // Keep the whole number on the image.
        let label = Rect {
            x: label.x.min(screen.width - width).max(0),
            y: label.y.min(screen.height - height).max(0),
            ..label
        };
        labels.push(label);
        draw_label(image, label, &digits, color);
    }
}

fn draw_label(image: &mut RgbImage, label: Rect, digits: &str, color: [u8; 3]) {
    for y in label.y..label.bottom() {
        for x in label.x..label.right() {
            put(image, x, y, color);
        }
    }
    for (position, digit) in digits.bytes().enumerate() {
        for (row, bits) in DIGITS[(digit - b'0') as usize].iter().enumerate() {
            for column in (0..3).filter(|column| bits >> (2 - column) & 1 == 1) {
                let x = label.x + SCALE + (position as i32 * 4 + column) * SCALE;
                let y = label.y + SCALE + row as i32 * SCALE;
                for (dx, dy) in (0..SCALE * SCALE).map(|i| (i % SCALE, i / SCALE)) {
                    put(image, x + dx, y + dy, [255, 255, 255]);
                }
            }
        }
    }
}

fn put(image: &mut RgbImage, x: i32, y: i32, color: [u8; 3]) {
    if let (Ok(x), Ok(y)) = (x.try_into(), y.try_into())
        && let Some(pixel) = image.get_pixel_mut_checked(x, y)
    {
        *pixel = Rgb(color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_stay_on_the_image_and_off_the_control() {
        let mut image = RgbImage::new(100, 60);
        let rects = [
            Rect { x: 40, y: 20, width: 20, height: 10 },
            Rect { x: 0, y: 0, width: 100, height: 60 },
        ];
        draw_marks(&mut image, &rects);
        let white = |image: &RgbImage| image.pixels().filter(|p| p.0 == [255; 3]).count();
        // The digits 1 and 2 have 8 and 11 pixels, each drawn as 4.
        assert_eq!(white(&image), (8 + 11) * 4);
        assert_eq!(image.get_pixel(50, 25).0, [0; 3]);
        assert_eq!(image.get_pixel(39, 25).0, COLORS[0]);
    }
}
