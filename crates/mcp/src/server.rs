//! The MCP tools.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use agent_desktop_compositor::{Button, Compositor, WindowInfo};
use agent_desktop_vision::{Rect, RgbImage};
use anyhow::{Context, bail};
use base64::{Engine, prelude::BASE64_STANDARD as BASE64};
use rmcp::{
    RoleServer, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars::{self, JsonSchema},
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use serde::Deserialize;

use crate::{
    apps::Apps,
    screen::{Mark, encode_png},
    session::Session,
    wait::{self, Idle, WidgetState},
    widgets::{Accessibility, Query, Tree, Widget},
};

const INSTRUCTIONS: &str = "Runs desktop apps on a private, invisible Wayland screen and controls \
them with a virtual mouse and keyboard. Coordinates are screenshot pixels from the top left. Input \
tools return before the app has reacted. Set their screenshot option to wait for the reaction and \
see it. Use the wait_for tools instead of repeated screenshots. Call these tools one at a time, not \
in parallel. For apps without widgets, use click_text, or mark_screen and click_mark.";

/// Longest time for one call. MCP clients can give up after 60 seconds.
const MAX_TIMEOUT: f64 = 50.0;
const SCROLL_TIMEOUT: Duration = Duration::from_secs(2);
const SET_TEXT_TIMEOUT: Duration = Duration::from_millis(500);

pub struct Desktop {
    // Fields drop in order: apps stop first, then their D-Bus session.
    pub apps: Apps,
    pub session: Session,
    pub compositor: Compositor,
    /// From the last call of `mark_screen`.
    pub marks: Vec<Mark>,
    /// Tesseract code of the language on the screen.
    pub ocr_language: String,
}

impl Desktop {
    /// The window with an id, or else the one with keyboard focus, or the topmost one.
    pub fn window(&self, id: Option<u64>) -> anyhow::Result<WindowInfo> {
        let windows = self.compositor.windows()?;
        let window = match id {
            Some(id) => windows.iter().find(|w| w.id == id),
            None => windows.iter().find(|w| w.focused).or(windows.first()),
        };
        window.cloned().context("no such window; list_windows shows what there is")
    }

    pub fn screen_rect(&self) -> Rect {
        let config = self.compositor.config();
        Rect { x: 0, y: 0, width: config.width as i32, height: config.height as i32 }
    }

    /// Reads the visible widgets of a window.
    pub fn widgets(&self, id: Option<u64>) -> anyhow::Result<(Accessibility, WindowInfo, Tree)> {
        self.read_widgets(id, false)
    }

    fn read_widgets(
        &self,
        id: Option<u64>,
        find_hidden: bool,
    ) -> anyhow::Result<(Accessibility, WindowInfo, Tree)> {
        let window = self.window(id)?;
        let accessibility = self.session.accessibility()?;
        let match_pid = self.session.shares_process_ids();
        let tree = accessibility.tree(&window, self.screen_rect(), match_pid, find_hidden)?;
        Ok((accessibility, window, tree))
    }

    /// Finds a widget, and scrolls it into view if needed.
    fn find_widget(
        &self,
        id: Option<u64>,
        query: &Query,
    ) -> anyhow::Result<(Accessibility, WindowInfo, Widget)> {
        let (accessibility, window, tree) = self.widgets(id)?;
        if !tree.matches(query).is_empty() {
            let widget = tree.find(query)?.clone();
            return Ok((accessibility, window, widget));
        }
        let (_, _, all) = self.read_widgets(Some(window.id), true)?;
        // The error for visible widgets tells more if nothing matches at all.
        let Ok(hidden) = all.find_hidden(query) else {
            return Err(tree.find(query).unwrap_err());
        };
        let name = &hidden.widget;
        accessibility.scroll_to(hidden);
        // Scrolling can be animated, so wait until the widget keeps its place.
        let deadline = Instant::now() + SCROLL_TIMEOUT;
        let mut last = None;
        while Instant::now() < deadline {
            let (_, _, tree) = self.widgets(Some(window.id))?;
            let found = tree.widgets.into_iter().find(|widget| widget.is_same(name));
            let rect = found.as_ref().map(|widget| widget.rect);
            if let Some(widget) = found
                && last == rect
            {
                return Ok((accessibility, window, widget));
            }
            last = rect;
            thread::sleep(Duration::from_millis(50));
        }
        bail!("{name} is out of view and could not be scrolled to; use the scroll tool")
    }

    /// Sets the number of a slider or similar widget.
    pub fn set_widget_value(
        &self,
        id: Option<u64>,
        query: &Query,
        value: f64,
    ) -> anyhow::Result<String> {
        let (accessibility, window, widget) = self.find_widget(id, query)?;
        let press_key = |key: &str| {
            self.compositor.focus_window(window.id)?;
            self.compositor.press_key(key)
        };
        let new = accessibility.set_widget_number(&widget, value, press_key)?;
        Ok(format!("{} {:?} now has the value {new}", widget.role, widget.name))
    }

    pub fn list_widgets(&self, id: Option<u64>) -> anyhow::Result<String> {
        let (_, window, tree) = self.widgets(id)?;
        let mut text =
            format!("window id={} title={:?}\n{}", window.id, window.title, tree.describe());
        if tree.is_only_frame(&window) {
            text += "\n(The app draws the content of this window itself, so it has no widgets. Use \
                     mark_screen, read_text and click_text.)";
        }
        Ok(text)
    }

    /// Clicks the middle of a widget with the virtual mouse.
    pub fn click_widget(
        &self,
        id: Option<u64>,
        query: &Query,
        button: Button,
        count: u32,
    ) -> anyhow::Result<String> {
        let (_, window, widget) = self.find_widget(id, query)?;
        if !window.focused {
            self.compositor.focus_window(window.id)?;
        }
        let (x, y) = widget.rect.center();
        self.compositor.click(x, y, button, count)?;
        Ok(format!("clicked {widget}"))
    }

    /// Replaces the text of a text box.
    pub fn set_widget_text(
        &self,
        id: Option<u64>,
        query: &Query,
        text: &str,
    ) -> anyhow::Result<String> {
        let (accessibility, window, widget) = self.find_widget(id, query)?;
        // Some apps accept the call but ignore it, so check the result.
        let is_set = || {
            // An empty rich text box can still contain a line break.
            let current = accessibility.full_text(&widget).unwrap_or_default();
            current == text || current.trim_end_matches('\n') == text
        };
        if accessibility.set_text(&widget, text) {
            let deadline = Instant::now() + SET_TEXT_TIMEOUT;
            while Instant::now() < deadline {
                if is_set() {
                    return Ok(format!("set the text of {} {:?}", widget.role, widget.name));
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        if !window.focused {
            self.compositor.focus_window(window.id)?;
        }
        let (x, y) = widget.rect.center();
        self.compositor.click(x, y, Button::Left, 1)?;
        self.compositor.press_key("ctrl+a")?;
        if text.is_empty() {
            self.compositor.press_key("Delete")?;
        } else {
            self.compositor.type_text(text)?;
        }
        Ok(format!(
            "typed the text into {} {:?}, as the app cannot set it",
            widget.role, widget.name
        ))
    }

    /// Stops everything and deletes the private directories.
    pub fn shut_down(&mut self) {
        self.apps.stop_all();
        self.session.close();
        self.compositor.stop();
    }
}

pub fn describe_window(w: &WindowInfo) -> String {
    format!(
        "id={} title={:?} app_id={:?} x={} y={} width={} height={} focused={}",
        w.id, w.title, w.app_id, w.x, w.y, w.width, w.height, w.focused
    )
}

#[derive(Clone)]
pub struct Server {
    desktop: Arc<Mutex<Desktop>>,
}

#[derive(Deserialize, JsonSchema)]
struct LaunchApp {
    /// Program name or path. It is not run through a shell.
    command: String,
    #[serde(default)]
    args: Vec<String>,
    /// Working directory. Defaults to that of the MCP server.
    cwd: Option<String>,
    /// Extra environment variables. The display, D-Bus and audio variables cannot be changed.
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Deserialize, JsonSchema)]
struct AppPid {
    /// Process id returned by launch_app.
    pid: u32,
}

#[derive(Deserialize, JsonSchema)]
struct WindowId {
    /// Window id from list_windows.
    id: u64,
}

#[derive(Deserialize, JsonSchema)]
struct ResizeWindow {
    /// Window id from list_windows.
    id: u64,
    width: u32,
    height: u32,
}

#[derive(Deserialize, JsonSchema)]
struct Position {
    x: f64,
    y: f64,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

impl From<MouseButton> for Button {
    fn from(button: MouseButton) -> Self {
        match button {
            MouseButton::Left => Button::Left,
            MouseButton::Middle => Button::Middle,
            MouseButton::Right => Button::Right,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct Click {
    x: f64,
    y: f64,
    /// Defaults to left.
    #[serde(default)]
    button: MouseButton,
    /// 1 for a click, 2 for a double click, 3 for a triple click. Defaults to 1.
    #[serde(default = "one")]
    #[schemars(range(min = 1, max = 3))]
    count: u32,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

fn one() -> u32 {
    1
}

#[derive(Deserialize, JsonSchema)]
struct Drag {
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct Scroll {
    x: f64,
    y: f64,
    /// Wheel notches. Positive scrolls down, negative scrolls up.
    #[serde(default)]
    vertical: i32,
    /// Wheel notches. Positive scrolls right, negative scrolls left.
    #[serde(default)]
    horizontal: i32,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct Window {
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct Screenshot {
    /// Show only this window, by id from list_windows.
    window: Option<u64>,
    /// Show only this area, in screen pixels.
    region: Option<Region>,
    /// Enlarge the image 2 to 4 times, to see small details. Defaults to 1.
    #[schemars(range(min = 1, max = 4))]
    scale: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct Region {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Deserialize, JsonSchema)]
struct ClickText {
    /// The text, or a part of it. Case and similar letters such as 0 and O do not matter.
    text: String,
    /// Which one to use if the text occurs several times, from 1.
    index: Option<u32>,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
    /// Defaults to left.
    #[serde(default)]
    button: MouseButton,
    /// 1 for a click, 2 for a double click, 3 for a triple click. Defaults to 1.
    #[serde(default = "one")]
    #[schemars(range(min = 1, max = 3))]
    count: u32,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct ClickMark {
    /// Number from the last mark_screen.
    number: u32,
    /// Defaults to left.
    #[serde(default)]
    button: MouseButton,
    /// 1 for a click, 2 for a double click, 3 for a triple click. Defaults to 1.
    #[serde(default = "one")]
    #[schemars(range(min = 1, max = 3))]
    count: u32,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct FindImage {
    /// Path of a PNG file. The size on the screen can be from half to three times its size.
    path: String,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct TypeText {
    /// Characters on a US keyboard. A newline presses Return, a tab presses Tab.
    text: String,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct PressKey {
    /// A key, or a chord joined with +. Examples: Return, Escape, F5, Left, ctrl+shift+s.
    key: String,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct ClickWidget {
    /// Name of the widget, or a part of it. Case does not matter.
    name: Option<String>,
    /// Role from list_widgets, such as button or menu item.
    role: Option<String>,
    /// Which one to use if several widgets match, from 1.
    index: Option<u32>,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
    /// Defaults to left.
    #[serde(default)]
    button: MouseButton,
    /// 1 for a click, 2 for a double click, 3 for a triple click. Defaults to 1.
    #[serde(default = "one")]
    #[schemars(range(min = 1, max = 3))]
    count: u32,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct SetWidgetText {
    /// The new text. It replaces the old text.
    text: String,
    /// Name of the text box, or a part of it. Not needed if the window has only one.
    name: Option<String>,
    /// Role from list_widgets.
    role: Option<String>,
    /// Which one to use if several text boxes match, from 1.
    index: Option<u32>,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

#[derive(Deserialize, JsonSchema)]
struct WaitForWindow {
    /// Title of the window, or a part of it. Case does not matter.
    title: Option<String>,
    /// App id of the window, or a part of it. Without title and app_id, any window counts.
    app_id: Option<String>,
    /// Wait until it is gone instead.
    #[serde(default)]
    gone: bool,
    /// Up to 50. Defaults to 10.
    #[serde(default = "ten")]
    timeout_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
struct WaitForWidget {
    /// Name of the widget, or a part of it. Case does not matter.
    name: Option<String>,
    /// Role from list_widgets, such as button or menu item.
    role: Option<String>,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
    /// Wait until it is also enabled, so that it can be used.
    #[serde(default)]
    enabled: bool,
    /// Wait until it is gone instead.
    #[serde(default)]
    gone: bool,
    /// Up to 50. Defaults to 10.
    #[serde(default = "ten")]
    timeout_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
struct WaitForText {
    /// The text, or a part of it. Case and similar letters such as 0 and O do not matter.
    text: String,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
    /// Wait until it is gone instead.
    #[serde(default)]
    gone: bool,
    /// Up to 50. Defaults to 10.
    #[serde(default = "ten")]
    timeout_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
struct WaitForExit {
    /// Process id returned by launch_app.
    pid: u32,
    /// Up to 50. Defaults to 10.
    #[serde(default = "ten")]
    timeout_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
struct WaitForIdle {
    /// Watch only this window, by id from list_windows.
    window: Option<u64>,
    /// Watch only this area, in screen pixels. Use it to leave out an animation.
    region: Option<Region>,
    /// How long the screen must stay the same. Defaults to 0.5.
    #[serde(default = "half")]
    quiet_seconds: f64,
    /// Up to 50. Defaults to 10.
    #[serde(default = "ten")]
    timeout_seconds: f64,
}

fn half() -> f64 {
    0.5
}

fn ten() -> f64 {
    10.0
}

fn seconds(name: &str, value: f64) -> Result<Duration, String> {
    if (0.0..=MAX_TIMEOUT).contains(&value) {
        Ok(Duration::from_secs_f64(value))
    } else {
        Err(format!("{name} must be from 0 to {MAX_TIMEOUT}"))
    }
}

/// Runs a wait until the client cancels the call.
async fn cancellable(
    context: RequestContext<RoleServer>,
    wait: impl Future<Output = anyhow::Result<String>>,
) -> ToolResult {
    tokio::select! {
        result = wait => result.map_err(message_of),
        () = context.ct.cancelled() => Err("cancelled".into()),
    }
}

#[derive(Deserialize, JsonSchema)]
struct SetWidgetValue {
    /// The new number, between the min and max that list_widgets shows.
    value: f64,
    /// Name of the widget, or a part of it. Case does not matter.
    name: Option<String>,
    /// Role from list_widgets, such as slider or spin button.
    role: Option<String>,
    /// Which one to use if several widgets match, from 1.
    index: Option<u32>,
    /// Window id from list_windows. Defaults to the window with keyboard focus.
    window: Option<u64>,
    /// Wait until the screen stops changing, for up to 5 seconds, and return a screenshot.
    #[serde(default)]
    screenshot: bool,
}

type ToolResult = Result<String, String>;
type InputResult = Result<CallToolResult, String>;

impl From<Region> for Rect {
    fn from(r: Region) -> Self {
        Rect { x: r.x, y: r.y, width: r.width, height: r.height }
    }
}

fn done(result: anyhow::Result<()>, message: impl Into<String>) -> ToolResult {
    result.map(|()| message.into()).map_err(message_of)
}

fn png_block(image: &RgbImage) -> Result<ContentBlock, String> {
    let png = encode_png(image).map_err(message_of)?;
    Ok(ContentBlock::image(BASE64.encode(png), "image/png"))
}

fn check_count(count: u32) -> Result<(), String> {
    if (1..=3).contains(&count) { Ok(()) } else { Err("count must be 1, 2 or 3".into()) }
}

fn message_of(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[tool_router]
impl Server {
    pub fn new(desktop: Arc<Mutex<Desktop>>) -> Self {
        Self { desktop }
    }

    fn desktop(&self) -> MutexGuard<'_, Desktop> {
        wait::lock(&self.desktop)
    }

    /// Sends input, and then waits and adds a screenshot if asked to.
    async fn input(
        &self,
        screenshot: bool,
        action: impl FnOnce(&Desktop) -> anyhow::Result<String> + Send,
    ) -> InputResult {
        let (before, message) = {
            let desktop = self.desktop();
            let before = screenshot.then(|| desktop.image()).transpose().map_err(message_of)?;
            (before, action(&desktop).map_err(message_of)?)
        };
        let Some(before) = before else {
            return Ok(CallToolResult::success(vec![ContentBlock::text(message)]));
        };
        let (image, note) = wait::settle(&self.desktop, &before)
            .await
            .map_err(|error| format!("{message}, but the screenshot failed: {error:#}"))?;
        let text = ContentBlock::text(format!("{message}\n{note}"));
        Ok(CallToolResult::success(vec![text, png_block(&image)?]))
    }

    #[tool(
        description = "Start an app on the virtual screen. Returns its pid at once, before its window appears."
    )]
    fn launch_app(&self, Parameters(p): Parameters<LaunchApp>) -> ToolResult {
        let Desktop { apps, session, .. } = &mut *self.desktop();
        apps.launch(session, &p.command, &p.args, p.cwd.as_deref(), &p.env)
            .map(|pid| format!("started with pid {pid}"))
            .map_err(message_of)
    }

    #[tool(
        description = "List the apps started with launch_app and whether they are still running."
    )]
    fn list_apps(&self) -> ToolResult {
        self.desktop().apps.list().map_err(message_of)
    }

    #[tool(description = "Read the recent stdout and stderr of an app, and its exit status.")]
    fn app_output(&self, Parameters(p): Parameters<AppPid>) -> ToolResult {
        self.desktop().apps.output(p.pid).map_err(message_of)
    }

    #[tool(description = "Stop an app and its child processes. Its output is discarded.")]
    fn stop_app(&self, Parameters(p): Parameters<AppPid>) -> ToolResult {
        done(self.desktop().apps.stop(p.pid), "stopped")
    }

    #[tool(
        description = "Take a PNG screenshot of the virtual screen, a window or an area. The mouse cursor is not drawn."
    )]
    fn screenshot(&self, Parameters(p): Parameters<Screenshot>) -> Result<CallToolResult, String> {
        let region = p.region.map(Rect::from);
        let result = self.desktop().screenshot(p.window, region, p.scale.unwrap_or(1));
        let (image, note) = result.map_err(message_of)?;
        let mut content = vec![png_block(&image)?];
        content.extend(note.map(ContentBlock::text));
        Ok(CallToolResult::success(content))
    }

    #[tool(
        description = "Number everything in a window that can be clicked: widgets, text, boxes and icons. Returns a screenshot with the numbers, and a list. Works for apps that draw their own controls. Raises the window. Takes 1 to 3 seconds."
    )]
    fn mark_screen(&self, Parameters(p): Parameters<Window>) -> Result<CallToolResult, String> {
        let (image, list) = self.desktop().mark_screen(p.window).map_err(message_of)?;
        Ok(CallToolResult::success(vec![png_block(&image)?, ContentBlock::text(list)]))
    }

    #[tool(description = "Click a number from the last mark_screen.")]
    async fn click_mark(&self, Parameters(p): Parameters<ClickMark>) -> InputResult {
        check_count(p.count)?;
        self.input(p.screenshot, |desktop| desktop.click_mark(p.number, p.button.into(), p.count))
            .await
    }

    #[tool(
        description = "Read all text in a window from its image, with positions. Works for apps that draw their own text. Raises the window. Single letters can be wrong."
    )]
    fn read_text(&self, Parameters(p): Parameters<Window>) -> ToolResult {
        self.desktop().read_text(p.window).map_err(message_of)
    }

    #[tool(
        description = "Find text in the image of a window and click it. Works for apps that draw their own text. Raises the window."
    )]
    async fn click_text(&self, Parameters(p): Parameters<ClickText>) -> InputResult {
        check_count(p.count)?;
        self.input(p.screenshot, |desktop| {
            desktop.click_text(p.window, &p.text, p.index, p.button.into(), p.count)
        })
        .await
    }

    #[tool(
        description = "Find where a window shows a given PNG image, such as an icon file. Returns positions. Raises the window."
    )]
    fn find_image(&self, Parameters(p): Parameters<FindImage>) -> ToolResult {
        self.desktop().find_image(p.window, Path::new(&p.path)).map_err(message_of)
    }

    #[tool(description = "List visible windows, topmost first, with id, title, position and size.")]
    fn list_windows(&self) -> ToolResult {
        let windows = self.desktop().compositor.windows().map_err(message_of)?;
        if windows.is_empty() {
            return Ok("no windows".into());
        }
        let lines: Vec<_> = windows.iter().map(describe_window).collect();
        Ok(lines.join("\n"))
    }

    #[tool(
        description = "Wait until a window is visible, or gone. Returns it like list_windows. Use it after launch_app. Fails early with the output if an app exits."
    )]
    async fn wait_for_window(
        &self,
        Parameters(p): Parameters<WaitForWindow>,
        context: RequestContext<RoleServer>,
    ) -> ToolResult {
        let timeout = seconds("timeout_seconds", p.timeout_seconds)?;
        let wait = wait::for_window(
            &self.desktop,
            p.title.as_deref(),
            p.app_id.as_deref(),
            p.gone,
            timeout,
        );
        cancellable(context, wait).await
    }

    #[tool(
        description = "Wait until a window has a visible widget with a name or role, or until it is enabled or gone. Returns the matching widgets. Fails early with the output if an app exits."
    )]
    async fn wait_for_widget(
        &self,
        Parameters(p): Parameters<WaitForWidget>,
        context: RequestContext<RoleServer>,
    ) -> ToolResult {
        let timeout = seconds("timeout_seconds", p.timeout_seconds)?;
        if p.name.is_none() && p.role.is_none() {
            return Err("give a name or a role".into());
        }
        let query = Query { name: p.name, role: p.role, ..Default::default() };
        let state = match (p.gone, p.enabled) {
            (true, true) => return Err("gone and enabled exclude each other".into()),
            (true, false) => WidgetState::Gone,
            (false, true) => WidgetState::Enabled,
            (false, false) => WidgetState::Visible,
        };
        cancellable(context, wait::for_widget(&self.desktop, p.window, &query, state, timeout))
            .await
    }

    #[tool(
        description = "Wait until text is in the image of a window, or gone from it. Works for apps that draw their own text. Raises the window. Returns the text with its position. Fails early with the output if an app exits."
    )]
    async fn wait_for_text(
        &self,
        Parameters(p): Parameters<WaitForText>,
        context: RequestContext<RoleServer>,
    ) -> ToolResult {
        let timeout = seconds("timeout_seconds", p.timeout_seconds)?;
        cancellable(context, wait::for_text(&self.desktop, p.window, &p.text, p.gone, timeout))
            .await
    }

    #[tool(description = "Wait until an app exits. Returns its exit status and output.")]
    async fn wait_for_exit(
        &self,
        Parameters(p): Parameters<WaitForExit>,
        context: RequestContext<RoleServer>,
    ) -> ToolResult {
        let timeout = seconds("timeout_seconds", p.timeout_seconds)?;
        cancellable(context, wait::for_exit(&self.desktop, p.pid, timeout)).await
    }

    #[tool(
        description = "Wait until the screen, a window or an area stops changing. A blinking text cursor does not count. An app that works without showing it also looks idle. Fails early with the output if an app exits."
    )]
    async fn wait_for_idle(
        &self,
        Parameters(p): Parameters<WaitForIdle>,
        context: RequestContext<RoleServer>,
    ) -> ToolResult {
        let timeout = seconds("timeout_seconds", p.timeout_seconds)?;
        let quiet = seconds("quiet_seconds", p.quiet_seconds)?;
        if quiet > timeout {
            return Err("quiet_seconds must not be more than timeout_seconds".into());
        }
        let region = p.region.map(Rect::from);
        let wait = async {
            match wait::for_idle(&self.desktop, p.window, region, quiet, timeout).await? {
                Idle::Quiet => Ok("the screen stopped changing".into()),
                Idle::Exited(exit) => bail!("stopped waiting, because an app exited: {exit}"),
                Idle::Changing(Rect { x, y, width, height }) => bail!(
                    "timed out after {} s: still changing at x={x} y={y} width={width} \
                     height={height}",
                    p.timeout_seconds
                ),
            }
        };
        cancellable(context, wait).await
    }

    #[tool(description = "Raise a window and give it keyboard focus.")]
    fn focus_window(&self, Parameters(p): Parameters<WindowId>) -> ToolResult {
        done(self.desktop().compositor.focus_window(p.id), "focused")
    }

    #[tool(description = "Ask a window to take a size. The app may choose a different one.")]
    fn resize_window(&self, Parameters(p): Parameters<ResizeWindow>) -> ToolResult {
        done(self.desktop().compositor.resize_window(p.id, p.width, p.height), "resize requested")
    }

    #[tool(
        description = "Ask a window to close, like its close button. The app may show a dialog instead."
    )]
    fn close_window(&self, Parameters(p): Parameters<WindowId>) -> ToolResult {
        done(self.desktop().compositor.close_window(p.id), "close requested")
    }

    #[tool(
        description = "List the visible widgets of a window with role, name, text, state and position. Fails for apps that draw their own controls."
    )]
    fn list_widgets(&self, Parameters(p): Parameters<Window>) -> ToolResult {
        self.desktop().list_widgets(p.window).map_err(message_of)
    }

    #[tool(
        description = "Find a widget by name and role, scroll it into view, and click it with the mouse."
    )]
    async fn click_widget(&self, Parameters(p): Parameters<ClickWidget>) -> InputResult {
        check_count(p.count)?;
        if p.name.is_none() && p.role.is_none() {
            return Err("give a name or a role".into());
        }
        let query = Query { name: p.name, role: p.role, index: p.index, editable: false };
        self.input(p.screenshot, |desktop| {
            desktop.click_widget(p.window, &query, p.button.into(), p.count)
        })
        .await
    }

    #[tool(
        description = "Replace the text of a text box. Any characters are allowed if the app supports it."
    )]
    async fn set_widget_text(&self, Parameters(p): Parameters<SetWidgetText>) -> InputResult {
        let query = Query { name: p.name, role: p.role, index: p.index, editable: true };
        self.input(p.screenshot, |desktop| desktop.set_widget_text(p.window, &query, &p.text)).await
    }

    #[tool(description = "Set the number of a slider, spin button or similar widget.")]
    async fn set_widget_value(&self, Parameters(p): Parameters<SetWidgetValue>) -> InputResult {
        if p.name.is_none() && p.role.is_none() {
            return Err("give a name or a role".into());
        }
        let query = Query { name: p.name, role: p.role, index: p.index, editable: false };
        self.input(p.screenshot, |desktop| desktop.set_widget_value(p.window, &query, p.value))
            .await
    }

    #[tool(description = "Move the mouse without clicking, for example to show a tooltip.")]
    async fn move_mouse(&self, Parameters(p): Parameters<Position>) -> InputResult {
        self.input(p.screenshot, |desktop| {
            desktop.compositor.move_pointer(p.x, p.y)?;
            Ok("moved".into())
        })
        .await
    }

    #[tool(
        description = "Move the mouse and click. Also gives the window under it keyboard focus."
    )]
    async fn click(&self, Parameters(p): Parameters<Click>) -> InputResult {
        check_count(p.count)?;
        self.input(p.screenshot, |desktop| {
            desktop.compositor.click(p.x, p.y, p.button.into(), p.count)?;
            Ok("clicked".into())
        })
        .await
    }

    #[tool(description = "Drag with the left mouse button from one point to another.")]
    async fn drag(&self, Parameters(p): Parameters<Drag>) -> InputResult {
        self.input(p.screenshot, |desktop| {
            desktop.compositor.drag((p.from_x, p.from_y), (p.to_x, p.to_y))?;
            Ok("dragged".into())
        })
        .await
    }

    #[tool(description = "Move the mouse and turn its wheel.")]
    async fn scroll(&self, Parameters(p): Parameters<Scroll>) -> InputResult {
        self.input(p.screenshot, |desktop| {
            desktop.compositor.scroll(p.x, p.y, p.horizontal, p.vertical)?;
            Ok("scrolled".into())
        })
        .await
    }

    #[tool(description = "Type text into the window that has keyboard focus.")]
    async fn type_text(&self, Parameters(p): Parameters<TypeText>) -> InputResult {
        self.input(p.screenshot, |desktop| {
            desktop.compositor.type_text(&p.text)?;
            Ok("typed".into())
        })
        .await
    }

    #[tool(description = "Press and release a key or chord in the window that has keyboard focus.")]
    async fn press_key(&self, Parameters(p): Parameters<PressKey>) -> InputResult {
        self.input(p.screenshot, |desktop| {
            desktop.compositor.press_key(&p.key)?;
            Ok("pressed".into())
        })
        .await
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let desktop = self.desktop();
        let mut instructions = format!("{INSTRUCTIONS} {}", desktop.session.describe());
        if desktop.compositor.uses_gpu() {
            instructions.push_str(" Apps can draw on the GPU.");
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions)
    }
}

#[cfg(test)]
mod tests {
    use agent_desktop_compositor::Config;

    use super::*;
    use crate::session::Options;

    const WIDGETS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/widgets.py");
    /// Draws its own controls.
    const DRAWN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/drawn.py");
    /// Opens late, changes for a while and exits with status 3.
    const SLOW: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/slow.py");
    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(300);

    fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn launch(app: &str, options: Options, env: &[(&str, &str)]) -> (Desktop, u32) {
        launch_with(Config { x11: true, ..Default::default() }, app, options, env)
    }

    fn launch_with(
        config: Config,
        app: &str,
        options: Options,
        env: &[(&str, &str)],
    ) -> (Desktop, u32) {
        let mut session = Session::create(options).unwrap();
        let compositor = Compositor::start_at(config, &session.wayland_socket()).unwrap();
        session.start_bus(compositor.x11_display()).unwrap();
        let mut desktop = Desktop {
            apps: Apps::default(),
            session,
            compositor,
            marks: Vec::new(),
            ocr_language: "eng".into(),
        };
        let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let Desktop { apps, session, .. } = &mut desktop;
        let (program, args) = match app.ends_with(".py") {
            true => ("python3", vec![app.to_owned()]),
            false => (app, vec![]),
        };
        let pid = apps.launch(session, program, &args, None, &env).unwrap();
        (desktop, pid)
    }

    fn start(app: &str, options: Options, env: &[(&str, &str)]) -> (Desktop, u32) {
        let (desktop, pid) = launch(app, options, env);
        let windows = || desktop.compositor.windows().unwrap();
        wait_for("the window", || (!windows().is_empty()).then_some(()));
        (desktop, pid)
    }

    fn name(name: &str) -> Query {
        Query { name: Some(name.into()), ..Default::default() }
    }

    fn check_widgets(options: Options) {
        let (mut desktop, pid) = start(WIDGETS, options, &[]);
        let list = wait_for("the widgets", || desktop.list_widgets(None).ok());
        for expected in ["button \"Save\" x=", "label \"Ready\"", "text box \"\" text=\"\""] {
            assert!(list.contains(expected), "{expected} is missing from:\n{list}");
        }
        let line = |list: &str, name: &str| {
            list.lines().find(|line| line.contains(name)).unwrap_or_default().to_owned()
        };
        assert!(line(&list, "\"Locked\"").ends_with("disabled"), "{list}");
        assert!(!line(&list, "\"Save\"").ends_with("disabled"), "{list}");
        assert!(!list.contains("Hidden") && !list.contains("draws the content"), "{list}");

        let click = |desktop: &Desktop, query: Query| {
            desktop.click_widget(None, &query, Button::Left, 1).unwrap()
        };
        let printed = |desktop: &mut Desktop, text: &str| {
            wait_for(text, || desktop.apps.output(pid).unwrap().contains(text).then_some(()));
        };
        click(&desktop, name("save"));
        printed(&mut desktop, "\nsave\n");
        click(&desktop, name("remember"));
        printed(&mut desktop, "remember True");
        let list = desktop.list_widgets(None).unwrap();
        assert!(line(&list, "\"Remember\"").contains("checked"), "{list}");

        // An item in an open menu.
        click(&desktop, Query { role: Some("combo box".into()), ..Default::default() });
        wait_for("the menu", || desktop.list_widgets(None).unwrap().contains("Two").then_some(()));
        // The menu slides in.
        thread::sleep(Duration::from_millis(500));
        click(&desktop, name("two"));
        printed(&mut desktop, "choice 1");

        let text_box = Query { editable: true, ..Default::default() };
        desktop.set_widget_text(None, &text_box, "Gr\u{fc}\u{df}e").unwrap();
        printed(&mut desktop, "text Gr\u{fc}\u{df}e");
        assert!(desktop.list_widgets(None).unwrap().contains("text=\"Gr\u{fc}\u{df}e\""));
        assert!(desktop.click_widget(None, &name("Hidden"), Button::Left, 1).is_err());
        assert!(desktop.list_widgets(Some(999)).is_err());
    }

    #[test]
    fn widgets_can_be_listed_and_used() {
        check_widgets(Options { temp_settings: true, ..Default::default() });
    }

    #[test]
    fn widgets_work_in_the_sandbox() {
        check_widgets(Options { sandbox: true, ..Default::default() });
    }

    #[test]
    fn apps_without_widgets_get_a_clear_error() {
        let options = Options { temp_settings: true, ..Default::default() };
        let (desktop, _) = start(WIDGETS, options, &[("GTK_A11Y", "none")]);
        let error = desktop.list_widgets(None).unwrap_err().to_string();
        assert!(error.contains("no widget tree") && error.contains("mark_screen"), "{error}");
    }

    fn start_drawn(env: &[(&str, &str)]) -> (Desktop, u32) {
        let options = Options { temp_settings: true, ..Default::default() };
        let (desktop, pid) = start(DRAWN, options, env);
        wait_for("the drawing", || desktop.read_text(None).ok()?.contains("Score").then_some(()));
        (desktop, pid)
    }

    /// Runs an app that draws with the given GTK renderer, and uses it by its image.
    fn check_gpu(options: Options, renderer: &str) {
        let config = Config { x11: true, gpu: true, ..Default::default() };
        let env = [("GSK_RENDERER", renderer), ("GTK_A11Y", "none")];
        let (mut desktop, pid) = launch_with(config, DRAWN, options, &env);
        if !desktop.compositor.uses_gpu() {
            eprintln!("skipped: this computer has no usable GPU");
            return;
        }
        wait_for("the drawing", || desktop.read_text(None).ok()?.contains("Score").then_some(()));
        assert!(desktop.window(None).unwrap().gpu_buffer);
        desktop.click_text(None, "start game", None, Button::Left, 1).unwrap();
        wait_for_output(&mut desktop, pid, "clicked start");
    }

    #[test]
    fn opengl_apps_draw_on_the_gpu() {
        check_gpu(Options::default(), "gl");
    }

    #[test]
    fn vulkan_apps_draw_on_the_gpu() {
        check_gpu(Options::default(), "vulkan");
    }

    #[test]
    fn sandboxed_apps_draw_on_the_gpu_if_allowed() {
        check_gpu(Options { sandbox: true, allow_gpu: true, ..Default::default() }, "gl");
    }

    fn wait_for_output(desktop: &mut Desktop, pid: u32, text: &str) {
        wait_for(text, || desktop.apps.output(pid).unwrap().contains(text).then_some(()));
    }

    #[test]
    fn drawn_text_can_be_read_and_clicked() {
        let (mut desktop, pid) = start_drawn(&[("GTK_A11Y", "none")]);
        let text = desktop.read_text(None).unwrap();
        for expected in ["Start Game", "Options", "Score: 250"] {
            assert!(text.contains(expected), "{expected} is missing from:\n{text}");
        }
        desktop.click_text(None, "start game", None, Button::Left, 1).unwrap();
        wait_for_output(&mut desktop, pid, "clicked start");

        // "Buy" is on two buttons.
        let error = desktop.click_text(None, "Buy", None, Button::Left, 1).unwrap_err();
        assert!(error.to_string().contains("2 times"), "{error}");
        desktop.click_text(None, "Buy", Some(2), Button::Left, 1).unwrap();
        wait_for_output(&mut desktop, pid, "clicked buy-2");
        assert!(desktop.click_text(None, "Multiplayer", None, Button::Left, 1).is_err());
    }

    #[test]
    fn drawn_controls_can_be_marked_and_clicked() {
        let (mut desktop, pid) = start_drawn(&[("GTK_A11Y", "none")]);
        assert!(desktop.click_mark(1, Button::Left, 1).is_err());
        let (image, list) = desktop.mark_screen(None).unwrap();
        let screen = desktop.screen_rect();
        assert_eq!((image.width() as i32, image.height() as i32), (screen.width, screen.height));
        let options = list.lines().find(|line| line.contains("box \"Options\""));
        assert!(options.is_some_and(|line| line.ends_with("source=image")), "{list}");

        // The close button shows a cross without text.
        let window = desktop.window(None).unwrap();
        let cross = Rect { x: window.x + 360, y: window.y + 10, width: 30, height: 30 };
        let index = desktop.marks.iter().position(|mark| mark.rect.overlap(cross) > 0.8);
        let number = index.unwrap_or_else(|| panic!("no mark on the cross:\n{list}")) as u32 + 1;
        desktop.click_mark(number, Button::Left, 1).unwrap();
        wait_for_output(&mut desktop, pid, "clicked close");
        assert!(desktop.click_mark(0, Button::Left, 1).is_err());
        assert!(desktop.click_mark(999, Button::Left, 1).is_err());

        // The app now shows another page, so the mark is out of date.
        wait_for("the other page", || {
            desktop.read_text(None).unwrap().contains("Goodbye").then_some(())
        });
        let error = desktop.click_mark(number, Button::Left, 1).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
    }

    #[test]
    fn drawn_images_can_be_found_and_enlarged() {
        let (desktop, _) = start_drawn(&[("GTK_A11Y", "none")]);
        let window = desktop.window(None).unwrap();
        let region = Rect { x: window.x + 360, y: window.y + 10, width: 30, height: 30 };
        let (image, note) = desktop.screenshot(None, Some(region), 1).unwrap();
        assert_eq!(image.dimensions(), (30, 30));
        assert!(note.unwrap().contains(&format!("x={} y={} ", region.x, region.y)));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), encode_png(&image).unwrap()).unwrap();
        let found = desktop.find_image(None, file.path()).unwrap();
        assert_eq!(found.lines().count(), 1, "{found}");
        assert!(found.contains(&format!("x={} y={} ", region.x, region.y)), "{found}");

        let (image, _) = desktop.screenshot(Some(window.id), None, 2).unwrap();
        assert_eq!(image.dimensions(), (window.width as u32 * 2, window.height as u32 * 2));
        assert!(desktop.screenshot(None, None, 5).is_err());
    }

    #[test]
    fn windows_with_only_a_frame_are_detected() {
        let (desktop, _) = start_drawn(&[("DECORATED", "1")]);
        let list = desktop.list_widgets(None).unwrap();
        assert!(list.contains("Close") && list.contains("draws the content"), "{list}");
    }

    fn launch_slow(env: &[(&str, &str)]) -> (Server, u32) {
        let options = Options { temp_settings: true, ..Default::default() };
        let (desktop, pid) = launch(SLOW, options, env);
        (Server::new(Arc::new(Mutex::new(desktop))), pid)
    }

    fn text_of(result: &CallToolResult) -> String {
        result.content.iter().filter_map(|c| c.as_text()).map(|t| t.text.as_str()).collect()
    }

    #[tokio::test]
    async fn waits_for_window_widget_text_and_exit() {
        let (server, pid) = launch_slow(&[]);
        let desktop = &server.desktop;
        assert!(server.desktop().compositor.windows().unwrap().is_empty());
        let window =
            wait::for_window(desktop, Some("slow"), Some("agent_desktop"), false, LONG).await;
        assert!(window.unwrap().contains("title=\"Slow\""));
        let error = wait::for_window(desktop, Some("Other"), None, false, SHORT).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains("timed out") && error.contains("title=\"Slow\""), "{error}");

        let widget = wait::for_widget(desktop, None, &name("finished"), WidgetState::Visible, LONG)
            .await
            .unwrap();
        assert!(widget.contains("label \"Finished 250 files\""), "{widget}");
        let error = wait::for_widget(desktop, None, &name("Other"), WidgetState::Visible, SHORT)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no visible widget"), "{error}");
        let error = wait::for_exit(desktop, pid, SHORT).await.unwrap_err();
        assert!(error.to_string().contains("still running"), "{error}");

        server.desktop().click_widget(None, &name("Quit"), Button::Left, 1).unwrap();
        let exit = wait::for_exit(desktop, pid, LONG).await.unwrap();
        assert!(exit.contains("exit status: 3") && exit.contains("bye"), "{exit}");
        // The exit is known now, so it does not end other waits early.
        let error = wait::for_window(desktop, None, None, false, SHORT).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(wait::for_exit(desktop, 1, SHORT).await.is_err());
    }

    #[tokio::test]
    async fn waits_for_drawn_text() {
        let (server, _) = launch_slow(&[("GTK_A11Y", "none")]);
        let text = wait::for_text(&server.desktop, None, "Finished", false, LONG).await.unwrap();
        assert!(text.contains("source=ocr"), "{text}");
        // Another number is not a reading error.
        let wait = wait::for_text(&server.desktop, None, "Finished 260 files", false, SHORT);
        let error = wait.await.unwrap_err();
        assert!(error.to_string().contains("not found"), "{error}");
    }

    #[tokio::test]
    async fn waits_until_the_screen_is_idle() {
        let (server, _) = launch_slow(&[]);
        let desktop = &server.desktop;
        wait::for_window(desktop, None, None, false, LONG).await.unwrap();
        let idle = wait::for_idle(desktop, None, None, SHORT, LONG).await.unwrap();
        assert!(matches!(idle, Idle::Quiet));
        let list = server.desktop().list_widgets(None).unwrap();
        assert!(list.contains("Finished"), "{list}");
    }

    #[tokio::test]
    async fn a_focused_text_box_is_idle() {
        let options = Options { temp_settings: true, ..Default::default() };
        let (desktop, _) = start(WIDGETS, options, &[]);
        let server = Server::new(Arc::new(Mutex::new(desktop)));
        wait::for_widget(&server.desktop, None, &name("Save"), WidgetState::Visible, LONG)
            .await
            .unwrap();
        let text_box = Query { editable: true, ..Default::default() };
        server.desktop().click_widget(None, &text_box, Button::Left, 1).unwrap();
        // Longer than the cursor takes to blink.
        let quiet = Duration::from_millis(1500);
        let idle = wait::for_idle(&server.desktop, None, None, quiet, LONG / 4).await.unwrap();
        assert!(matches!(idle, Idle::Quiet));
    }

    #[tokio::test]
    async fn endless_changes_are_reported_with_their_place() {
        let (server, _) = launch_slow(&[("FOREVER", "1")]);
        let desktop = &server.desktop;
        wait::for_widget(desktop, None, &name("Loading |"), WidgetState::Visible, LONG)
            .await
            .unwrap();
        let timeout = Duration::from_secs(1);
        let idle = wait::for_idle(desktop, None, None, SHORT, timeout).await.unwrap();
        let Idle::Changing(rect) = idle else { panic!("the screen counts as idle") };
        let window = server.desktop().window(None).unwrap();
        assert!(rect.x >= window.x && rect.width < window.width, "{rect:?} {window:?}");
        // The rest of the screen is idle.
        let region = Some(Rect { x: 0, y: 0, width: 50, height: 50 });
        let idle = wait::for_idle(desktop, None, region, SHORT, timeout).await.unwrap();
        assert!(matches!(idle, Idle::Quiet));
    }

    #[tokio::test]
    async fn waits_end_early_when_an_app_exits() {
        let (server, _) = launch_slow(&[("CRASH", "1")]);
        let start = Instant::now();
        let error = wait::for_window(&server.desktop, None, None, false, LONG).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains("exit status: 1") && error.contains("no window today"), "{error}");
        assert!(start.elapsed() < LONG / 2);

        // A program that starts the real app and exits does not end the wait.
        let script = "(sleep 1; echo done) & exit 0".to_owned();
        let launch = |script: String| {
            let Desktop { apps, session, .. } = &mut *server.desktop();
            apps.launch(session, "sh", &["-c".into(), script], None, &HashMap::new()).unwrap()
        };
        launch(script);
        let error = wait::for_window(&server.desktop, None, None, false, SHORT).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        let error = wait::for_window(&server.desktop, None, None, false, LONG).await.unwrap_err();
        assert!(error.to_string().contains("done"), "{error}");
    }

    #[tokio::test]
    async fn input_can_return_a_screenshot() {
        let (server, _) = launch_slow(&[]);
        wait::for_widget(&server.desktop, None, &name("Finished"), WidgetState::Visible, LONG)
            .await
            .unwrap();
        let images = |result: &CallToolResult| {
            result.content.iter().filter(|content| content.as_image().is_some()).count()
        };
        let press = |key: &'static str| {
            move |desktop: &Desktop| {
                desktop.compositor.press_key(key)?;
                Ok("pressed".to_owned())
            }
        };
        let result = server.input(false, press("shift")).await.unwrap();
        assert_eq!((text_of(&result).as_str(), images(&result)), ("pressed", 0));
        let corner = |desktop: &Desktop| {
            desktop.compositor.move_pointer(1.0, 1.0)?;
            Ok("moved".to_owned())
        };
        server.input(true, corner).await.unwrap();
        let result = server.input(true, corner).await.unwrap();
        assert!(text_of(&result).contains("did not change"), "{}", text_of(&result));
        assert_eq!(images(&result), 1);

        let quit = |desktop: &Desktop| desktop.click_widget(None, &name("Quit"), Button::Left, 1);
        let result = server.input(true, quit).await.unwrap();
        let text = text_of(&result);
        assert!(text.contains("clicked button") && images(&result) == 1, "{text}");
        assert!(text.contains("exit status: 3") || text.contains("changed"), "{text}");
    }

    /// Runs an app that prints "volume 65" and "clicked Row 30".
    fn check_controls(app: &str) {
        let path = format!("{}/tests/controls_{app}.py", env!("CARGO_MANIFEST_DIR"));
        let options = Options { temp_settings: true, ..Default::default() };
        let (mut desktop, pid) = start(&path, options, &[]);
        let list = wait_for("the widgets", || {
            let list = desktop.list_widgets(None).ok()?;
            (list.contains("Row 1\"") && list.contains("Volume")).then_some(list)
        });
        let slider = "slider \"Volume\" value=20 min=0 max=100";
        assert!(list.contains(slider), "{list}");
        assert!(!list.contains("button \"Row 30\""), "{list}");
        // All listed widgets are inside the window.
        let window = desktop.window(None).unwrap();
        let bottom = window.y + window.height;
        for widget in desktop.widgets(None).unwrap().2.widgets {
            assert!(widget.rect.bottom() <= bottom, "{widget} is below {bottom}");
        }

        desktop.set_widget_value(None, &name("Volume"), 65.0).unwrap();
        wait_for_output(&mut desktop, pid, "volume 65");
        assert!(desktop.set_widget_value(None, &name("Volume"), 101.0).is_err());
        assert!(desktop.set_widget_value(None, &name("Row 1"), 1.0).is_err());

        for row in ["Row 30", "Row 39", "Row 0", "Row 17"] {
            desktop.click_widget(None, &name(row), Button::Left, 1).unwrap();
            wait_for_output(&mut desktop, pid, &format!("clicked {row}\n"));
        }
        assert!(desktop.click_widget(None, &name("Row 40"), Button::Left, 1).is_err());
    }

    #[test]
    fn gtk_controls_can_be_scrolled_to_and_set() {
        check_controls("gtk");
    }

    #[test]
    fn qt_controls_can_be_scrolled_to_and_set() {
        check_controls("qt");
    }

    #[test]
    fn chromium_controls_can_be_scrolled_to_and_set() {
        check_controls("chromium");
    }

    #[tokio::test]
    async fn waits_until_things_are_gone_or_enabled() {
        let (server, pid) = launch_slow(&[]);
        let desktop = &server.desktop;
        wait::for_window(desktop, None, None, false, LONG).await.unwrap();
        let loading = name("Loading");
        let error =
            wait::for_widget(desktop, None, &loading, WidgetState::Gone, Duration::ZERO).await;
        assert!(error.unwrap_err().to_string().contains("still there"));
        let open = name("Open");
        wait::for_widget(desktop, None, &open, WidgetState::Visible, LONG).await.unwrap();
        let error = wait::for_widget(desktop, None, &open, WidgetState::Enabled, Duration::ZERO);
        assert!(error.await.unwrap_err().to_string().contains("disabled"));
        let found = wait::for_widget(desktop, None, &open, WidgetState::Enabled, LONG).await;
        assert!(!found.unwrap().contains("disabled"));
        wait::for_widget(desktop, None, &loading, WidgetState::Gone, LONG).await.unwrap();
        wait::for_text(desktop, None, "Loading", true, LONG).await.unwrap();
        let error = wait::for_text(desktop, None, "Finished", true, SHORT).await.unwrap_err();
        assert!(error.to_string().contains("still there"), "{error}");

        // A window that closes because its app ends is gone, not an error.
        server.desktop().click_widget(None, &name("Quit"), Button::Left, 1).unwrap();
        wait::for_window(desktop, Some("Slow"), None, true, LONG).await.unwrap();
        wait::for_exit(desktop, pid, LONG).await.unwrap();
    }

    #[tokio::test]
    async fn a_blinking_block_cursor_is_idle() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/blinking.py");
        let (desktop, _) = start(path, Options { temp_settings: true, ..Default::default() }, &[]);
        let server = Server::new(Arc::new(Mutex::new(desktop)));
        // Longer than it takes to blink several times.
        let quiet = Duration::from_millis(1500);
        let idle = wait::for_idle(&server.desktop, None, None, quiet, LONG / 2).await.unwrap();
        assert!(matches!(idle, Idle::Quiet));
    }

    /// Builds the app in `crates/accesskit-app` and returns its path.
    fn accesskit_app() -> String {
        let output = std::process::Command::new(env!("CARGO"))
            .args(["build", "--package", "accesskit-app", "--message-format", "json"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let messages = String::from_utf8(output.stdout).unwrap();
        let path = messages.lines().find_map(|line| {
            let path = line.split_once("\"executable\":\"")?.1;
            path.split_once('"').map(|(path, _)| path.to_owned())
        });
        path.expect("cargo did not report the program")
    }

    #[test]
    fn accesskit_apps_have_widgets() {
        let options = Options { temp_settings: true, ..Default::default() };
        let (mut desktop, pid) = start(&accesskit_app(), options, &[]);
        let list = wait_for("the widgets", || desktop.list_widgets(None).ok());
        assert!(list.contains("button \"Launch\" x="), "{list}");
        assert!(list.contains("slider \"Volume\" value=20 min=0 max=100"), "{list}");
        desktop.click_widget(None, &name("Launch"), Button::Left, 1).unwrap();
        wait_for_output(&mut desktop, pid, "clicked Launch");
        desktop.set_widget_value(None, &name("Volume"), 65.0).unwrap();
        wait_for_output(&mut desktop, pid, "volume 65");
    }

    /// The test app is built with Tk, which has no Wayland support.
    fn check_x11(options: Options) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/x11.py");
        let (mut desktop, pid) = start(path, options, &[]);
        let window = desktop.window(None).unwrap();
        assert_eq!((window.title.as_str(), window.focused), ("X11 app", true), "{window:?}");
        assert!(window.pid.is_some());
        let (left, top) = (window.x as f64, window.y as f64);

        // The entry has the focus. Coordinates are those of the app.
        wait_for_output(&mut desktop, pid, "ready\n");
        desktop.compositor.type_text("Hello, X11!").unwrap();
        wait_for_output(&mut desktop, pid, "text Hello, X11!\n");
        desktop.compositor.click(left + 50.0, top + 75.0, Button::Left, 1).unwrap();
        wait_for_output(&mut desktop, pid, "clicked 50 75\n");
        desktop.compositor.scroll(left + 50.0, top + 75.0, 0, 1).unwrap();
        wait_for_output(&mut desktop, pid, "scrolled\n");

        // A menu belongs to its window, and is where the app put it.
        desktop.compositor.click(left + 50.0, top + 75.0, Button::Right, 1).unwrap();
        let menu = wait_for("the menu", || desktop.window(None).ok()?.popups.first().copied());
        assert!((menu.x - window.x - 50).abs() < 5 && (menu.y - window.y - 75).abs() < 5);
        assert_eq!(desktop.compositor.windows().unwrap().len(), 1);
        desktop
            .compositor
            .click(menu.x as f64 + 20.0, menu.y as f64 + 12.0, Button::Left, 1)
            .unwrap();
        wait_for_output(&mut desktop, pid, "chose Copy\n");
        wait_for("the menu to close", || {
            desktop.window(None).unwrap().popups.is_empty().then_some(())
        });

        desktop.compositor.resize_window(window.id, 400, 300).unwrap();
        wait_for_output(&mut desktop, pid, "size 400 300\n");
        wait_for("the new size", || {
            let window = desktop.window(None).unwrap();
            ((window.width, window.height) == (400, 300)).then_some(())
        });
        desktop.compositor.close_window(window.id).unwrap();
        wait_for("the window to close", || {
            desktop.compositor.windows().unwrap().is_empty().then_some(())
        });
    }

    #[test]
    fn x11_apps_work() {
        check_x11(Options::default());
    }

    #[test]
    fn x11_apps_work_in_the_sandbox() {
        check_x11(Options { sandbox: true, ..Default::default() });
    }

    #[test]
    fn the_clipboard_works_between_x11_and_wayland() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/x11.py");
        let (mut desktop, pid) = start(path, Options::default(), &[]);
        let x11 = desktop.window(None).unwrap();
        let (left, top) = (x11.x as f64, x11.y as f64);
        wait_for_output(&mut desktop, pid, "ready\n");
        desktop.compositor.click(left + 50.0, top + 75.0, Button::Right, 1).unwrap();
        let menu = wait_for("the menu", || desktop.window(None).ok()?.popups.first().copied());
        desktop
            .compositor
            .click(menu.x as f64 + 20.0, menu.y as f64 + 12.0, Button::Left, 1)
            .unwrap();
        wait_for_output(&mut desktop, pid, "chose Copy\n");

        // From X11 to the text box of a Wayland app, and back with other text.
        let Desktop { apps, session, .. } = &mut desktop;
        apps.launch(session, "python3", &[WIDGETS.into()], None, &Default::default()).unwrap();
        let wayland = wait_for("the Wayland app", || {
            let windows = desktop.compositor.windows().unwrap();
            windows.into_iter().find(|window| window.id != x11.id && window.focused)
        });
        let query = Query { role: Some("text box".into()), ..Default::default() };
        wait_for("the text box", || {
            desktop.click_widget(Some(wayland.id), &query, Button::Left, 1).ok()
        });
        desktop.compositor.press_key("ctrl+a").unwrap();
        desktop.compositor.press_key("ctrl+v").unwrap();
        wait_for("the text", || {
            desktop.list_widgets(Some(wayland.id)).ok()?.contains("from X11").then_some(())
        });
        desktop.compositor.type_text(" and Wayland").unwrap();
        desktop.compositor.press_key("ctrl+a").unwrap();
        desktop.compositor.press_key("ctrl+c").unwrap();
        // Only the focused app may set the clipboard, so let it handle the keys.
        thread::sleep(Duration::from_millis(500));
        desktop.compositor.focus_window(x11.id).unwrap();
        for count in 1..=3 {
            desktop.compositor.press_key("F5").unwrap();
            wait_for_output(&mut desktop, pid, &"pasted from X11 and Wayland\n".repeat(count));
        }
    }

    #[test]
    fn widgets_of_x11_apps_can_be_clicked() {
        let options = Options { temp_settings: true, ..Default::default() };
        let env = [("GDK_BACKEND", "x11"), ("QT_QPA_PLATFORM", "xcb")];
        let path = format!("{}/tests/controls_qt.py", env!("CARGO_MANIFEST_DIR"));
        let (mut desktop, pid) = start(&path, options, &env);
        for row in ["Row 30", "Row 0"] {
            wait_for("the click", || desktop.click_widget(None, &name(row), Button::Left, 1).ok());
            wait_for_output(&mut desktop, pid, &format!("clicked {row}\n"));
        }
    }

    #[test]
    fn the_x_server_starts_again_after_a_crash() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/x11.py");
        let (mut desktop, _) = start(path, Options::default(), &[]);
        let display = desktop.compositor.x11_display().unwrap();
        // A server that stops at once would not be started again.
        thread::sleep(Duration::from_millis(2100));
        let pattern = format!("^Xwayland :{display} ");
        let killed = std::process::Command::new("pkill").args(["-f", &pattern]).status().unwrap();
        assert!(killed.success());
        wait_for("the window to disappear", || {
            desktop.compositor.windows().unwrap().is_empty().then_some(())
        });
        // Apps that start before the server is back fail.
        wait_for("a new window", || {
            let Desktop { apps, session, compositor, .. } = &mut desktop;
            apps.launch(session, "python3", &[path.into()], None, &Default::default()).unwrap();
            thread::sleep(Duration::from_secs(1));
            (!compositor.windows().unwrap().is_empty()).then_some(())
        });
    }

    fn check_dragging(backend: &str) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dragging.py");
        let options = Options { temp_settings: true, ..Default::default() };
        let (mut desktop, pid) = start(path, options, &[("GDK_BACKEND", backend)]);
        let widget = |name: &str| {
            wait_for("the label", || {
                let query = Query { name: Some(name.into()), ..Default::default() };
                Some(desktop.widgets(None).ok()?.2.find(&query).ok()?.rect.center())
            })
        };
        let (from, to) = (widget("From"), widget("To"));
        // An app that is busy can miss the first one.
        wait_for("the drop", || {
            desktop.compositor.drag(from, to).unwrap();
            thread::sleep(Duration::from_millis(200));
            desktop.apps.output(pid).unwrap().contains("dropped some text\n").then_some(())
        });
    }

    #[test]
    fn dragging_works_with_wayland() {
        check_dragging("wayland");
    }

    #[test]
    fn dragging_works_with_x11() {
        check_dragging("x11");
    }
}
