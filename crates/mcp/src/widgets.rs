//! Reading and changing the widgets of apps through AT-SPI, the Linux accessibility
//! interface.

use std::{
    fmt,
    path::Path,
    time::{Duration, Instant},
};

use agent_desktop_compositor::{PopupInfo, WindowInfo};
use agent_desktop_vision::Rect;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Serialize, de::DeserializeOwned};
use zbus::{
    blocking::{Connection, connection::Builder},
    zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type},
};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";

/// How long an app may take to answer one call, and all calls for one tree.
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
const TREE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_OBJECTS: usize = 5000;
const MAX_DEPTH: usize = 100;
/// Largest error, in pixels, that is corrected in the position of a menu.
const MAX_POPUP_ERROR: i32 = 50;
/// Largest usual height of a title bar.
const TITLE_BAR: i32 = 60;
const MAX_VALUE: usize = 200;

/// Coordinate types of `GetExtents`.
const SCREEN: u32 = 0;
const WINDOW: u32 = 1;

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
}

/// An object on the accessibility bus.
#[derive(Clone, Debug)]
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
    states: u64,
    /// The part of the widget that is on the screen.
    pub rect: Rect,
}

impl Widget {
    fn has(&self, state: u32) -> bool {
        self.states >> state & 1 == 1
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
}

impl fmt::Display for Widget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {:?}", self.role, self.name)?;
        if let Some(value) = &self.value {
            write!(f, " text={value:?}")?;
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
        if !self.has(state::ENABLED) && !self.has(state::SENSITIVE) {
            write!(f, " disabled")?;
        }
        Ok(())
    }
}

/// The visible widgets of one window, parents before children.
pub struct Tree {
    pub widgets: Vec<Widget>,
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
        if !self.complete {
            lines.push("(incomplete: the tree is too large or the app answers slowly)".into());
        }
        lines.join("\n")
    }

    /// All widgets that match, without regard to `index`. Prefers a name that is equal
    /// to `name` over names that contain it, without regard to case.
    pub fn matches(&self, query: &Query) -> Vec<&Widget> {
        let role = query.role.as_deref().map(|role| common_role(role, false));
        let candidates: Vec<_> = self
            .widgets
            .iter()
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

    /// Finds one widget. `index` picks from several matches, from 1.
    pub fn find(&self, query: &Query) -> Result<&Widget> {
        let matches = self.matches(query);
        match (matches.as_slice(), query.index) {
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
        let properties = "org.freedesktop.DBus.Properties";
        let name: OwnedValue = self.call(object, properties, "Get", &(ACCESSIBLE, "Name"))?;
        Ok(name.try_into()?)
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
    /// on the bus can be compared to those of windows.
    pub fn tree(&self, window: &WindowInfo, screen: Rect, match_pid: bool) -> Result<Tree> {
        let (frame, popups) = self.find_frame(window, match_pid)?;
        let mut reader = Reader {
            accessibility: self,
            screen,
            popups: &window.popups,
            deadline: Instant::now() + TREE_TIMEOUT,
            objects: 0,
            tree: Tree { widgets: Vec::new(), complete: true },
        };
        reader.read_children(&frame, (window.x, window.y), 0, None);

        // Chromium reports each open menu as a window of its own. Its position
        // relative to the main window follows from the "screen" coordinates, which
        // are wrong by the same amount for both.
        if let Ok(main) = self.extents(&frame, SCREEN) {
            for popup in popups {
                if let Ok(rect) = self.extents(&popup, SCREEN) {
                    let origin = (window.x + rect.x - main.x, window.y + rect.y - main.y);
                    reader.read_children(&popup, origin, 0, None);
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

struct Reader<'a> {
    accessibility: &'a Accessibility,
    screen: Rect,
    popups: &'a [PopupInfo],
    deadline: Instant,
    objects: usize,
    tree: Tree,
}

impl Reader<'_> {
    /// Reads the objects below `parent`. `origin` is the screen position of the
    /// window. `kept` is the index of the nearest ancestor in the result.
    fn read_children(
        &mut self,
        parent: &Object,
        origin: (i32, i32),
        level: usize,
        kept: Option<usize>,
    ) {
        if level > MAX_DEPTH {
            self.tree.complete = false;
            return;
        }
        // An object can disappear while the tree is read, so errors only skip it.
        for object in self.accessibility.children(parent).unwrap_or_default() {
            self.objects += 1;
            if self.objects > MAX_OBJECTS || Instant::now() > self.deadline {
                self.tree.complete = false;
                return;
            }
            let Ok(states) = self.accessibility.states(&object) else { continue };
            if states >> state::SHOWING & 1 == 0 {
                continue;
            }
            let origin = self.popup_origin(&object, origin);
            let mut nearest = kept;
            if let Ok(Some(widget)) = self.read(&object, states, origin, kept) {
                nearest = Some(self.tree.widgets.len());
                self.tree.widgets.push(widget);
            }
            self.read_children(&object, origin, level + 1, nearest);
        }
    }

    /// GTK reports menus a few pixels away from where they are. An object with the
    /// size of an open popup, close to it, is that popup: this returns the origin that
    /// moves the object, and all objects in it, to the right place.
    fn popup_origin(&self, object: &Object, origin: (i32, i32)) -> (i32, i32) {
        if self.popups.is_empty() {
            return origin;
        }
        let Ok(rect) = self.accessibility.extents(object, WINDOW) else {
            return origin;
        };
        let offset =
            |popup: &PopupInfo| (popup.x - (origin.0 + rect.x), popup.y - (origin.1 + rect.y));
        self.popups
            .iter()
            .filter(|popup| (popup.width, popup.height) == (rect.width, rect.height))
            .map(offset)
            .filter(|(x, y)| x.abs() <= MAX_POPUP_ERROR && y.abs() <= MAX_POPUP_ERROR)
            .min_by_key(|(x, y)| x.abs() + y.abs())
            .map_or(origin, |(x, y)| (origin.0 + x, origin.1 + y))
    }

    /// Returns `None` for objects that say nothing to a user, such as layout boxes.
    fn read(
        &self,
        object: &Object,
        states: u64,
        origin: (i32, i32),
        kept: Option<usize>,
    ) -> Result<Option<Widget>> {
        let name = self.accessibility.name(object)?;
        let has = |state: u32| states >> state & 1 == 1;
        let role = self.accessibility.role(object)?;
        let role = common_role(&role, has(state::EDITABLE));
        let container = ["generic", "filler", "panel", "layered pane", "splitter", "section"];
        let interactive = has(state::FOCUSABLE) && !container.contains(&role.as_str());
        if name.trim().is_empty() && !interactive && !has(state::EDITABLE) {
            return Ok(None);
        }
        let mut rect = self.accessibility.extents(object, WINDOW)?;
        rect.x += origin.0;
        rect.y += origin.1;
        let Some(rect) = rect.intersection(self.screen) else {
            return Ok(None);
        };

        let parent = kept.map(|index| &self.tree.widgets[index]);
        if let Some(parent) = parent
            && parent.name == name
            && (["label", "static", "text", "text leaf"].contains(&role.as_str())
                || parent.rect == rect)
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
        Ok(Some(Widget { object: object.clone(), depth, role, name, value, states, rect }))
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
        let tree = Tree { widgets, complete: true };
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
