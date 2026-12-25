//! Finding copies of a given image.

use std::{
    collections::BTreeSet,
    iter::repeat,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use anyhow::{Context, Result, ensure};
use image::{RgbImage, RgbaImage, imageops};

use crate::Rect;

/// Largest mean difference per color value. Allows for other smoothing of edges.
const MAX_DIFFERENCE: u64 = 12;
const MAX_RESULTS: usize = 20;
const MAX_SIDE: u32 = 256;

/// Sizes to try if the image is not found in its own size.
const SCALES: std::ops::RangeInclusive<f32> = 0.5..=3.0;
const SCALE_STEP: f32 = 1.04;
/// Smaller images look like too many other things.
const MIN_SCALED_SIDE: u32 = 10;
/// Images are reduced to about this side for the first search.
const REDUCED_SIDE: u32 = 12;
const MAX_REDUCTION: u32 = 6;
/// Largest mean difference for another size, and how this compares to the contrast.
const MAX_SCALED_DIFFERENCE: f32 = 22.0;
const MAX_CONTRAST_PART: f32 = 0.45;

/// Finds places in `image` that look like `template`, best first. Transparent parts of
/// the template match anything. If there are none in the size of the template, this
/// looks for the size from half to three times that matches best.
pub fn find_image(image: &RgbImage, template: &RgbaImage) -> Result<Vec<Rect>> {
    let (width, height) = template.dimensions();
    ensure!(
        (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
        "the image to find must be at most {MAX_SIDE} pixels per side"
    );
    let mut visible = template.pixels().filter(|pixel| pixel.0[3] >= 128);
    let first = visible.next().context("the image to find is transparent")?;
    ensure!(
        visible.clone().any(|pixel| pixel != first)
            || visible.count() + 1 < (width * height) as usize,
        "the image to find has only one color, so it would match everywhere"
    );
    let found = search(image, template, MAX_DIFFERENCE, everywhere(image, template));
    if !found.is_empty() {
        return Ok(best_places(found));
    }

    let scales = std::iter::successors(Some(*SCALES.start()), |scale| Some(scale * SCALE_STEP));
    let mut sizes: Vec<(u32, u32)> = scales
        .take_while(|scale| SCALES.contains(scale))
        .map(|scale| {
            ((width as f32 * scale).round() as u32, (height as f32 * scale).round() as u32)
        })
        .filter(|(width, height)| *width.min(height) >= MIN_SCALED_SIDE)
        .collect();
    sizes.dedup();
    let limit = MAX_SCALED_DIFFERENCE.min(contrast(template) * MAX_CONTRAST_PART) as u64;
    let reduced: Vec<RgbImage> = (1..=MAX_REDUCTION)
        .map(|factor| {
            let (width, height) = (image.width() / factor, image.height() / factor);
            imageops::thumbnail(image, width.max(1), height.max(1))
        })
        .collect();
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism().map_or(1, |count| count.get());
    let results: Vec<Vec<(u64, Rect)>> = thread::scope(|scope| {
        let work = || {
            let sizes = std::iter::from_fn(|| sizes.get(next.fetch_add(1, Ordering::Relaxed)));
            let search = |&(width, height): &(u32, u32)| {
                let template = resize(template, width, height);
                // Small copies of both images show where a closer look is worth it.
                let factor = (width.min(height) / REDUCED_SIDE).clamp(1, MAX_REDUCTION);
                let reduced = &reduced[factor as usize - 1];
                if factor == 1 {
                    return search(reduced, &template, limit, everywhere(reduced, &template));
                }
                let small = resize(&template, width / factor, height / factor);
                let mut found = search(reduced, &small, limit * 3 / 2, everywhere(reduced, &small));
                found.sort_by_key(|(difference, _)| *difference);
                let near = |rect: Rect| {
                    let range = |at: i32| {
                        let at = at as u32 * factor;
                        at.saturating_sub(factor)..at + factor + 1
                    };
                    range(rect.y).flat_map(move |y| range(rect.x).map(move |x| (x, y)))
                };
                let places: BTreeSet<_> = best_places(found).into_iter().flat_map(near).collect();
                search(image, &template, limit, places.into_iter())
            };
            sizes.map(search).collect::<Vec<_>>()
        };
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
    });
    let best = results.into_iter().filter_map(|found| {
        let best = found.iter().map(|(difference, _)| *difference).min()?;
        Some((best, found))
    });
    Ok(best.min_by_key(|(best, _)| *best).map_or(Vec::new(), |(_, found)| best_places(found)))
}

/// The mean difference from the mean color, per color value.
fn contrast(template: &RgbaImage) -> f32 {
    let visible: Vec<_> = template.pixels().filter(|pixel| pixel.0[3] >= 128).collect();
    let count = visible.len() as f32;
    let deviation = |channel: usize| {
        let mean = visible.iter().map(|pixel| pixel.0[channel] as f32).sum::<f32>() / count;
        visible.iter().map(|pixel| (pixel.0[channel] as f32 - mean).abs()).sum::<f32>() / count
    };
    (0..3).map(deviation).sum::<f32>() / 3.0
}

fn resize(template: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    imageops::resize(template, width, height, imageops::FilterType::Triangle)
}

fn everywhere(image: &RgbImage, template: &RgbaImage) -> impl Iterator<Item = (u32, u32)> {
    let columns = (image.width() + 1).saturating_sub(template.width());
    let rows = (image.height() + 1).saturating_sub(template.height());
    (0..rows).flat_map(move |y| (0..columns).map(move |x| (x, y)))
}

/// Compares the template with the given places. Returns the places with a mean difference of
/// up to `max_difference` per color value, and the difference in thousandths.
fn search(
    image: &RgbImage,
    template: &RgbaImage,
    max_difference: u64,
    places: impl Iterator<Item = (u32, u32)>,
) -> Vec<(u64, Rect)> {
    let (width, height) = template.dimensions();
    let mut pixels: Vec<_> = template
        .enumerate_pixels()
        .filter(|(_, _, pixel)| pixel.0[3] >= 128)
        .map(|(x, y, pixel)| (y as usize * image.width() as usize + x as usize, pixel.0))
        .collect();
    if pixels.is_empty() {
        return Vec::new();
    }
    // Look at spread out pixels first, so that wrong places are left early.
    let count = pixels.len();
    let stride = (count * 5 / 8).max(1);
    let stride = (stride..).find(|stride| gcd(*stride, count) == 1).unwrap();
    pixels = (0..count).map(|i| pixels[i * stride % count]).collect();

    let raw = image.as_raw();
    let limit = max_difference * 3 * count as u64;
    let mut found: Vec<(u64, Rect)> = Vec::new();
    for (x, y) in places {
        if x + width > image.width() || y + height > image.height() {
            continue;
        }
        let start = y as usize * image.width() as usize + x as usize;
        let mut total = 0;
        let mut compared = 0;
        // Allow more at the start, where few pixels were compared.
        let matches = pixels
            .chunks(16)
            .zip([4.0, 3.0, 2.5, 2.0].into_iter().chain(repeat(1.7)))
            .all(|(chunk, tolerance)| {
                for (offset, color) in chunk {
                    let at = (start + offset) * 3;
                    let place = &raw[at..at + 3];
                    total += (0..3).map(|c| place[c].abs_diff(color[c]) as u64).sum::<u64>();
                }
                compared += chunk.len() as u64;
                total <= limit
                    && total <= (max_difference as f32 * 3.0 * compared as f32 * tolerance) as u64
            });
        if matches {
            let rect =
                Rect { x: x as i32, y: y as i32, width: width as i32, height: height as i32 };
            found.push((total * 1000 / (3 * count as u64), rect));
        }
    }
    found
}

/// Of places that overlap, keeps the best one.
fn best_places(mut found: Vec<(u64, Rect)>) -> Vec<Rect> {
    found.sort_by_key(|(difference, _)| *difference);
    let mut result: Vec<Rect> = Vec::new();
    for (_, rect) in found {
        if result.len() < MAX_RESULTS && result.iter().all(|other| other.overlap(rect) < 0.3) {
            result.push(rect);
        }
    }
    result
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

    #[test]
    fn finds_other_sizes() {
        // A disc with a bar on it.
        let icon = |size: u32| {
            RgbaImage::from_fn(size, size, |x, y| {
                let (x, y) =
                    ((x as f32 + 0.5) / size as f32 - 0.5, (y as f32 + 0.5) / size as f32 - 0.5);
                match (x * x + y * y < 0.22, y.abs() < 0.1 && x.abs() < 0.3) {
                    (true, true) => Rgba([250, 250, 250, 255]),
                    (true, false) => Rgba([200, 40, 60, 255]),
                    _ => Rgba([0, 0, 0, 0]),
                }
            })
        };
        let mut image = RgbImage::from_fn(400, 300, |x, y| {
            // Noise and buttons, in which nothing must be found.
            Rgb(if (x / 40 + y / 30) % 2 == 0 { [40, 44, 52] } else { [210, 60, 70] })
        });
        for size in [24, 48, 90] {
            assert!(find_image(&image, &icon(size)).unwrap().is_empty(), "size {size}");
        }
        for (x, y, pixel) in icon(48).enumerate_pixels().filter(|(_, _, p)| p.0[3] > 0) {
            let [r, g, b, _] = pixel.0;
            image.put_pixel(130 + x, 77 + y, Rgb([r, g, b]));
        }
        for size in [24, 32, 48, 90] {
            let found = find_image(&image, &icon(size)).unwrap();
            assert_eq!(found.len(), 1, "size {size}: {found:?}");
            let expected = Rect { x: 130, y: 77, width: 48, height: 48 };
            assert!(found[0].overlap(expected) > 0.9, "size {size}: {found:?}");
            assert!((found[0].width - 48).abs() <= 3, "size {size}: {found:?}");
        }
    }
}
