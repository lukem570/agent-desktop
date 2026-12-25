//! Finds things in screenshots of apps that do not describe their own controls.
//!
//! - [`read_text`] finds text with Tesseract.
//! - [`find_controls`] finds boxes and icons by their shape.
//! - [`find_image`] finds copies of a given image.
//! - [`draw_marks`] draws numbered marks on a screenshot.

mod controls;
mod correct;
mod marks;
mod matching;
mod ocr;
mod template;

pub use controls::{Control, ControlKind, find_controls};
pub use image::{Rgb, RgbImage, RgbaImage};
pub use marks::draw_marks;
pub use matching::{TextMatch, find_text};
pub use ocr::{Line, Word, read_text};
pub use template::find_image;

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn right(self) -> i32 {
        self.x + self.width
    }

    pub fn bottom(self) -> i32 {
        self.y + self.height
    }

    pub fn area(self) -> i64 {
        self.width as i64 * self.height as i64
    }

    pub fn center(self) -> (f64, f64) {
        (self.x as f64 + self.width as f64 / 2.0, self.y as f64 + self.height as f64 / 2.0)
    }

    /// The common part, or `None` if there is none.
    pub fn intersection(self, other: Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let width = self.right().min(other.right()) - x;
        let height = self.bottom().min(other.bottom()) - y;
        (width > 0 && height > 0).then_some(Rect { x, y, width, height })
    }

    /// The smallest rectangle that contains both.
    pub fn union(self, other: Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let width = self.right().max(other.right()) - x;
        let height = self.bottom().max(other.bottom()) - y;
        Rect { x, y, width, height }
    }

    pub fn contains_center_of(self, other: Rect) -> bool {
        let (x, y) = other.center();
        (self.x as f64..self.right() as f64).contains(&x)
            && (self.y as f64..self.bottom() as f64).contains(&y)
    }

    pub fn offset(self, x: i32, y: i32) -> Rect {
        Rect { x: self.x + x, y: self.y + y, ..self }
    }

    /// The part of the smaller rectangle that the common part covers, from 0 to 1.
    pub fn overlap(self, other: Rect) -> f64 {
        let common = self.intersection(other).map_or(0, Rect::area);
        common as f64 / self.area().min(other.area()).max(1) as f64
    }
}

/// Cuts out `region`, which must overlap the image.
pub fn crop(image: &RgbImage, region: Rect) -> RgbImage {
    let all = Rect { x: 0, y: 0, width: image.width() as i32, height: image.height() as i32 };
    let r = region.intersection(all).unwrap_or(all);
    image::imageops::crop_imm(image, r.x as u32, r.y as u32, r.width as u32, r.height as u32)
        .to_image()
}

/// The smallest area that contains all differences between two images of the same size.
pub fn changed_area(a: &RgbImage, b: &RgbImage) -> Option<Rect> {
    if a.as_raw() == b.as_raw() {
        return None;
    }
    let pixels = a.enumerate_pixels().zip(b.pixels()).filter(|((_, _, a), b)| a != b);
    pixels
        .map(|((x, y, _), _)| Rect { x: x as i32, y: y as i32, width: 1, height: 1 })
        .reduce(Rect::union)
}

/// How many pixels differ. Images of different sizes differ completely.
pub fn changed_pixels(a: &RgbImage, b: &RgbImage) -> usize {
    if a.dimensions() != b.dimensions() {
        return usize::MAX;
    }
    a.pixels().zip(b.pixels()).filter(|(a, b)| a != b).count()
}

/// Enlarges an image without smoothing, so that single pixels stay visible.
pub fn enlarge(image: &RgbImage, factor: u32) -> RgbImage {
    let (width, height) = (image.width() * factor, image.height() * factor);
    image::imageops::resize(image, width, height, image::imageops::FilterType::Nearest)
}

/// Reads a PNG file.
pub fn open_png(path: &std::path::Path) -> anyhow::Result<RgbaImage> {
    use anyhow::Context;
    let bytes =
        std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .with_context(|| format!("{} is not a PNG image", path.display()))?;
    Ok(image.into_rgba8())
}
