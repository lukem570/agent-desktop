//! Reading and changing the widgets of apps through AT-SPI, the Linux accessibility
//! interface.

use std::{
    fmt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use agent_desktop_compositor::{PopupInfo, WindowInfo};
use agent_desktop_vision::Rect;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Serialize, de::DeserializeOwned};
use zbus::{
    blocking::{Connection, connection::Builder},
    zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type},
};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// Roles of widgets that show a number.
const NUMBER_ROLES: [&str; 5] = ["slider", "spin button", "progress bar", "level bar", "dial"];

/// How long an app may take to answer one call, and all calls for one tree.
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
const TREE_TIMEOUT: Duration = Duration::from_secs(8);
/// Most arrow key presses to set a number.
const MAX_KEY_PRESSES: f64 = 500.0;
const SET_NUMBER_TIMEOUT: Duration = Duration::from_millis(500);
/// How long an app gets to react to a key, also on a busy computer.
const KEY_TIMEOUT: Duration = Duration::from_secs(2);
/// Time for an app to move its content after the scroll bar moved.
const SCROLL_DELAY: Duration = Duration::from_millis(60);
const MAX_SCROLL_STEPS: u32 = 10;
const MAX_OBJECTS: usize = 5000;
const MAX_DEPTH: usize = 100;
/// How far, in pixels, a widget can reach out of its parent without being cut off.
const MAX_OVERHANG: i32 = 4;
/// Largest error, in pixels, that is corrected in the position of a menu.
const MAX_POPUP_ERROR: i32 = 50;
/// Largest usual height of a title bar.
const TITLE_BAR: i32 = 60;
const MAX_HIDDEN_NAMES: usize = 20;
const MAX_VALUE: usize = 200;

/// Coordinate types of `GetExtents`.
const SCREEN: u32 = 0;
const WINDOW: u32 = 1;
/// Argument of `ScrollTo` for any position in which the widget is visible.
const ANYWHERE: u32 = 6;

/// Bits of `GetState`, from `atspi-constants.h`.
mod state {
    pub const CHECKED: u32 = 4;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const EXPANDED: u32 = 10;
    pub const FOCUSABLE: u32 = 11;
    pub const FOCUSED: u32 = 12;
    pub const PRESSED: u32 = 20;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const VISIBLE: u32 = 30;
}

/// An object on the accessibility bus.
#[derive(Clone, Debug, PartialEq)]
struct Object {
    app: String,
    path: OwnedObjectPath,
}

#[derive(Clone, Debug)]
pub struct Widget {
    object: Object,
    depth: usize,
    pub role: String,
    pub name: String,
    /// The text in a text box.
    value: Option<String>,
    number: Option<Number>,
    states: u64,
    /// The visible part of the widget. For hidden widgets, where it would be if nothing
    /// covered it.
    pub rect: Rect,
}

/// The number that a slider or similar widget shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Number {
    pub current: f64,
    pub min: f64,
    pub max: f64,
}

/// A widget that is scrolled out of view.
#[derive(Clone, Debug)]
pub struct Hidden {
    pub widget: Widget,
    area: Option<ScrollArea>,
}

/// A widget that shows a part of its larger content.
#[derive(Clone, Debug)]
struct ScrollArea {
    object: Object,
    parent: Object,
}

impl Widget {
    fn has(&self, state: u32) -> bool {
        self.states >> state & 1 == 1
    }

    pub fn is_same(&self, other: &Widget) -> bool {
        self.object == other.object
    }

    /// Whether a user can operate this widget, as opposed to only see it.
    pub fn is_control(&self) -> bool {
        const PARTS: [&str; 9] =
            ["button", "item", "tab", "check", "radio", "text box", "link", "slider", "switch"];
        const CONTAINERS: [&str; 4] = ["tab list", "tab panel", "table", "page tab list"];
        !CONTAINERS.contains(&self.role.as_str())
            && PARTS.iter().any(|part| self.role.contains(part) || self.role == "combo box")
    }

    pub fn editable(&self) -> bool {
        self.has(state::EDITABLE)
    }

    pub fn is_enabled(&self) -> bool {
        self.has(state::ENABLED) || self.has(state::SENSITIVE)
    }
}

impl fmt::Display for Widget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {:?}", self.role, self.name)?;
        if let Some(value) = &self.value {
            write!(f, " text={value:?}")?;
        }
        if let Some(Number { current, min, max }) = self.number {
            write!(f, " value={current} min={min} max={max}")?;
        }
        let Rect { x, y, width, height } = self.rect;
        write!(f, " x={x} y={y} width={width} height={height}")?;
        for (state, name) in [
            (state::FOCUSED, "focused"),
            (state::CHECKED, "checked"),
            (state::PRESSED, "pressed"),
            (state::SELECTED, "selected"),
            (state::EXPANDED, "expanded"),
        ] {
            if self.has(state) {
                write!(f, " {name}")?;
            }
        }
        if !self.is_enabled() {
            write!(f, " disabled")?;
        }
        Ok(())
    }
}

/// The visible widgets of one window, parents before children.
pub struct Tree {
    pub widgets: Vec<Widget>,
    /// Widgets that are scrolled out of view.
    pub hidden: Vec<Hidden>,
    /// False if the tree was too large or the app too slow to read it all.
    pub complete: bool,
}

impl Tree {
    /// Whether the widgets are only the title bar and frame of the window, which means
    /// that the app draws the content itself.
    pub fn is_only_frame(&self, window: &WindowInfo) -> bool {
        let area = window.width as i64 * window.height as i64;
        window.height > 2 * TITLE_BAR
            && self.widgets.iter().all(|widget| {
                widget.rect.bottom() <= window.y + TITLE_BAR
                    || (!widget.is_control() && widget.rect.area() * 10 >= area * 8)
            })
    }

    pub fn describe(&self) -> String {
        let mut lines: Vec<_> =
            self.widgets.iter().map(|w| format!("{}{w}", "  ".repeat(w.depth))).collect();
        if !self.hidden.is_empty() {
            let names = self.hidden.iter().map(|hidden| &hidden.widget.name);
            let mut names: Vec<_> = names.filter(|name| !name.is_empty()).collect();
            names.dedup();
            let more = if names.len() > MAX_HIDDEN_NAMES { ", …" } else { "" };
            names.truncate(MAX_HIDDEN_NAMES);
            lines.push(format!(
                "({} more out of view; click_widget scrolls to them: {names:?}{more})",
                self.hidden.len()
            ));
        }
        if !self.complete {
            lines.push("(incomplete: the tree is too large or the app answers slowly)".into());
        }
        lines.join("\n")
    }

    /// All widgets that match, without regard to `index`. Prefers a name that is equal
    /// to `name` over names that contain it, without regard to case.
    pub fn matches(&self, query: &Query) -> Vec<&Widget> {
        matches(self.widgets.iter(), query)
    }

    /// Finds one widget that is out of view.
    pub fn find_hidden(&self, query: &Query) -> Result<&Hidden> {
        let found = matches(self.hidden.iter().map(|hidden| &hidden.widget), query);
        let widget = pick(&found, query)?;
        let hidden = self.hidden.iter().find(|hidden| std::ptr::eq(&hidden.widget, widget));
        Ok(hidden.unwrap())
    }

    /// Finds one widget. `index` picks from several matches, from 1.
    pub fn find(&self, query: &Query) -> Result<&Widget> {
        pick(&self.matches(query), query)
    }
}

fn matches<'a>(widgets: impl Iterator<Item = &'a Widget>, query: &Query) -> Vec<&'a Widget> {
    let role = query.role.as_deref().map(|role| common_role(role, false));
    let candidates: Vec<_> = widgets
        .filter(|w| role.as_ref().is_none_or(|role| w.role.eq_ignore_ascii_case(role)))
        .filter(|w| !query.editable || w.editable())
        .collect();
    match query.name.as_deref().map(str::to_lowercase) {
        None => candidates,
        Some(name) => {
            let named = |test: &dyn Fn(&str) -> bool| -> Vec<_> {
                candidates.iter().copied().filter(|w| test(&w.name.to_lowercase())).collect()
            };
            let exact = named(&|n| n == name);
            if exact.is_empty() { named(&|n| n.contains(&name)) } else { exact }
        }
    }
}

fn pick<'a>(matches: &[&'a Widget], query: &Query) -> Result<&'a Widget> {
    match (matches, query.index) {
        ([], _) => bail!("no visible widget matches; list_widgets shows what there is"),
        ([widget], None) => Ok(widget),
        (_, Some(index)) => (index as usize)
            .checked_sub(1)
            .and_then(|index| matches.get(index).copied())
            .with_context(|| format!("index must be from 1 to {}", matches.len())),
        (_, None) => {
            let shown = matches.iter().take(10).enumerate();
            let list: Vec<_> = shown.map(|(i, w)| format!("{}: {w}", i + 1)).collect();
            let count = matches.len();
            bail!("{count} widgets match; add a role or an index:\n{}", list.join("\n"))
        }
    }
}

#[derive(Default)]
pub struct Query {
    pub name: Option<String>,
    pub role: Option<String>,
    pub index: Option<u32>,
    pub editable: bool,
}

/// Names of the AT-SPI role numbers, from `atspi_role_get_name`.
#[rustfmt::skip]
const ROLES: [&str; 131] = [
    "invalid", "accelerator label", "alert", "animation", "arrow",
    "calendar", "canvas", "check box", "check menu item", "color chooser",
    "column header", "combo box", "date editor", "desktop icon", "desktop frame",
    "dial", "dialog", "directory pane", "drawing area", "file chooser",
    "filler", "focus traversable", "font chooser", "frame", "glass pane",
    "html container", "icon", "image", "internal frame", "label",
    "layered pane", "list", "list item", "menu", "menu bar",
    "menu item", "option pane", "page tab", "page tab list", "panel",
    "password text", "popup menu", "progress bar", "button", "radio button",
    "radio menu item", "root pane", "row header", "scroll bar", "scroll pane",
    "separator", "slider", "spin button", "split pane", "status bar",
    "table", "table cell", "table column header", "table row header", "tearoff menu item",
    "terminal", "text", "toggle button", "tool bar", "tool tip",
    "tree", "tree table", "unknown", "viewport", "window",
    "extended", "header", "footer", "paragraph", "ruler",
    "application", "autocomplete", "editbar", "embedded", "entry",
    "chart", "caption", "document frame", "heading", "page",
    "section", "redundant object", "form", "link", "input method window",
    "table row", "tree item", "document spreadsheet", "document presentation", "document text",
    "document web", "document email", "comment", "list box", "grouping",
    "image map", "notification", "info bar", "level bar", "title bar",
    "block quote", "audio", "video", "definition", "article",
    "landmark", "log", "marquee", "math", "rating",
    "timer", "static", "math fraction", "math root", "subscript",
    "superscript", "description list", "description term", "description value", "footnote",
    "content deletion", "content insertion", "mark", "suggestion", "push button menu",
    "switch",
];

/// Toolkits use different names for the same role. This gives them one name.
fn common_role(role: &str, editable: bool) -> String {
    match role {
        "push button" => "button",
        "entry" => "text box",
        "text" if editable => "text box",
        "page tab" => "tab",
        "spin box" => "spin button",
        "radio menu item" | "check menu item" => "menu item",
        _ => role,
    }
    .to_owned()
}

fn connect(address: &str) -> zbus::Result<Connection> {
    Builder::address(address)?.method_timeout(CALL_TIMEOUT).build()
}

fn connect_to_session(socket: &Path) -> Result<Connection> {
    connect(&format!("unix:path={}", socket.display()))
        .context("could not connect to the D-Bus session")
}

/// Tells apps in the session that something reads their widgets. Apps with AccessKit,
/// such as those made with egui, publish nothing before this.
pub fn announce(session_bus: &Path) -> Result<()> {
    let session = connect_to_session(session_bus)?;
    let value = zbus::zvariant::Value::from(true);
    session.call_method(
        Some("org.a11y.Bus"),
        "/org/a11y/bus",
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &("org.a11y.Status", "IsEnabled", value),
    )?;
    Ok(())
}

/// A connection to the accessibility bus of a session.
pub struct Accessibility {
    bus: Connection,
}

impl Accessibility {
    pub fn connect(session_bus: &Path) -> Result<Self> {
        let session = connect_to_session(session_bus)?;
        let address: String = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .and_then(|reply| reply.body().deserialize())
            .context("the accessibility bus did not start")?;
        Ok(Self { bus: connect(&address).context("could not connect to the accessibility bus")? })
    }

    fn call<T, B>(&self, object: &Object, interface: &str, method: &str, body: &B) -> Result<T>
    where
        T: DeserializeOwned + Type,
        B: Serialize + DynamicType,
    {
        let path = object.path.as_ref();
        let reply =
            self.bus.call_method(Some(object.app.as_str()), path, Some(interface), method, body)?;
        Ok(reply.body().deserialize()?)
    }

    fn children(&self, object: &Object) -> Result<Vec<Object>> {
        let children: Vec<(String, OwnedObjectPath)> =
            self.call(object, ACCESSIBLE, "GetChildren", &())?;
        Ok(children.into_iter().map(|(app, path)| Object { app, path }).collect())
    }

    fn name(&self, object: &Object) -> Result<String> {
        Ok(self.property(object, ACCESSIBLE, "Name")?.try_into()?)
    }

    fn property(&self, object: &Object, interface: &str, name: &str) -> Result<OwnedValue> {
        self.call(object, PROPERTIES, "Get", &(interface, name))
    }

    fn number(&self, object: &Object) -> Result<Number> {
        let get = |name| -> Result<f64> { Ok(self.property(object, VALUE, name)?.try_into()?) };
        Ok(Number {
            current: get("CurrentValue")?,
            min: get("MinimumValue")?,
            max: get("MaximumValue")?,
        })
    }

    fn set_number(&self, object: &Object, value: f64) -> Result<()> {
        let value = zbus::zvariant::Value::from(value);
        self.call(object, PROPERTIES, "Set", &(VALUE, "CurrentValue", value))
    }

    /// Changes the number of a slider or similar widget. Returns the new number, which
    /// can differ if the widget has fixed steps. Uses `press_key` with the arrow keys if
    /// the app ignores the request, as Chromium 102 does in Qt.
    pub fn set_widget_number(
        &self,
        widget: &Widget,
        value: f64,
        press_key: impl Fn(&str) -> Result<()>,
    ) -> Result<f64> {
        let old = widget.number.context("this widget has no number that can be set")?;
        ensure!(
            (old.min..=old.max).contains(&value),
            "the value must be from {} to {}",
            old.min,
            old.max
        );
        self.set_number(&widget.object, value).context("the app does not allow this")?;
        let object = &widget.object;
        if value == old.current {
            return Ok(value);
        }
        if let Some(new) =
            self.wait_for_number(object, SET_NUMBER_TIMEOUT, |new| new != old.current)?
        {
            return Ok(new);
        }

        const IGNORED: &str = "the widget did not take the value";
        let key = if value > old.current { "Right" } else { "Left" };
        // The first press shows the size of a step. An app that is still busy with the
        // focus can miss it, so try twice.
        let mut first = None;
        for _ in 0..2 {
            let is_focused = self.call::<bool, _>(object, COMPONENT, "GrabFocus", &());
            ensure!(is_focused.unwrap_or(false), IGNORED);
            press_key(key)?;
            first = self.wait_for_number(object, KEY_TIMEOUT, |new| new != old.current)?;
            if first.is_some() {
                break;
            }
        }
        let first = first.context(IGNORED)?;
        let step = first - old.current;
        let presses = ((value - first) / step).round().max(0.0);
        ensure!(
            step.signum() == (value - old.current).signum() && presses <= MAX_KEY_PRESSES,
            "the widget ignores the value, and the arrow keys change it to {first}"
        );
        for _ in 0..presses as u32 {
            press_key(key)?;
        }
        let is_near = |new: f64| (new - value).abs() <= step.abs() * 0.51;
        match self.wait_for_number(object, KEY_TIMEOUT, is_near)? {
            Some(new) => Ok(new),
            None => bail!("the value is now {}", self.number(object)?.current),
        }
    }

    /// Returns the number of a widget once it passes the test, or `None` if it does not.
    fn wait_for_number(
        &self,
        object: &Object,
        timeout: Duration,
        test: impl Fn(f64) -> bool,
    ) -> Result<Option<f64>> {
        let deadline = Instant::now() + timeout;
        loop {
            let new = self.number(object)?.current;
            if test(new) {
                return Ok(Some(new));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asks the app to scroll a widget into view. This can take a moment, or fail.
    pub fn scroll_to(&self, hidden: &Hidden) {
        let object = &hidden.widget.object;
        if self.call(object, COMPONENT, "ScrollTo", &(ANYWHERE,)).unwrap_or(false) {
            return;
        }
        if let Some(area) = &hidden.area {
            self.move_bars(object, area);
            let distance = |vertical| self.distance(object, area, vertical).unwrap_or(0);
            if distance(true) == 0 && distance(false) == 0 {
                return;
            }
        }
        // Browsers scroll to a control that gets the keyboard focus.
        let _ = self.call::<bool, _>(object, COMPONENT, "GrabFocus", &());
    }

    fn move_bars(&self, object: &Object, area: &ScrollArea) {
        // Apps without `ScrollTo` let us set the number of the scroll bar.
        let children = self.children(&area.parent).unwrap_or_default();
        let nested = children.iter().flat_map(|child| {
            if *child == area.object {
                Vec::new()
            } else {
                self.children(child).unwrap_or_default()
            }
        });
        let bars: Vec<_> = children
            .iter()
            .cloned()
            .chain(nested)
            .filter(|child| self.role(child).is_ok_and(|role| role == "scroll bar"))
            .collect();
        for bar in bars {
            let is_vertical = self.extents(&bar, WINDOW).is_ok_and(|r| r.height > r.width);
            let _ = self.move_bar(&bar, is_vertical, object, area);
        }
    }

    /// How far an object is outside of a scroll area, in pixels. Positive means below or
    /// to the right.
    fn distance(&self, object: &Object, area: &ScrollArea, vertical: bool) -> Result<i32> {
        let (object, area) = (self.extents(object, WINDOW)?, self.extents(&area.object, WINDOW)?);
        let (start, end, area_start, area_end) = if vertical {
            (object.y, object.bottom(), area.y, area.bottom())
        } else {
            (object.x, object.right(), area.x, area.right())
        };
        // An object that is larger than the area only needs to cover its middle.
        let is_large = end - start > area_end - area_start;
        let middle = (area_start + area_end) / 2;
        Ok(if is_large && start <= middle && end >= middle {
            0
        } else if start < area_start {
            start - area_start
        } else if end > area_end {
            end - area_end
        } else {
            0
        })
    }

    fn move_bar(
        &self,
        bar: &Object,
        vertical: bool,
        object: &Object,
        area: &ScrollArea,
    ) -> Result<()> {
        // Most scroll bars count in pixels. For others, the first step shows the unit.
        let mut pixels_per_unit = 1.0;
        for _ in 0..MAX_SCROLL_STEPS {
            let distance = self.distance(object, area, vertical)?;
            if distance == 0 {
                break;
            }
            let number = self.number(bar)?;
            let step = distance as f64 / pixels_per_unit;
            let step = if step.abs() < 1.0 { step.signum() } else { step };
            let target = (number.current + step).clamp(number.min, number.max);
            if target == number.current {
                break;
            }
            self.set_number(bar, target)?;
            thread::sleep(SCROLL_DELAY);
            let moved = distance - self.distance(object, area, vertical)?;
            if moved != 0 {
                pixels_per_unit = (moved as f64 / (target - number.current)).abs().max(0.01);
            }
        }
        Ok(())
    }

    /// Whether the app reports widgets as visible that are scrolled out of view.
    fn ignores_scrolling(&self, app: &str) -> bool {
        let Ok(path) = OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root") else {
            return false;
        };
        let root = Object { app: app.to_owned(), path };
        let name = self.property(&root, "org.a11y.atspi.Application", "ToolkitName");
        let name: String = name.ok().and_then(|name| name.try_into().ok()).unwrap_or_default();
        ["gtk", "qt"].contains(&name.to_lowercase().as_str())
    }

    fn states(&self, object: &Object) -> Result<u64> {
        let words: Vec<u32> = self.call(object, ACCESSIBLE, "GetState", &())?;
        let word = |index: usize| words.get(index).copied().unwrap_or(0) as u64;
        Ok(word(0) | word(1) << 32)
    }

    fn extents(&self, object: &Object, coordinates: u32) -> Result<Rect> {
        let (x, y, width, height) = self.call(object, COMPONENT, "GetExtents", &(coordinates,))?;
        Ok(Rect { x, y, width, height })
    }

    fn role(&self, object: &Object) -> Result<String> {
        if let Ok(name) = self.call(object, ACCESSIBLE, "GetRoleName", &()) {
            return Ok(name);
        }
        // AccessKit gives only the number.
        let number: u32 = self.call(object, ACCESSIBLE, "GetRole", &())?;
        Ok(ROLES.get(number as usize).copied().unwrap_or("unknown").to_owned())
    }

    fn text(&self, object: &Object) -> Result<String> {
        self.call(object, TEXT, "GetText", &(0, -1))
    }

    fn pid(&self, app: &str) -> Option<u32> {
        let name = "org.freedesktop.DBus";
        let path = "/org/freedesktop/DBus";
        let method = "GetConnectionUnixProcessID";
        let reply = self.bus.call_method(Some(name), path, Some(name), method, &(app,)).ok()?;
        reply.body().deserialize().ok()
    }

    /// Reads the visible widgets of `window`. `match_pid` tells whether process ids
    /// on the bus can be compared to those of windows. `find_hidden` also looks for
    /// widgets out of view that the app marks as such, which takes longer.
    pub fn tree(
        &self,
        window: &WindowInfo,
        screen: Rect,
        match_pid: bool,
        find_hidden: bool,
    ) -> Result<Tree> {
        let (frame, popups) = self.find_frame(window, match_pid)?;
        let mut reader = Reader {
            accessibility: self,
            ignores_scrolling: self.ignores_scrolling(&frame.app),
            find_hidden,
            popups: &window.popups,
            deadline: Instant::now() + TREE_TIMEOUT,
            objects: 0,
            tree: Tree { widgets: Vec::new(), hidden: Vec::new(), complete: true },
        };
        // Menus can reach out of the window.
        let own = Rect { x: window.x, y: window.y, width: window.width, height: window.height };
        let clip = window.popups.iter().map(popup_rect).fold(own, Rect::union);
        let place = Place {
            origin: (window.x, window.y),
            clip: clip.intersection(screen).unwrap_or(screen),
            area: None,
            shown: true,
        };
        reader.read_children(&frame, None, &place, 0, None);

        // Chromium reports each open menu as a window of its own. Its position
        // relative to the main window follows from the "screen" coordinates, which
        // are wrong by the same amount for both.
        let menus = window.popups.iter().map(popup_rect).reduce(Rect::union);
        if let Some(menus) = menus.and_then(|menus| menus.intersection(screen))
            && let Ok(main) = self.extents(&frame, SCREEN)
        {
            for popup in popups {
                if let Ok(rect) = self.extents(&popup, SCREEN) {
                    let origin = (window.x + rect.x - main.x, window.y + rect.y - main.y);
                    let place = Place { origin, clip: menus, area: None, shown: true };
                    reader.read_children(&popup, None, &place, 0, None);
                }
            }
        }
        if reader.tree.widgets.is_empty() {
            return Err(no_widgets(window));
        }
        Ok(reader.tree)
    }

    /// The object for a window, and the open menus of its app that are objects of
    /// their own.
    fn find_frame(&self, window: &WindowInfo, match_pid: bool) -> Result<(Object, Vec<Object>)> {
        let registry = Object {
            app: "org.a11y.atspi.Registry".into(),
            path: OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root")?,
        };
        let mut found: Option<(bool, Object, Vec<Object>)> = None;
        for app in self.children(&registry).context("the accessibility service did not answer")? {
            if match_pid && window.pid.is_some() && self.pid(&app.app) != window.pid {
                continue;
            }
            let frames = self.children(&app).unwrap_or_default();
            let names: Vec<_> =
                frames.iter().map(|frame| self.name(frame).unwrap_or_default()).collect();
            // Without a process id, only the title can show that it is the right app.
            let same_title: Vec<_> =
                (0..frames.len()).filter(|i| names[*i] == window.title).collect();
            let index = match same_title.as_slice() {
                [] if match_pid && frames.len() == 1 => 0,
                [] => continue,
                [index] => *index,
                // Several windows with one title: only the size and focus can differ.
                several => {
                    let score = |index: &usize| {
                        let rect = self.extents(&frames[*index], WINDOW).unwrap_or_default();
                        let active = self.states(&frames[*index]).unwrap_or(0) >> 1 & 1 == 1;
                        let same_size = (rect.width, rect.height) == (window.width, window.height);
                        (active == window.focused, same_size)
                    };
                    several.iter().copied().max_by_key(score).unwrap()
                }
            };
            let popups = (0..frames.len())
                .filter(|i| *i != index && names[*i].is_empty())
                .map(|i| frames[i].clone())
                .collect();
            let exact = !same_title.is_empty();
            if found.as_ref().is_none_or(|(found_exact, ..)| exact && !found_exact) {
                found = Some((exact, frames[index].clone(), popups));
            }
        }
        found.map(|(_, frame, popups)| (frame, popups)).ok_or_else(|| no_widgets(window))
    }

    /// Replaces the text of a widget. Returns false if the app does not support this.
    pub fn set_text(&self, widget: &Widget, text: &str) -> bool {
        let interface = "org.a11y.atspi.EditableText";
        self.call(&widget.object, interface, "SetTextContents", &(text,)).unwrap_or(false)
    }

    /// All text in a widget.
    pub fn full_text(&self, widget: &Widget) -> Result<String> {
        self.text(&widget.object)
    }
}

fn no_widgets(window: &WindowInfo) -> anyhow::Error {
    anyhow!(
        "window {:?} has no widget tree. If the app has only just started, try again. If an \
         Electron or Chromium app still has none, launch it with --force-renderer-accessibility. \
         Other apps without a tree draw their own controls: use mark_screen, read_text and click_text.",
        window.title
    )
}

fn popup_rect(popup: &PopupInfo) -> Rect {
    Rect { x: popup.x, y: popup.y, width: popup.width, height: popup.height }
}

/// Where the objects below an object are.
#[derive(Clone)]
struct Place {
    /// The screen position of the window or menu.
    origin: (i32, i32),
    /// The part of the screen in which these objects can be visible.
    clip: Rect,
    /// The nearest ancestor that scrolls.
    area: Option<ScrollArea>,
    /// False below an object that the app marks as out of view.
    shown: bool,
}

struct Reader<'a> {
    accessibility: &'a Accessibility,
    ignores_scrolling: bool,
    find_hidden: bool,
    popups: &'a [PopupInfo],
    deadline: Instant,
    objects: usize,
    tree: Tree,
}

impl Reader<'_> {
    /// Reads the objects below `parent`. `kept` is the index of the nearest ancestor in
    /// the result.
    fn read_children(
        &mut self,
        parent: &Object,
        grandparent: Option<&Object>,
        place: &Place,
        level: usize,
        kept: Option<usize>,
    ) {
        if level > MAX_DEPTH {
            self.tree.complete = false;
            return;
        }
        // An object can disappear while the tree is read, so errors only skip it.
        let children = self.accessibility.children(parent).unwrap_or_default();
        let mut place = place.clone();
        if self.ignores_scrolling
            && let Some(grandparent) = grandparent
            && let Some(rect) = self.scrolls(parent, &children, &place)
        {
            let (object, parent) = (parent.clone(), grandparent.clone());
            place.clip = rect;
            place.area = Some(ScrollArea { object, parent });
        }
        for object in children {
            self.objects += 1;
            if self.objects > MAX_OBJECTS || Instant::now() > self.deadline {
                self.tree.complete = false;
                return;
            }
            let Ok(states) = self.accessibility.states(&object) else { continue };
            let is_shown = states >> state::SHOWING & 1 == 1;
            let has = |state: u32| states >> state & 1 == 1;
            let is_out_of_view = !is_shown && (has(state::VISIBLE) || has(state::FOCUSABLE));
            if !is_shown && !(self.find_hidden && is_out_of_view) {
                continue;
            }
            let mut place = self.popup_place(&object, &place);
            place.shown &= is_shown;
            let mut nearest = kept;
            if let Ok(Some(widget)) = self.read(&object, states, &place, kept) {
                match widget.rect.intersection(place.clip).filter(|_| place.shown) {
                    Some(rect) => {
                        nearest = Some(self.tree.widgets.len());
                        self.tree.widgets.push(Widget { rect, ..widget });
                    }
                    None => self.hide(widget, &place),
                }
            }
            self.read_children(&object, Some(parent), &place, level + 1, nearest);
        }
    }

    /// Keeps a widget that is out of view. Without a scroll area, nothing can bring it
    /// into view, unless the app itself knows that it is hidden.
    fn hide(&mut self, widget: Widget, place: &Place) {
        // The text of a button is an object of its own, with the same name.
        let is_part = self.tree.hidden.last().is_some_and(|last| {
            last.widget.name == widget.name && ["label", "static"].contains(&widget.role.as_str())
        });
        if !is_part && (place.area.is_some() || !place.shown) {
            self.tree.hidden.push(Hidden { widget, area: place.area.clone() });
        }
    }

    /// The visible part of `parent` if its children reach out of it.
    fn scrolls(&self, parent: &Object, children: &[Object], place: &Place) -> Option<Rect> {
        if children.is_empty() {
            return None;
        }
        let extents = |object: &Object| {
            let rect = self.accessibility.extents(object, WINDOW).ok()?;
            Some(rect.offset(place.origin.0, place.origin.1)).filter(|rect| rect.area() > 0)
        };
        let rect = extents(parent)?;
        let reaches_out = |child: Rect| {
            let is_popup =
                self.popups.iter().any(|popup| popup_rect(popup).contains_center_of(child));
            !is_popup
                && (child.x < rect.x - MAX_OVERHANG
                    || child.y < rect.y - MAX_OVERHANG
                    || child.right() > rect.right() + MAX_OVERHANG
                    || child.bottom() > rect.bottom() + MAX_OVERHANG)
        };
        let is_shown = |object: &&Object| {
            self.accessibility.states(object).is_ok_and(|states| states >> state::SHOWING & 1 == 1)
        };
        let mut shown = children.iter().filter(is_shown);
        shown.any(|child| extents(child).is_some_and(reaches_out)).then_some(())?;
        rect.intersection(place.clip)
    }

    /// GTK reports menus a few pixels away from where they are. An object with the
    /// size of an open popup, close to it, is that popup: this returns the origin that
    /// moves the object, and all objects in it, to the right place.
    fn popup_place(&self, object: &Object, place: &Place) -> Place {
        if self.popups.is_empty() {
            return place.clone();
        }
        let Ok(rect) = self.accessibility.extents(object, WINDOW) else {
            return place.clone();
        };
        let origin = place.origin;
        let offset =
            |popup: &PopupInfo| (popup.x - (origin.0 + rect.x), popup.y - (origin.1 + rect.y));
        self.popups
            .iter()
            .filter(|popup| (popup.width, popup.height) == (rect.width, rect.height))
            .map(|popup| (offset(popup), popup))
            .filter(|((x, y), _)| x.abs() <= MAX_POPUP_ERROR && y.abs() <= MAX_POPUP_ERROR)
            .min_by_key(|((x, y), _)| x.abs() + y.abs())
            .map_or_else(
                || place.clone(),
                |((x, y), popup)| Place {
                    origin: (origin.0 + x, origin.1 + y),
                    clip: popup_rect(popup),
                    area: None,
                    shown: place.shown,
                },
            )
    }

    /// Returns `None` for objects that say nothing to a user, such as layout boxes.
    fn read(
        &self,
        object: &Object,
        states: u64,
        place: &Place,
        kept: Option<usize>,
    ) -> Result<Option<Widget>> {
        let name = self.accessibility.name(object)?;
        let has = |state: u32| states >> state & 1 == 1;
        let role = self.accessibility.role(object)?;
        let role = common_role(&role, has(state::EDITABLE));
        let container = ["generic", "filler", "panel", "layered pane", "splitter", "section"];
        let interactive = has(state::FOCUSABLE) && !container.contains(&role.as_str());
        let has_number = NUMBER_ROLES.contains(&role.as_str());
        if name.trim().is_empty() && !interactive && !has(state::EDITABLE) && !has_number {
            return Ok(None);
        }
        let mut rect = self.accessibility.extents(object, WINDOW)?;
        rect = rect.offset(place.origin.0, place.origin.1);
        if rect.area() == 0 {
            return Ok(None);
        }

        let parent = kept.map(|index| &self.tree.widgets[index]);
        if let Some(parent) = parent
            && parent.name == name
            && (["label", "static", "text", "text leaf"].contains(&role.as_str())
                || Some(parent.rect) == rect.intersection(place.clip))
        {
            // The text of a button, or a part of a widget with the same name.
            return Ok(None);
        }
        // Do not reveal passwords.
        let value = (role == "text box")
            .then(|| self.accessibility.text(object).ok())
            .flatten()
            .map(|text| match text.char_indices().nth(MAX_VALUE) {
                Some((end, _)) => format!("{}…", &text[..end]),
                None => text,
            });
        let depth = parent.map_or(0, |parent| parent.depth + 1);
        let number = has_number.then(|| self.accessibility.number(object).ok()).flatten();
        let object = object.clone();
        Ok(Some(Widget { object, depth, role, name, value, number, states, rect }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widget(role: &str, name: &str, x: i32) -> Widget {
        Widget {
            object: Object { app: String::new(), path: OwnedObjectPath::try_from("/").unwrap() },
            depth: 0,
            role: role.into(),
            name: name.into(),
            value: None,
            number: None,
            states: 1 << state::ENABLED,
            rect: Rect { x, y: 0, width: 10, height: 10 },
        }
    }

    fn query(name: &str, role: &str, index: Option<u32>) -> Query {
        let text = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        Query { name: text(name), role: text(role), index, editable: false }
    }

    #[test]
    fn find_prefers_equal_names_and_reports_ambiguity() {
        let widgets = vec![
            widget("button", "Save As", 0),
            widget("button", "Save", 1),
            widget("menu item", "Open", 2),
            widget("button", "Open", 3),
        ];
        let tree = Tree { widgets, hidden: Vec::new(), complete: true };
        let x = |name, role, index| tree.find(&query(name, role, index)).map(|w| w.rect.x);
        assert_eq!(x("save", "", None).unwrap(), 1);
        assert_eq!(x("save a", "", None).unwrap(), 0);
        assert_eq!(x("Open", "push button", None).unwrap(), 3);
        assert_eq!(x("Open", "", Some(2)).unwrap(), 3);
        assert!(x("Open", "", Some(0)).is_err());
        assert!(x("Open", "", Some(3)).is_err());
        let error = x("Open", "", None).unwrap_err().to_string();
        assert!(error.contains("2 widgets match") && error.contains("menu item"), "{error}");
        assert!(x("Close", "", None).is_err());
    }

    #[test]
    fn role_numbers_have_the_right_names() {
        for (number, name) in
            [(7, "check box"), (40, "password text"), (43, "button"), (79, "entry")]
        {
            assert_eq!(ROLES[number], name);
        }
    }
}
