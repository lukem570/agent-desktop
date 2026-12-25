//! Text recognition with the `tesseract` program.

use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use image::{GrayImage, Luma, RgbImage, imageops};

use crate::{Rect, controls::find_boxes, correct::correct};

/// Tesseract expects letters of about 30 pixels. User interfaces have about 10.
const SCALE: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Results below this confidence, in percent, are mostly icons read as letters.
const MIN_CONFIDENCE: f32 = 30.0;
/// Side of the square in which the most common brightness counts as background.
const BACKGROUND: usize = 25;

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub rect: Rect,
    /// More exact than the height of `rect`.
    pub(crate) height: f32,
    /// In percent.
    pub(crate) confidence: f32,
}

/// Words next to each other, without a wide gap.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub words: Vec<Word>,
}

impl Line {
    pub fn text(&self) -> String {
        self.words.iter().map(|word| word.text.as_str()).collect::<Vec<_>>().join(" ")
    }

    pub fn rect(&self) -> Rect {
        let rects = self.words.iter().map(|word| word.rect);
        rects.reduce(Rect::union).unwrap_or_default()
    }

    fn confidence(&self) -> f32 {
        let letters = |word: &Word| word.text.chars().count() as f32;
        let total: f32 = self.words.iter().map(letters).sum();
        self.words.iter().map(|word| word.confidence * letters(word)).sum::<f32>() / total.max(1.0)
    }
}

/// Finds text, from top to bottom. `language` is a Tesseract language such as `eng`.
///
/// This reads the image twice, prepared in two ways. One works better for small text
/// and mixed colors, and the other for large text. The more certain result wins.
pub fn read_text(image: &RgbImage, language: &str) -> Result<Vec<Line>> {
    let ((flat_image, flat), plain) = thread::scope(|scope| {
        let flat = scope.spawn(|| {
            let image = flatten(image);
            let lines = recognize(&image, language);
            (image, lines)
        });
        let plain = recognize(&dark_on_light(image), language);
        flat.join().map(|flat| (flat, plain)).map_err(|_| anyhow!("text recognition crashed"))
    })?;
    let mut lines = plain?;
    lines.extend(flat?);
    let mut lines = merge(lines);
    correct(&mut lines, &flat_image);
    Ok(lines)
}

fn merge(mut lines: Vec<Line>) -> Vec<Line> {
    lines.sort_by(|a, b| b.confidence().total_cmp(&a.confidence()));
    let mut kept: Vec<Line> = Vec::new();
    for line in lines {
        let rect = line.rect();
        let is_new = kept.iter().all(|other| {
            let common = other.rect().intersection(rect);
            let height = other.rect().height.min(rect.height);
            common.is_none_or(|common| (common.height as f32) < 0.4 * height as f32)
        });
        // Dots alone are mostly parts of icons.
        let is_dots = line.text().chars().all(|c| ".,'`· ".contains(c));
        if line.confidence() >= MIN_CONFIDENCE && is_new && !is_dots {
            kept.push(line);
        }
    }
    kept.sort_by_key(|line| (line.rect().y, line.rect().x));
    kept
}

/// Grayscale, inverted if the image is mostly dark.
fn dark_on_light(image: &RgbImage) -> GrayImage {
    let mut gray = imageops::grayscale(image);
    let sum: u64 = gray.pixels().map(|pixel| pixel.0[0] as u64).sum();
    if sum < 128 * gray.pixels().len() as u64 {
        imageops::invert(&mut gray);
    }
    gray
}

/// Draws the difference from the local background as dark on white. All text becomes
/// dark on light, whatever the colors of the text and of the button around it are.
fn flatten(image: &RgbImage) -> GrayImage {
    let boxes = find_boxes(image);
    let channels: Vec<_> = thread::scope(|scope| {
        let threads: Vec<_> = (0..3).map(|c| scope.spawn(move || difference(image, c))).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let largest = |index: usize| channels.iter().map(|channel| channel[index]).max().unwrap();
    let mut result: Vec<u8> = (0..boxes.owners.len()).map(largest).collect();

    // Near the corners of a box, most of the square around a pixel is outside of it. The
    // corners would look like marks. So compare with the color of the box as well.
    for (rect, number) in boxes.rects.iter().zip(1..) {
        let pixels =
            || (rect.y..rect.bottom()).flat_map(|y| (rect.x..rect.right()).map(move |x| (x, y)));
        let index = |x: i32, y: i32| y as usize * image.width() as usize + x as usize;
        let mut sums = [0u64; 3];
        let mut count = 0;
        for (x, y) in pixels().filter(|(x, y)| boxes.owners[index(*x, *y)] == number) {
            let color = image.get_pixel(x as u32, y as u32).0;
            sums.iter_mut().zip(color).for_each(|(sum, value)| *sum += value as u64);
            count += 1;
        }
        let color = sums.map(|sum| (sum / count) as u8);
        for (x, y) in pixels() {
            let owner = boxes.owners[index(x, y)];
            let value = image.get_pixel(x as u32, y as u32).0;
            let difference = match owner == number {
                true => 0,
                false => value.iter().zip(color).map(|(a, b)| a.abs_diff(b)).max().unwrap(),
            };
            let result = &mut result[index(x, y)];
            *result = difference.min(*result);
        }
    }
    GrayImage::from_fn(image.width(), image.height(), |x, y| {
        let difference = result[(y * image.width() + x) as usize] as u32;
        Luma([255 - (difference * 27 / 20).min(255) as u8])
    })
}

/// The difference of each pixel from the median of the square around it.
fn difference(image: &RgbImage, channel: usize) -> Vec<u8> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let half = BACKGROUND / 2;
    let values: Vec<u8> = image.pixels().map(|pixel| pixel.0[channel]).collect();
    // Coordinates outside the image repeat its edge.
    let value = |x: isize, y: isize| {
        let x = x.clamp(0, width as isize - 1) as usize;
        values[y.clamp(0, height as isize - 1) as usize * width + x]
    };
    let mut result = Vec::with_capacity(values.len());
    let middle = BACKGROUND * BACKGROUND / 2;
    for y in 0..height as isize {
        // The histogram moves along the row. `below` counts values under `median`.
        let mut histogram = [0usize; 256];
        let (mut median, mut below) = (0usize, 0usize);
        let rows = y - half as isize..=y + half as isize;
        for x in -(half as isize)..=half as isize {
            rows.clone().for_each(|row| histogram[value(x, row) as usize] += 1);
        }
        for x in 0..width as isize {
            if x > 0 {
                for row in rows.clone() {
                    let old = value(x - 1 - half as isize, row) as usize;
                    let new = value(x + half as isize, row) as usize;
                    histogram[old] -= 1;
                    below -= (old < median) as usize;
                    histogram[new] += 1;
                    below += (new < median) as usize;
                }
            }
            while below > middle {
                median -= 1;
                below -= histogram[median];
            }
            while below + histogram[median] <= middle {
                below += histogram[median];
                median += 1;
            }
            result.push(value(x, y).abs_diff(median as u8));
        }
    }
    result
}

fn recognize(image: &GrayImage, language: &str) -> Result<Vec<Line>> {
    let (width, height) = (image.width() * SCALE, image.height() * SCALE);
    let image = imageops::resize(image, width, height, imageops::FilterType::Lanczos3);
    let mut child = Command::new("tesseract")
        .args(["stdin", "stdout", "-l", language, "--dpi", "288", "--psm", "3", "tsv"])
        // More threads make Tesseract slower on small images.
        .env("OMP_THREAD_LIMIT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not start tesseract; reading text from the screen needs it")?;

    let mut stdin = child.stdin.take().unwrap();
    let mut input = format!("P5\n{width} {height}\n255\n").into_bytes();
    input.extend(image.as_raw());
    // An error here means that Tesseract stopped early. Its status tells why.
    let writer = thread::spawn(move || drop(stdin.write_all(&input)));
    let read = |mut source: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = source.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let output = read(Box::new(child.stdout.take().unwrap()));
    let errors = read(Box::new(child.stderr.take().unwrap()));

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!("tesseract took longer than {} s", TIMEOUT.as_secs()));
        }
        thread::sleep(Duration::from_millis(5));
    };
    let _ = writer.join();
    let (output, errors) = (output.join().unwrap_or_default(), errors.join().unwrap_or_default());
    ensure!(status.success(), "tesseract failed: {}", errors.trim());
    Ok(parse(&output))
}

/// Parses Tesseract's table. Its columns are level, page, block, paragraph, line, word,
/// left, top, width, height, confidence and text.
fn parse(table: &str) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    let mut last_line = Vec::new();
    for row in table.lines().skip(1) {
        let columns: Vec<&str> = row.split('\t').collect();
        let [_, page, block, paragraph, line, _, numbers @ .., confidence, text] = &columns[..]
        else {
            continue;
        };
        let numbers: Vec<i32> = numbers.iter().filter_map(|number| number.parse().ok()).collect();
        let (&[x, y, width, height], Ok(confidence)) = (&numbers[..], confidence.parse()) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let scale = SCALE as i32;
        let rect = Rect {
            x: x / scale,
            y: y / scale,
            width: (width / scale).max(1),
            height: (height / scale).max(1),
        };
        let height = height as f32 / scale as f32;
        let word = Word { text: text.trim().to_owned(), rect, height, confidence };
        let this_line = vec![*page, *block, *paragraph, *line];
        match lines.last_mut() {
            // Tesseract joins words across a row. A wide gap separates two labels.
            Some(line) if this_line == last_line && !is_gap(line, &word) => line.words.push(word),
            _ => lines.push(Line { words: vec![word] }),
        }
        last_line = this_line;
    }
    lines
}

fn is_gap(line: &Line, next: &Word) -> bool {
    let last = line.words.last().unwrap().rect;
    (next.rect.x - last.right()) as f32 > 1.5 * last.height.max(next.rect.height) as f32
}

#[cfg(test)]
mod tests {
    use image::Rgb;

    use super::*;

    #[test]
    fn table_is_parsed_and_split_at_gaps() {
        let table = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\t\
                     height\tconf\ttext\n\
                     4\t1\t1\t1\t1\t0\t30\t30\t600\t30\t-1\t\n\
                     5\t1\t1\t1\t1\t1\t30\t30\t60\t30\t96.5\tSave\n\
                     5\t1\t1\t1\t1\t2\t99\t30\t60\t30\t90\tAs...\n\
                     5\t1\t1\t1\t1\t3\t600\t30\t60\t30\t90\tQuit\n";
        let lines = parse(table);
        let texts: Vec<_> = lines.iter().map(Line::text).collect();
        assert_eq!(texts, ["Save As...", "Quit"]);
        assert_eq!(lines[0].rect(), Rect { x: 10, y: 10, width: 43, height: 10 });
    }

    #[test]
    fn corners_of_boxes_are_not_marks() {
        let image = RgbImage::from_fn(200, 100, |x, y| {
            let inside = (40..140).contains(&x) && (30..60).contains(&y);
            Rgb(if inside { [40, 100, 190] } else { [20, 22, 30] })
        });
        assert!(flatten(&image).pixels().all(|pixel| pixel.0 == [255]));
    }

    #[test]
    fn flattening_removes_backgrounds_of_any_color() {
        // A light mark on a blue area, and a dark mark on a white one.
        let image = RgbImage::from_fn(80, 40, |x, y| {
            let mark = (18..22).contains(&(x % 40)) && (10..30).contains(&y);
            Rgb(match (x < 40, mark) {
                (true, false) => [40, 110, 220],
                (true, true) => [255, 255, 255],
                (false, false) => [250, 250, 250],
                (false, true) => [10, 10, 10],
            })
        });
        let flat = flatten(&image);
        for x in [5, 75] {
            assert_eq!(flat.get_pixel(x, 20).0, [255], "background at {x}");
        }
        for x in [20, 60] {
            assert!(flat.get_pixel(x, 20).0[0] < 50, "mark at {x}");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// A line in which each letter and space is 10 pixels wide.
    pub fn line(text: &str, y: i32) -> Line {
        let mut x = 0;
        let words = text.split(' ').map(|text| {
            let width = text.chars().count() as i32 * 10;
            let rect = Rect { x, y, width, height: 12 };
            x += width + 10;
            Word { text: text.into(), rect, height: 12.0, confidence: 90.0 }
        });
        Line { words: words.collect() }
    }
}
