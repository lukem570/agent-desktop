//! Finding copies of a given image.

use anyhow::{Result, ensure};
use image::{RgbImage, RgbaImage};

use crate::Rect;

/// Largest mean difference per color value. Allows for other smoothing of edges.
const MAX_DIFFERENCE: u64 = 12;
const MAX_RESULTS: usize = 20;
const MAX_SIDE: u32 = 256;

/// Finds places in `image` that look like `template`, best first. Transparent parts of
/// the template match anything. The size must be the same.
pub fn find_image(image: &RgbImage, template: &RgbaImage) -> Result<Vec<Rect>> {
    let (width, height) = template.dimensions();
    ensure!(
        (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
        "the image to find must be at most {MAX_SIDE} pixels per side"
    );
    if width > image.width() || height > image.height() {
        return Ok(Vec::new());
    }
    let mut pixels: Vec<_> = template
        .enumerate_pixels()
        .filter(|(_, _, pixel)| pixel.0[3] >= 128)
        .map(|(x, y, pixel)| (y as usize * image.width() as usize + x as usize, pixel.0))
        .collect();
    let first = pixels.first().map(|(_, pixel)| *pixel);
    ensure!(
        pixels.iter().any(|(_, pixel)| Some(*pixel) != first)
            || pixels.len() < (width * height) as usize,
        "the image to find has only one color, so it would match everywhere"
    );
    ensure!(!pixels.is_empty(), "the image to find is transparent");
    // Look at spread out pixels first, so that wrong places are left early.
    let count = pixels.len();
    let stride = (count * 5 / 8).max(1);
    let stride = (stride..).find(|stride| gcd(*stride, count) == 1).unwrap();
    pixels = (0..count).map(|i| pixels[i * stride % count]).collect();

    let raw = image.as_raw();
    let limit = MAX_DIFFERENCE * 3 * count as u64;
    let mut found: Vec<(u64, Rect)> = Vec::new();
    for y in 0..=image.height() - height {
        for x in 0..=image.width() - width {
            let start = y as usize * image.width() as usize + x as usize;
            let mut total = 0;
            let mut matches = true;
            for (i, (offset, color)) in pixels.iter().enumerate() {
                let at = (start + offset) * 3;
                let difference: u32 = (0..3).map(|c| raw[at + c].abs_diff(color[c]) as u32).sum();
                total += difference as u64;
                // Allow some more at the start, where few pixels were compared.
                if total > limit || (i == 15 && total > MAX_DIFFERENCE * 3 * 16 * 4) {
                    matches = false;
                    break;
                }
            }
            if matches {
                let rect =
                    Rect { x: x as i32, y: y as i32, width: width as i32, height: height as i32 };
                found.push((total, rect));
            }
        }
    }
    found.sort_by_key(|(difference, _)| *difference);
    let mut result: Vec<Rect> = Vec::new();
    for (_, rect) in found {
        if result.len() < MAX_RESULTS && result.iter().all(|other| other.overlap(rect) < 0.3) {
            result.push(rect);
        }
    }
    Ok(result)
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use image::{Rgb, Rgba};

    use super::*;

    #[test]
    fn finds_all_copies() {
        // A ring with a transparent middle.
        let template = RgbaImage::from_fn(16, 16, |x, y| {
            let edge = x < 3 || y < 3 || x > 12 || y > 12;
            Rgba(if edge { [200, (x * 10) as u8, 40, 255] } else { [0, 0, 0, 0] })
        });
        let mut image =
            RgbImage::from_fn(200, 100, |x, y| Rgb([(x % 50) as u8, (y % 50) as u8, 90]));
        let places = [(20, 30), (150, 70)];
        for (left, top) in places {
            for (x, y, pixel) in template.enumerate_pixels().filter(|(_, _, p)| p.0[3] > 0) {
                // A little noise, as from other smoothing.
                let [r, g, b, _] = pixel.0;
                image.put_pixel(left + x, top + y, Rgb([r - 5, g, b + 5]));
            }
        }
        let mut found = find_image(&image, &template).unwrap();
        found.sort_by_key(|rect| rect.x);
        let found: Vec<_> = found.iter().map(|rect| (rect.x as u32, rect.y as u32)).collect();
        assert_eq!(found, places);
    }

    #[test]
    fn rejects_images_that_match_everywhere() {
        let image = RgbImage::new(50, 50);
        assert!(find_image(&image, &RgbaImage::from_pixel(5, 5, Rgba([0, 0, 0, 255]))).is_err());
        assert!(find_image(&image, &RgbaImage::new(5, 5)).is_err());
    }
}
