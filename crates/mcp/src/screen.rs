//! Finding and clicking what is on the screen by its image.

use std::{io::Cursor, path::Path, thread, time::Duration};

use agent_desktop_compositor::{Button, WindowInfo};
use agent_desktop_vision::{self as vision, Control, ControlKind, Line, Rect, RgbImage};
use anyhow::{Context, Result, bail, ensure};

use crate::server::Desktop;

const MAX_MARKS: usize = 200;
/// How long an app gets to redraw after its window was raised.
const RAISE_DELAY: Duration = Duration::from_millis(100);

/// Something that can be clicked.
pub struct Mark {
    role: String,
    name: String,
    /// Where the information comes from: `accessibility`, `ocr` or `image`.
    source: &'static str,
    pub rect: Rect,
    /// What the screen showed at `rect`.
    image: RgbImage,
}

impl Mark {
    fn describe(&self) -> String {
        describe(&self.role, &self.name, self.rect, self.source)
    }
}

/// The same format as in the list of widgets, with the source added.
pub fn describe(role: &str, name: &str, rect: Rect, source: &str) -> String {
    let Rect { x, y, width, height } = rect;
    format!("{role} {name:?} x={x} y={y} width={width} height={height} source={source}")
}

pub fn encode_png(image: &RgbImage) -> Result<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png)?;
    Ok(bytes.into_inner())
}

/// Reads the text in a part of the screen, with screen positions.
pub fn read_lines(area: Rect, screen: &RgbImage, language: &str) -> Result<Vec<Line>> {
    let mut lines = vision::read_text(&vision::crop(screen, area), language)?;
    for word in lines.iter_mut().flat_map(|line| &mut line.words) {
        word.rect = word.rect.offset(area.x, area.y);
    }
    Ok(lines)
}

impl Desktop {
    pub fn image(&self) -> Result<RgbImage> {
        let shot = self.compositor.screenshot()?;
        RgbImage::from_raw(shot.width, shot.height, shot.rgb).context("invalid screenshot")
    }

    /// Raises a window if needed. Returns it, the area of it and its menus, and the image
    /// of the whole screen.
    pub fn view(&self, id: Option<u64>) -> Result<(WindowInfo, Rect, RgbImage)> {
        let window = self.window(id)?;
        if !window.focused {
            self.compositor.focus_window(window.id)?;
            thread::sleep(RAISE_DELAY);
            return self.look(Some(window.id));
        }
        self.look(id)
    }

    /// Like `view`, but does not raise the window.
    pub fn look(&self, id: Option<u64>) -> Result<(WindowInfo, Rect, RgbImage)> {
        let window = self.window(id)?;
        let area = self.area(&window)?;
        Ok((window, area, self.image()?))
    }

    fn area(&self, window: &WindowInfo) -> Result<Rect> {
        let frame = Rect { x: window.x, y: window.y, width: window.width, height: window.height };
        let popups =
            window.popups.iter().map(|p| Rect { x: p.x, y: p.y, width: p.width, height: p.height });
        let area = popups.fold(frame, Rect::union).intersection(self.screen_rect());
        area.context("the window is not on the screen")
    }

    /// The area of a window, a region or both, or else the screen.
    pub fn part(&self, window: Option<u64>, region: Option<Rect>) -> Result<Rect> {
        let mut area = self.screen_rect();
        if let Some(id) = window {
            area = self.area(&self.window(Some(id))?)?;
        }
        if let Some(region) = region {
            ensure!(region.width > 0 && region.height > 0, "the region is empty");
            area = area.intersection(region).context("the region is outside the image")?;
        }
        Ok(area)
    }

    /// An image of the screen, or a part of it, and how to convert its positions.
    pub fn screenshot(
        &self,
        window: Option<u64>,
        region: Option<Rect>,
        scale: u32,
    ) -> Result<(RgbImage, Option<String>)> {
        ensure!((1..=4).contains(&scale), "scale must be from 1 to 4");
        let area = self.part(window, region)?;
        let image = self.image()?;
        if area == self.screen_rect() && scale == 1 {
            return Ok((image, None));
        }
        let mut image = vision::crop(&image, area);
        if scale > 1 {
            image = vision::enlarge(&image, scale);
        }
        let Rect { x, y, width, height } = area;
        let note = format!(
            "This image shows the area x={x} y={y} width={width} height={height}, enlarged \
             {scale} times. For input tools, divide a position in it by {scale} and add ({x}, {y})."
        );
        Ok((image, Some(note)))
    }

    fn lines(&self, area: Rect, screen: &RgbImage) -> Result<Vec<Line>> {
        read_lines(area, screen, &self.ocr_language)
    }

    pub fn read_text(&self, window: Option<u64>) -> Result<String> {
        let (window, area, screen) = self.view(window)?;
        let lines = self.lines(area, &screen)?;
        let header = format!("window id={} title={:?}", window.id, window.title);
        if lines.is_empty() {
            return Ok(format!("{header}\nno text found"));
        }
        let lines = lines.iter().map(|line| describe("text", &line.text(), line.rect(), "ocr"));
        Ok(format!("{header}\n{}", lines.collect::<Vec<_>>().join("\n")))
    }

    pub fn click_text(
        &self,
        window: Option<u64>,
        text: &str,
        index: Option<u32>,
        button: Button,
        count: u32,
    ) -> Result<String> {
        let (_, area, screen) = self.view(window)?;
        let matches = vision::find_text(&self.lines(area, &screen)?, text);
        let list = |matches: &[vision::TextMatch]| {
            let lines = matches.iter().enumerate();
            let lines = lines
                .map(|(i, m)| format!("{}: {}", i + 1, describe("text", &m.text, m.rect, "ocr")));
            lines.collect::<Vec<_>>().join("\n")
        };
        let found = match (matches.as_slice(), index) {
            ([], _) => bail!("the text {text:?} was not found; read_text shows what there is"),
            ([found], None) => found,
            (_, None) => {
                bail!("the text occurs {} times; add an index:\n{}", matches.len(), list(&matches))
            }
            (_, Some(index)) => (index as usize)
                .checked_sub(1)
                .and_then(|index| matches.get(index))
                .with_context(|| format!("index must be from 1 to {}", matches.len()))?,
        };
        let (x, y) = found.rect.center();
        self.compositor.click(x, y, button, count)?;
        Ok(format!("clicked {}", describe("text", &found.text, found.rect, "ocr")))
    }

    /// Finds everything that can be clicked, and draws numbers on it.
    pub fn mark_screen(&mut self, window: Option<u64>) -> Result<(RgbImage, String)> {
        let (window, area, mut screen) = self.view(window)?;
        let lines = self.lines(area, &screen)?;
        let image = vision::crop(&screen, area);
        let local: Vec<Line> = lines
            .iter()
            .cloned()
            .map(|mut line| {
                line.words.iter_mut().for_each(|w| w.rect = w.rect.offset(-area.x, -area.y));
                line
            })
            .collect();
        let mut controls = vision::find_controls(&image, &local);
        controls.iter_mut().for_each(|c| c.rect = c.rect.offset(area.x, area.y));

        let mut found: Vec<(String, String, &'static str, Rect)> = Vec::new();
        // The app's own description is the best source. Many apps here have none.
        if let Ok((_, _, tree)) = self.widgets(Some(window.id)) {
            for widget in tree.widgets.iter().filter(|widget| widget.is_control()) {
                let (role, name) = (widget.role.clone(), widget.name.clone());
                found.push((role, name, "accessibility", widget.rect));
            }
        }
        add_controls(&mut found, controls);
        add_text(&mut found, &lines);
        found.sort_by_key(|(.., rect)| (rect.y, rect.x));

        let count = found.len();
        found.truncate(MAX_MARKS);
        self.marks = found
            .into_iter()
            .map(|(role, name, source, rect)| Mark {
                role,
                name,
                source,
                rect,
                image: vision::crop(&screen, rect),
            })
            .collect();
        let rects: Vec<Rect> = self.marks.iter().map(|mark| mark.rect).collect();
        vision::draw_marks(&mut screen, &rects);

        let mut list = vec![format!("window id={} title={:?}", window.id, window.title)];
        let marks = self.marks.iter().enumerate();
        list.extend(marks.map(|(i, mark)| format!("{}: {}", i + 1, mark.describe())));
        if count == 0 {
            list.push("nothing found".into());
        } else if count > MAX_MARKS {
            list.push(format!("({} more were left out)", count - MAX_MARKS));
        }
        Ok((screen, list.join("\n")))
    }

    pub fn click_mark(&self, number: u32, button: Button, count: u32) -> Result<String> {
        ensure!(!self.marks.is_empty(), "there are no marks; call mark_screen first");
        let mark = (number as usize).checked_sub(1).and_then(|index| self.marks.get(index));
        let mark =
            mark.with_context(|| format!("number must be from 1 to {}", self.marks.len()))?;
        let now = vision::crop(&self.image()?, mark.rect);
        ensure!(
            is_similar(&now, &mark.image),
            "the screen has changed at mark {number}; call mark_screen again"
        );
        let (x, y) = mark.rect.center();
        self.compositor.click(x, y, button, count)?;
        Ok(format!("clicked {number}: {}", mark.describe()))
    }

    pub fn find_image(&self, window: Option<u64>, path: &Path) -> Result<String> {
        let (_, area, screen) = self.view(window)?;
        let found = vision::find_image(&vision::crop(&screen, area), &vision::open_png(path)?)?;
        ensure!(
            !found.is_empty(),
            "the image was not found; it must have the same size and colors as on the screen"
        );
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let found = found.iter().map(|rect| rect.offset(area.x, area.y));
        let lines: Vec<_> = found.map(|rect| describe("image", &name, rect, "image")).collect();
        Ok(lines.join("\n"))
    }
}

type Found = (String, String, &'static str, Rect);

fn add_controls(found: &mut Vec<Found>, controls: Vec<Control>) {
    let known: Vec<Rect> = found.iter().map(|(.., rect)| *rect).collect();
    for control in controls {
        if known.iter().any(|rect| rect.overlap(control.rect) > 0.5) {
            continue;
        }
        let role = match control.kind {
            ControlKind::Box => "box",
            ControlKind::Icon => "icon",
        };
        found.push((role.into(), control.text, "image", control.rect));
    }
}

/// Adds text that is not part of something already found.
fn add_text(found: &mut Vec<Found>, lines: &[Line]) {
    let known: Vec<Rect> = found.iter().map(|(.., rect)| *rect).collect();
    for line in lines {
        let rect = line.rect();
        if !known.iter().any(|known| known.contains_center_of(rect)) {
            found.push(("text".into(), line.text(), "ocr", rect));
        }
    }
}

/// Allows for a new highlight or a cursor, but not for different content.
fn is_similar(a: &RgbImage, b: &RgbImage) -> bool {
    let differs = |(a, b): &(&vision::Rgb<u8>, &vision::Rgb<u8>)| {
        a.0.iter().zip(b.0).any(|(a, b)| a.abs_diff(b) > 40)
    };
    let changed = a.pixels().zip(b.pixels()).filter(differs).count();
    a.dimensions() == b.dimensions() && changed * 4 <= a.pixels().len()
}
