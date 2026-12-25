//! Finding boxes and icons by their shape.

use image::{Rgb, RgbImage};

use crate::{Line, Rect};

/// Largest color step between neighbors in one area, so that gradients stay whole.
const SAME: u8 = 6;
/// Smallest color step that counts as an edge.
const EDGE: u8 = 24;
const MIN_BOX: i32 = 10;
const MIN_ICON: i32 = 7;
const MAX_ICON: i32 = 72;
/// Edges this far apart belong to one icon.
const ICON_GAP: usize = 2;
/// A box with more lines of text is a panel, not a control.
const MAX_LINES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlKind {
    /// A rectangle of one color, such as a button or a text field.
    Box,
    /// A small shape that is not text.
    Icon,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    pub kind: ControlKind,
    pub rect: Rect,
    /// The text inside a box.
    pub text: String,
}

/// Finds what looks like a control. `lines` is the text in the image, which is not
/// reported as icons. Boxes that contain other boxes are left out.
pub fn find_controls(image: &RgbImage, lines: &[Line]) -> Vec<Control> {
    let texts: Vec<Rect> = lines.iter().map(Line::rect).collect();
    let boxes = find_boxes(image).rects;
    let is_leaf = |rect: &Rect| {
        let inner = |other: &&Rect| {
            *other != rect && other.area() < rect.area() && rect.overlap(**other) > 0.9
        };
        // The inside of a letter such as "O" is a box too, but not a control.
        let real = |other: &&Rect| !texts.iter().any(|text| text.overlap(**other) > 0.6);
        !boxes.iter().filter(real).any(|other| inner(&other))
    };
    let mut controls: Vec<Control> = Vec::new();
    for rect in boxes.iter().filter(|rect| is_leaf(rect)) {
        let inside: Vec<_> =
            lines.iter().filter(|line| rect.contains_center_of(line.rect())).collect();
        let is_in_text =
            texts.iter().any(|text| text.overlap(*rect) > 0.6 && text.area() > rect.area());
        if inside.len() <= MAX_LINES && !is_in_text {
            let text = inside.iter().map(|line| line.text()).collect::<Vec<_>>().join(" ");
            controls.push(Control { kind: ControlKind::Box, rect: *rect, text });
        }
    }
    for rect in find_icons(image) {
        let is_text = texts.iter().any(|text| text.overlap(rect) > 0.3);
        // The outline of a box is not an icon.
        let is_box = controls.iter().any(|control| {
            let common = control.rect.intersection(rect).map_or(0, Rect::area);
            control.kind == ControlKind::Box
                && common as f64 > 0.5 * rect.area() as f64
                && control.rect.area() as f64 <= 2.0 * rect.area() as f64
        });
        if !is_text && !is_box {
            controls.push(Control { kind: ControlKind::Icon, rect, text: String::new() });
        }
    }
    controls.sort_by_key(|control| (control.rect.y, control.rect.x));
    controls
}

fn step(a: &Rgb<u8>, b: &Rgb<u8>) -> u8 {
    a.0.iter().zip(b.0).map(|(a, b)| a.abs_diff(b)).max().unwrap_or(0)
}

/// Sets of connected pixels, as a union-find structure.
struct Areas {
    parents: Vec<u32>,
}

impl Areas {
    fn new(count: usize) -> Self {
        Self { parents: (0..count as u32).collect() }
    }

    fn root(&mut self, mut index: usize) -> usize {
        while self.parents[index] as usize != index {
            // Shorten the path for later calls.
            self.parents[index] = self.parents[self.parents[index] as usize];
            index = self.parents[index] as usize;
        }
        index
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.parents[a.max(b)] = a.min(b) as u32;
    }
}

/// Bounds and pixel count of an area.
#[derive(Clone, Copy)]
struct Bounds {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
    count: usize,
}

impl Bounds {
    fn rect(self) -> Rect {
        Rect {
            x: self.left as i32,
            y: self.top as i32,
            width: (self.right - self.left + 1) as i32,
            height: (self.bottom - self.top + 1) as i32,
        }
    }
}

/// The bounds of each area by its root. `include` selects the pixels.
fn bounds(
    areas: &mut Areas,
    width: usize,
    include: impl Fn(usize) -> bool,
) -> Vec<(usize, Bounds)> {
    let mut result: Vec<Option<Bounds>> = vec![None; areas.parents.len()];
    for index in (0..areas.parents.len()).filter(|index| include(*index)) {
        let (x, y) = (index % width, index / width);
        let root = areas.root(index);
        let new = Bounds { left: x, top: y, right: x, bottom: y, count: 0 };
        let area = result[root].get_or_insert(new);
        area.left = area.left.min(x);
        area.right = area.right.max(x);
        area.bottom = y;
        area.count += 1;
    }
    result.into_iter().enumerate().filter_map(|(root, area)| Some((root, area?))).collect()
}

/// Rectangles of one color.
pub(crate) struct Boxes {
    pub rects: Vec<Rect>,
    /// The index in `rects` plus 1 for each pixel of the image that has the color of
    /// that box, or 0.
    pub owners: Vec<u32>,
}

pub(crate) fn find_boxes(image: &RgbImage) -> Boxes {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let pixels: Vec<&Rgb<u8>> = image.pixels().collect();
    let mut areas = Areas::new(pixels.len());
    for index in 0..pixels.len() {
        if index % width + 1 < width && step(pixels[index], pixels[index + 1]) <= SAME {
            areas.join(index, index + 1);
        }
        if index + width < pixels.len() && step(pixels[index], pixels[index + width]) <= SAME {
            areas.join(index, index + width);
        }
    }
    let image_area = (width * height) as i64;
    let mut rects = Vec::new();
    let mut numbers = vec![0; pixels.len()];
    for (root, area) in bounds(&mut areas, width, |_| true) {
        let rect = area.rect();
        if rect.width < MIN_BOX || rect.height < MIN_BOX || rect.area() * 2 > image_area {
            continue;
        }
        // Text leaves holes, and round corners are missing.
        if (area.count as i64) * 2 < rect.area() {
            continue;
        }
        // All four sides must be mostly straight.
        let (w, h) = (rect.width as usize, rect.height as usize);
        let mut side = |start: usize, stride: usize, length: usize| {
            let on = (0..length).filter(|i| areas.root(start + i * stride) == root).count();
            on * 2 >= length
        };
        let start = area.top * width + area.left;
        if side(start, 1, w)
            && side(start + (h - 1) * width, 1, w)
            && side(start, width, h)
            && side(start + w - 1, width, h)
        {
            rects.push(rect);
            numbers[root] = rects.len() as u32;
        }
    }
    let owners = (0..pixels.len()).map(|index| numbers[areas.root(index)]).collect();
    Boxes { rects, owners }
}

fn find_icons(image: &RgbImage) -> Vec<Rect> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let pixels: Vec<&Rgb<u8>> = image.pixels().collect();
    let mut edges = vec![false; pixels.len()];
    for index in 0..pixels.len() {
        let right = index % width + 1 < width && step(pixels[index], pixels[index + 1]) >= EDGE;
        let down =
            index + width < pixels.len() && step(pixels[index], pixels[index + width]) >= EDGE;
        edges[index] = right || down;
    }
    let mut areas = Areas::new(pixels.len());
    for index in (0..pixels.len()).filter(|index| edges[*index]) {
        let (x, y) = (index % width, index / width);
        for dy in 0..=ICON_GAP.min(height - 1 - y) {
            for dx in x.saturating_sub(ICON_GAP)..=(x + ICON_GAP).min(width - 1) {
                let other = (y + dy) * width + dx;
                if edges[other] {
                    areas.join(index, other);
                }
            }
        }
    }
    let is_icon = |rect: &Rect| {
        let size = MIN_ICON..=MAX_ICON;
        size.contains(&rect.width) && size.contains(&rect.height)
    };
    let icons = bounds(&mut areas, width, |index| edges[index]);
    icons.into_iter().map(|(_, area)| area.rect()).filter(is_icon).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::tests_support::line;

    fn fill(image: &mut RgbImage, rect: Rect, color: [u8; 3]) {
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                image.put_pixel(x as u32, y as u32, Rgb(color));
            }
        }
    }

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn finds_boxes_and_icons() {
        let mut image = RgbImage::from_pixel(300, 200, Rgb([30, 30, 30]));
        // A panel with a filled button and an outlined field in it.
        fill(&mut image, rect(10, 10, 140, 100), [45, 45, 45]);
        fill(&mut image, rect(20, 20, 60, 24), [70, 70, 70]);
        fill(&mut image, rect(20, 60, 100, 24), [200, 200, 200]);
        fill(&mut image, rect(21, 61, 98, 22), [45, 45, 45]);
        // A cross.
        for i in 0..20 {
            for x in [220 + i, 239 - i] {
                fill(&mut image, rect(x, 50 + i, 2, 1), [255, 255, 255]);
            }
        }
        let mut label = line("Go", 0);
        label.words[0].rect = rect(40, 26, 20, 12);
        let controls = find_controls(&image, &[label]);
        let summary: Vec<_> = controls.iter().map(|c| (c.kind, c.rect, c.text.as_str())).collect();
        assert_eq!(summary.len(), 3, "{summary:?}");
        assert_eq!(summary[0], (ControlKind::Box, rect(20, 20, 60, 24), "Go"));
        assert_eq!(summary[1].0, ControlKind::Icon);
        assert!(summary[1].1.overlap(rect(220, 50, 21, 20)) > 0.9);
        assert_eq!(summary[2], (ControlKind::Box, rect(21, 61, 98, 22), ""));
    }

    #[test]
    fn empty_images_have_no_controls() {
        let image = RgbImage::from_pixel(100, 100, Rgb([9, 9, 9]));
        assert!(find_controls(&image, &[]).is_empty());
    }
}
