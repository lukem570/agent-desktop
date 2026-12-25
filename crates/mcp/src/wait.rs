//! Waiting for a condition. No function here keeps the desktop locked while it waits.

use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use agent_desktop_vision::{self as vision, Rect, RgbImage};
use anyhow::{Context, Result, bail};
use tokio::time::sleep;

use crate::{
    screen::{describe, read_lines},
    server::{Desktop, describe_window},
    widgets::{Query, Widget},
};

/// Time between two checks.
const INTERVAL: Duration = Duration::from_millis(50);
/// How long an app gets to show the first reaction to input.
const REACTION: Duration = Duration::from_millis(500);
/// How long the screen must stay the same after input, and the limit for this.
const SETTLED: Duration = Duration::from_millis(250);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest size of a thin text cursor. Any change of this size counts as blinking.
const CURSOR: (i32, i32) = (3, 48);
/// Most pixels that can change if something else blinks, such as a block cursor or a
/// focus mark. It must switch between two images to count as blinking.
const MAX_BLINKING_PIXELS: usize = 32 * 64;

pub fn lock(desktop: &Mutex<Desktop>) -> MutexGuard<'_, Desktop> {
    desktop.lock().unwrap_or_else(|error| error.into_inner())
}

/// The result of one check.
enum Check {
    Done(String),
    /// Not yet, with what there is instead.
    NotYet(String),
}

/// Repeats `check` until it is done, an app exits or the time is over.
async fn until(
    desktop: &Mutex<Desktop>,
    timeout: Duration,
    mut check: impl FnMut(&mut Desktop) -> Result<Check>,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let reason = {
            let mut desktop = lock(desktop);
            match check(&mut desktop)? {
                Check::Done(result) => return Ok(result),
                Check::NotYet(reason) => {
                    fail_on_exit(&mut desktop)?;
                    reason
                }
            }
        };
        if Instant::now() >= deadline {
            bail!("timed out after {} s: {reason}", timeout.as_secs_f32());
        }
        sleep(INTERVAL).await;
    }
}

fn fail_on_exit(desktop: &mut Desktop) -> Result<()> {
    match desktop.apps.new_exit()? {
        Some(exit) => bail!("stopped waiting, because an app exited: {exit}"),
        None => Ok(()),
    }
}

/// Waits for a window whose title and app id contain the given texts, or until there is
/// none.
pub async fn for_window(
    desktop: &Mutex<Desktop>,
    title: Option<&str>,
    app_id: Option<&str>,
    gone: bool,
    timeout: Duration,
) -> Result<String> {
    let contains = |text: &str, part: Option<&str>| {
        part.is_none_or(|part| text.to_lowercase().contains(&part.to_lowercase()))
    };
    until(desktop, timeout, |desktop| {
        let windows = desktop.compositor.windows()?;
        let lines = |test: &dyn Fn(&&agent_desktop_compositor::WindowInfo) -> bool| {
            windows.iter().filter(test).map(describe_window).collect::<Vec<_>>().join("\n")
        };
        let found = lines(&|w| contains(&w.title, title) && contains(&w.app_id, app_id));
        if gone {
            return Ok(if found.is_empty() {
                Check::Done("the window is gone".into())
            } else {
                Check::NotYet(format!("still there:\n{found}"))
            });
        }
        Ok(match (found.is_empty(), windows.is_empty()) {
            (false, _) => Check::Done(found),
            (true, true) => Check::NotYet("there are no windows".into()),
            (true, false) => {
                Check::NotYet(format!("no window matches; there are:\n{}", lines(&|_| true)))
            }
        })
    })
    .await
}

/// What to wait for in a widget.
#[derive(Clone, Copy, PartialEq)]
pub enum WidgetState {
    Visible,
    Enabled,
    Gone,
}

/// Waits until a widget has a state.
pub async fn for_widget(
    desktop: &Mutex<Desktop>,
    window: Option<u64>,
    query: &Query,
    state: WidgetState,
    timeout: Duration,
) -> Result<String> {
    until(desktop, timeout, |desktop| {
        // The window or its widgets can still be missing, so an error is no reason to stop.
        let (_, _, tree) = match desktop.widgets(window) {
            Ok(widgets) => widgets,
            Err(error) => return Ok(Check::NotYet(format!("{error:#}"))),
        };
        let matches = tree.matches(query);
        let list = |test: &dyn Fn(&&&Widget) -> bool| {
            matches.iter().filter(test).map(ToString::to_string).collect::<Vec<_>>().join("\n")
        };
        let all = list(&|_| true);
        Ok(match state {
            WidgetState::Gone if all.is_empty() => Check::Done("the widget is gone".into()),
            WidgetState::Gone => Check::NotYet(format!("still there:\n{all}")),
            _ if all.is_empty() => {
                Check::NotYet("no visible widget matches; list_widgets shows what there is".into())
            }
            WidgetState::Visible => Check::Done(all),
            WidgetState::Enabled => match list(&|widget| widget.is_enabled()) {
                enabled if enabled.is_empty() => Check::NotYet(format!("disabled:\n{all}")),
                enabled => Check::Done(enabled),
            },
        })
    })
    .await
}

/// Waits for an app to exit. Returns its status and output.
pub async fn for_exit(desktop: &Mutex<Desktop>, pid: u32, timeout: Duration) -> Result<String> {
    until(desktop, timeout, |desktop| {
        Ok(if desktop.apps.has_exited(pid)? {
            Check::Done(desktop.apps.output(pid)?)
        } else {
            Check::NotYet(format!("the app with pid {pid} is still running"))
        })
    })
    .await
}

/// Waits for text in the image of a window, or until it is gone. Raises the window once.
pub async fn for_text(
    desktop: &Mutex<Desktop>,
    window: Option<u64>,
    text: &str,
    gone: bool,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut raised = false;
    let mut seen: Option<(Rect, RgbImage)> = None;
    let mut reason = String::new();
    loop {
        let (view, language) = {
            let mut desktop = lock(desktop);
            let view = if raised { desktop.look(window) } else { desktop.view(window) };
            if view.is_err() {
                fail_on_exit(&mut desktop)?;
            }
            (view, desktop.ocr_language.clone())
        };
        match view {
            Err(error) => reason = format!("{error:#}"),
            Ok((_, area, screen)) => {
                raised = true;
                let image = vision::crop(&screen, area);
                // Reading takes long, so do it only if something changed.
                if seen.as_ref() != Some(&(area, image.clone())) {
                    seen = Some((area, image));
                    let read = move || read_lines(area, &screen, &language);
                    let lines = tokio::task::spawn_blocking(read)
                        .await
                        .context("text recognition crashed")??;
                    let found = vision::find_text(&lines, text);
                    let list: Vec<_> =
                        found.iter().map(|m| describe("text", &m.text, m.rect, "ocr")).collect();
                    let list = list.join("\n");
                    let is_there = found.iter().any(|found| found.exact);
                    match (is_there, gone) {
                        (true, false) => return Ok(list),
                        // Similar text can be the same text with a reading error.
                        (false, true) if found.is_empty() => return Ok("the text is gone".into()),
                        _ => {}
                    }
                    reason = format!("the text {text:?} was not found");
                    if gone {
                        reason = format!("still there:\n{list}");
                    } else if !found.is_empty() {
                        reason += &format!("; similar text:\n{list}");
                    }
                }
                // After the check, as the text can be in the window of another app.
                fail_on_exit(&mut lock(desktop))?;
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out after {} s: {reason}", timeout.as_secs_f32());
        }
        sleep(INTERVAL).await;
    }
}

pub enum Idle {
    Quiet,
    /// With the app, its status and its output.
    Exited(String),
    /// Still changing at the end of the timeout, in this part of the screen.
    Changing(Rect),
}

/// The changed part of the image, unless only a text cursor blinked.
fn change(old: &RgbImage, new: &RgbImage) -> Option<Rect> {
    vision::changed_area(old, new).filter(|rect| rect.width > CURSOR.0 || rect.height > CURSOR.1)
}

/// Waits until the screen, or a part of it, has not changed for the time `quiet`.
pub async fn for_idle(
    desktop: &Mutex<Desktop>,
    window: Option<u64>,
    region: Option<Rect>,
    quiet: Duration,
    timeout: Duration,
) -> Result<Idle> {
    let deadline = Instant::now() + timeout;
    // The image at the time `since`. Comparing with this one instead of the previous one
    // also finds slow changes, such as those of a progress bar.
    let mut reference: Option<(Rect, RgbImage)> = None;
    // The image before that, if only few pixels differ. Something that blinks switches
    // between the two.
    let mut alternate: Option<RgbImage> = None;
    let mut since = Instant::now();
    let mut changing = None;
    loop {
        {
            let mut desktop = lock(desktop);
            if let Some(exit) = desktop.apps.new_exit()? {
                return Ok(Idle::Exited(exit));
            }
            let area = desktop.part(window, region)?;
            let image = vision::crop(&desktop.image()?, area);
            let change = match &reference {
                Some((old_area, old)) if *old_area == area => {
                    change(old, &image).map(|rect| rect.offset(area.x, area.y))
                }
                Some(_) => Some(area),
                None => None,
            };
            let blinks = alternate.as_ref().is_some_and(|other| {
                other.dimensions() == image.dimensions() && self::change(other, &image).is_none()
            });
            if (change.is_some() && !blinks) || reference.is_none() {
                changing = change;
                since = Instant::now();
                alternate = reference
                    .take()
                    .map(|(_, old)| old)
                    .filter(|old| vision::changed_pixels(old, &image) <= MAX_BLINKING_PIXELS);
                reference = Some((area, image));
            }
        }
        if since.elapsed() >= quiet {
            return Ok(Idle::Quiet);
        }
        if Instant::now() >= deadline {
            return Ok(changing.map_or(Idle::Quiet, Idle::Changing));
        }
        sleep(INTERVAL).await;
    }
}

/// Waits until the apps have reacted to input. `before` is the screen before the input.
/// Returns the new screen and what happened.
pub async fn settle(desktop: &Mutex<Desktop>, before: &RgbImage) -> Result<(RgbImage, String)> {
    let start = Instant::now();
    while start.elapsed() < REACTION && change(before, &lock(desktop).image()?).is_none() {
        sleep(INTERVAL).await;
    }
    let idle = for_idle(desktop, None, None, SETTLED, SETTLE_TIMEOUT).await?;
    let image = lock(desktop).image()?;
    let note = match idle {
        Idle::Exited(exit) => format!("an app exited: {exit}"),
        Idle::Changing(Rect { x, y, width, height }) => format!(
            "the screen was still changing after {} s at x={x} y={y} width={width} height={height}",
            SETTLE_TIMEOUT.as_secs()
        ),
        Idle::Quiet if change(before, &image).is_none() => "the screen did not change".into(),
        Idle::Quiet => "the screen changed".into(),
    };
    Ok((image, note))
}

#[cfg(test)]
mod tests {
    use agent_desktop_vision::Rgb;

    use super::*;

    #[test]
    fn a_blinking_cursor_is_not_a_change() {
        let with_bar = |width: u32| {
            let inside = move |x, y| (10..10 + width).contains(&x) && (20..36).contains(&y);
            RgbImage::from_fn(60, 60, |x, y| Rgb(if inside(x, y) { [255; 3] } else { [0; 3] }))
        };
        assert_eq!(change(&with_bar(0), &with_bar(2)), None);
        let bar = Rect { x: 10, y: 20, width: 8, height: 16 };
        assert_eq!(change(&with_bar(0), &with_bar(8)), Some(bar));
    }
}
