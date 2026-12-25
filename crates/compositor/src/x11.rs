//! X11 apps, which run through XWayland. The compositor is their window manager.

use std::{
    borrow::Cow,
    fs,
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use smithay::{
    backend::input::KeyState,
    delegate_xwayland_shell,
    desktop::{PopupKind, Window},
    input::{
        Seat,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
    },
    reexports::{
        calloop::RegistrationToken,
        wayland_server::{Client, protocol::wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Rectangle, Serial, Size},
    wayland::{
        seat::WaylandFocus,
        selection::{
            SelectionTarget,
            data_device::{
                clear_data_device_selection, current_data_device_selection_userdata,
                request_data_device_client_selection, set_data_device_selection,
            },
            primary_selection::{
                clear_primary_selection, current_primary_selection_userdata,
                request_primary_client_selection, set_primary_selection,
            },
        },
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
        xwm::{Reorder, ResizeEdge, XwmId},
    },
};

use crate::state::{State, Toplevel};

/// Display numbers to try. Real sessions use lower ones.
const DISPLAYS: std::ops::Range<u32> = 10..200;
const SOCKETS: &str = "/tmp/.X11-unix";
/// An X server that stops sooner than this is not started again.
const MIN_LIFETIME: Duration = Duration::from_secs(2);

/// The X server for this compositor.
pub(crate) struct X11 {
    pub display: u32,
    shell: XWaylandShellState,
    source: RegistrationToken,
    started: Instant,
    /// Set once the X server is ready.
    wm: Option<X11Wm>,
}

/// What has keyboard focus. X11 windows need more than their Wayland surface.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum KeyboardFocus {
    Wayland(WlSurface),
    X11(Box<X11Surface>, WlSurface),
}

impl KeyboardFocus {
    pub fn of(window: &Window) -> Option<Self> {
        let surface = window.wl_surface()?.into_owned();
        Some(match window.x11_surface() {
            Some(x11) => Self::X11(Box::new(x11.clone()), surface),
            None => Self::Wayland(surface),
        })
    }

    pub fn surface(&self) -> &WlSurface {
        match self {
            Self::Wayland(surface) | Self::X11(_, surface) => surface,
        }
    }
}

impl From<PopupKind> for KeyboardFocus {
    fn from(popup: PopupKind) -> Self {
        Self::Wayland(popup.wl_surface().clone())
    }
}

impl From<KeyboardFocus> for WlSurface {
    fn from(focus: KeyboardFocus) -> Self {
        focus.surface().clone()
    }
}

impl IsAlive for KeyboardFocus {
    fn alive(&self) -> bool {
        self.surface().alive()
    }
}

impl WaylandFocus for KeyboardFocus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        Some(Cow::Borrowed(self.surface()))
    }
}

/// Calls a method of the X11 window or the Wayland surface.
macro_rules! forward {
    ($focus:ident.$method:ident($($argument:expr),*)) => {
        match $focus {
            KeyboardFocus::Wayland(surface) => {
                KeyboardTarget::<State>::$method(surface, $($argument),*)
            }
            KeyboardFocus::X11(x11, _) => KeyboardTarget::<State>::$method(&**x11, $($argument),*),
        }
    };
}

impl KeyboardTarget<State> for KeyboardFocus {
    fn enter(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        forward!(self.enter(seat, state, keys, serial));
    }

    fn leave(&self, seat: &Seat<State>, state: &mut State, serial: Serial) {
        forward!(self.leave(seat, state, serial));
    }

    fn key(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        key: KeysymHandle<'_>,
        key_state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        forward!(self.key(seat, state, key, key_state, serial, time));
    }

    fn modifiers(
        &self,
        seat: &Seat<State>,
        state: &mut State,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        forward!(self.modifiers(seat, state, modifiers, serial));
    }
}

impl State {
    /// Starts an X server. Apps can connect at once: they wait until it is ready.
    pub fn start_x11(&mut self) -> Result<()> {
        // Without this directory there is no other X server either.
        if fs::create_dir(SOCKETS).is_ok() {
            fs::set_permissions(SOCKETS, fs::Permissions::from_mode(0o1777))?;
        }
        for display in DISPLAYS {
            // The start replaces the socket, so make sure that nobody uses it.
            if UnixStream::connect(PathBuf::from(SOCKETS).join(format!("X{display}"))).is_ok() {
                continue;
            }
            match self.start_x11_at(display) {
                Err(error) if is_in_use(&error) => {}
                result => return result,
            }
        }
        bail!("all X11 display numbers are in use")
    }

    fn start_x11_at(&mut self, display: u32) -> Result<()> {
        let (server, client) = XWayland::spawn(
            &self.display,
            display,
            std::iter::empty::<(&str, &str)>(),
            // Sandboxed apps with network access can reach abstract sockets.
            false,
            Stdio::null(),
            Stdio::null(),
            |_| {},
        )?;
        let source = self
            .handle
            .insert_source(server, move |event, _, state| match event {
                XWaylandEvent::Ready { x11_socket, .. } => {
                    if let Err(error) = state.manage_x11(x11_socket, client.clone()) {
                        tracing::warn!("X11 apps will not work: {error:#}");
                    }
                }
                XWaylandEvent::Error => {
                    tracing::warn!("X11 apps will not work: Xwayland stopped during its start");
                }
            })
            .map_err(|error| anyhow!("{error}"))?;
        // A restarted server uses the same global.
        let shell = match self.x11.take() {
            Some(old) => old.shell,
            None => XWaylandShellState::new::<Self>(&self.display),
        };
        self.x11 = Some(X11 { display, shell, source, started: Instant::now(), wm: None });
        Ok(())
    }

    fn manage_x11(&mut self, socket: UnixStream, client: Client) -> Result<()> {
        let wm = X11Wm::start_wm(self.handle.clone(), socket, client)
            .map_err(|error| anyhow!("{error}"))?;
        self.x11.as_mut().context("the X server is gone")?.wm = Some(wm);
        Ok(())
    }

    /// Stops the X server and frees its display number. The event loop would not do this
    /// when it is dropped, because the window manager keeps a handle to it.
    pub fn stop_x11(&mut self) {
        if let Some(x11) = &mut self.x11 {
            x11.wm = None;
            self.handle.remove(x11.source);
        }
    }

    /// Replaces an X server that has stopped, so that new apps can start.
    fn restart_x11(&mut self) {
        let Some(x11) = &mut self.x11 else { return };
        let (display, lifetime) = (x11.display, x11.started.elapsed());
        self.stop_x11();
        let gone: Vec<_> = self.toplevels.extract_if(.., |t| t.window.is_x11()).collect();
        for entry in &gone {
            self.space.unmap_elem(&entry.window);
        }
        self.focus_top();
        if lifetime < MIN_LIFETIME {
            tracing::warn!("X11 apps will not work: Xwayland stopped");
        } else if let Err(error) = self.start_x11_at(display) {
            tracing::warn!("X11 apps will not work: {error:#}");
        }
    }

    fn x11_entry(&self, window: &X11Surface) -> Option<&Toplevel> {
        self.toplevels.iter().find(|t| t.window.x11_surface() == Some(window))
    }

    fn add_x11_window(&mut self, window: X11Surface) {
        if self.x11_entry(&window).is_some() {
            return;
        }
        // Apps can claim any process id, so ask the X server first.
        let pid = window.get_client_pid().ok().or_else(|| window.pid());
        self.add_toplevel(Window::new_x11_window(window), pid);
    }

    /// The window that an X11 menu, tooltip or similar belongs to. Apps place these
    /// themselves. Returns `None` for other windows.
    pub fn x11_parent(&self, window: &Window) -> Option<&Toplevel> {
        let popup = window.x11_surface().filter(|x11| x11.is_override_redirect())?;
        let pid = self.x11_entry(popup)?.pid;
        let normal = |t: &&Toplevel| {
            t.mapped && t.window.x11_surface().is_some_and(|x11| !x11.is_override_redirect())
        };
        let transient_for = popup.is_transient_for();
        let named = self.toplevels.iter().filter(normal).find(|t| {
            t.window.x11_surface().is_some_and(|x11| Some(x11.window_id()) == transient_for)
        });
        named.or_else(|| {
            // Many apps do not name the parent. Take the top window of the same app.
            let entry = |window: &Window| self.toplevels.iter().find(|t| t.window == *window);
            let from_top = self.space.elements().rev().filter_map(entry);
            from_top.filter(normal).find(|t| t.pid == pid)
        })
    }

    /// Keeps the X server's own order of the windows the same, as it uses that to
    /// find the window under the pointer.
    pub fn raise_x11(&mut self, window: &Window) {
        if let Some(x11) = window.x11_surface()
            && let Some(wm) = self.x11.as_mut().and_then(|x11| x11.wm.as_mut())
            && let Err(error) = wm.raise_window(x11)
        {
            tracing::warn!("could not raise an X11 window: {error}");
        }
    }

    /// Tells the X server about a clipboard that a Wayland app has set.
    pub fn offer_to_x11(&mut self, target: SelectionTarget, mime_types: Option<Vec<String>>) {
        if let Some(wm) = self.x11.as_mut().and_then(|x11| x11.wm.as_mut())
            && let Err(error) = wm.new_selection(target, mime_types)
        {
            tracing::warn!("could not share the clipboard with X11 apps: {error}");
        }
    }

    /// Writes the clipboard of an X11 app to a file descriptor.
    pub fn read_from_x11(&mut self, target: SelectionTarget, mime_type: String, fd: OwnedFd) {
        let handle = self.handle.clone();
        if let Some(wm) = self.x11.as_mut().and_then(|x11| x11.wm.as_mut())
            && let Err(error) = wm.send_selection(target, mime_type, fd, handle)
        {
            tracing::warn!("could not read the clipboard of an X11 app: {error}");
        }
    }

    /// Changes the size of an X11 window, and its position if one is given.
    pub fn place_x11(&mut self, window: &X11Surface, rect: Rectangle<i32, Logical>) {
        if let Err(error) = window.configure(rect) {
            tracing::warn!("could not place an X11 window: {error}");
        }
        if let Some(entry) = self.x11_entry(window)
            && entry.mapped
        {
            let window = entry.window.clone();
            self.space.map_element(window, rect.loc, false);
        }
    }

    /// Fills the output with an X11 window, or gives the window back its own size.
    fn fill_with_x11(&mut self, window: &X11Surface, fill: bool) {
        let size = self.size;
        let Some(entry) =
            self.toplevels.iter_mut().find(|t| t.window.x11_surface() == Some(window))
        else {
            return;
        };
        let rect = if fill {
            entry.restore.get_or_insert(window.geometry());
            Rectangle::from_size(size)
        } else {
            entry.restore.take().unwrap_or(window.geometry())
        };
        self.place_x11(window, rect);
    }
}

fn is_in_use(error: &anyhow::Error) -> bool {
    let error = error.downcast_ref::<std::io::Error>();
    error.is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        // The global that leads here is created together with this value.
        &mut self.x11.as_mut().unwrap().shell
    }

    fn surface_associated(&mut self, _: XwmId, surface: WlSurface, _: X11Surface) {
        // The surface can already have its first image.
        self.map_or_configure(&surface);
    }
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        // Only the window manager itself causes calls of this.
        self.x11.as_mut().and_then(|x11| x11.wm.as_mut()).unwrap()
    }

    fn new_window(&mut self, _: XwmId, _: X11Surface) {}
    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}

    fn map_window_request(&mut self, _: XwmId, window: X11Surface) {
        let size = window.geometry().size;
        if let Err(error) = window.set_mapped(true) {
            tracing::warn!("could not show an X11 window: {error}");
            return;
        }
        self.place_x11(&window, Rectangle::new(self.centered(size), size));
        self.add_x11_window(window.clone());
        // Some apps ask for this before they show the window.
        if window.is_fullscreen() || window.is_maximized() {
            self.fill_with_x11(&window, true);
        }
    }

    fn mapped_override_redirect_window(&mut self, _: XwmId, window: X11Surface) {
        self.add_x11_window(window);
    }

    fn unmapped_window(&mut self, xwm: XwmId, window: X11Surface) {
        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }
        self.destroyed_window(xwm, window);
    }

    fn destroyed_window(&mut self, _: XwmId, window: X11Surface) {
        self.remove_toplevel(|t| t.window.x11_surface() == Some(&window));
    }

    fn configure_request(
        &mut self,
        _: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        // Apps choose their size, but not their position. The answer is required.
        let mut rect = window.geometry();
        let is_filling = self.x11_entry(&window).is_some_and(|t| t.restore.is_some());
        if !is_filling {
            let size = |value: Option<u32>, old| {
                value.map_or(old, |value| value.clamp(1, crate::MAX_SIZE) as i32)
            };
            rect.size = Size::from((size(width, rect.size.w), size(height, rect.size.h)));
        }
        self.place_x11(&window, rect);
    }

    fn configure_notify(
        &mut self,
        _: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        // Menus and similar windows move themselves.
        if let Some(entry) = self.x11_entry(&window)
            && entry.mapped
            && window.is_override_redirect()
        {
            let window = entry.window.clone();
            self.space.map_element(window, geometry.loc, false);
        }
    }

    fn maximize_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_maximized(true);
        self.fill_with_x11(&window, true);
    }

    fn unmaximize_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_maximized(false);
        self.fill_with_x11(&window, window.is_fullscreen());
    }

    fn fullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(true);
        self.fill_with_x11(&window, true);
    }

    fn unfullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(false);
        self.fill_with_x11(&window, window.is_maximized());
    }

    fn resize_request(&mut self, _: XwmId, _: X11Surface, _button: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _button: u32) {}

    fn allow_selection_access(&mut self, _: XwmId, _: SelectionTarget) -> bool {
        // Only the focused app may use the clipboard.
        let focus = self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus());
        matches!(focus, Some(KeyboardFocus::X11(..)))
    }

    fn send_selection(
        &mut self,
        _: XwmId,
        target: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        let result = match target {
            SelectionTarget::Clipboard => {
                request_data_device_client_selection(&self.seat, mime_type, fd)
                    .map_err(|error| error.to_string())
            }
            SelectionTarget::Primary => request_primary_client_selection(&self.seat, mime_type, fd)
                .map_err(|error| error.to_string()),
        };
        if let Err(error) = result {
            tracing::warn!("could not send the clipboard to an X11 app: {error}");
        }
    }

    fn new_selection(&mut self, _: XwmId, target: SelectionTarget, mime_types: Vec<String>) {
        match target {
            SelectionTarget::Clipboard => {
                set_data_device_selection(&self.display, &self.seat, mime_types, ());
            }
            SelectionTarget::Primary => {
                set_primary_selection(&self.display, &self.seat, mime_types, ());
            }
        }
    }

    fn cleared_selection(&mut self, _: XwmId, target: SelectionTarget) {
        // Do not clear what a Wayland app has set since.
        match target {
            SelectionTarget::Clipboard => {
                if current_data_device_selection_userdata(&self.seat).is_some() {
                    clear_data_device_selection(&self.display, &self.seat);
                }
            }
            SelectionTarget::Primary => {
                if current_primary_selection_userdata(&self.seat).is_some() {
                    clear_primary_selection(&self.display, &self.seat);
                }
            }
        }
    }

    fn disconnected(&mut self, _: XwmId) {
        // The caller still uses the window manager.
        self.handle.insert_idle(|state| state.restart_x11());
    }
}

delegate_xwayland_shell!(State);
