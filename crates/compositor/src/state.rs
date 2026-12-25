//! Compositor state and the Wayland protocol handlers.

use std::{os::fd::OwnedFd, time::Instant};

use anyhow::{Context, Result, anyhow, ensure};
use smithay::{
    backend::{
        input::{Axis, AxisSource, ButtonState, KeyState},
        renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    },
    delegate_compositor, delegate_data_device, delegate_output, delegate_primary_selection,
    delegate_seat, delegate_shm, delegate_single_pixel_buffer, delegate_viewporter,
    delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{
        PopupGrab, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, Space, Window,
        WindowSurface, WindowSurfaceType, find_popup_root_surface, get_popup_toplevel_coords,
        utils::bbox_from_surface_tree,
    },
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, Keycode, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, CursorImageStatus, Focus, MotionEvent},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::{LoopHandle, LoopSignal},
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::{
            Client, DisplayHandle, Resource,
            backend::ClientData,
            protocol::{
                wl_buffer::WlBuffer, wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface,
            },
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, add_pre_commit_hook,
            get_parent, is_sync_subsurface, with_states,
        },
        dmabuf::{DmabufState, get_dmabuf},
        drm_syncobj::DrmSyncobjState,
        output::{OutputHandler, OutputManagerState},
        seat::WaylandFocus,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, set_data_device_focus,
            },
            primary_selection::{
                PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
        shm::{ShmHandler, ShmState},
        single_pixel_buffer::SinglePixelBufferState,
        viewporter::ViewporterState,
    },
    xwayland::XWaylandClientData,
};

use crate::{
    Config, PopupInfo, Screenshot, WindowInfo,
    gpu::{Gpu, ScreenRenderer},
    keys::{Key, KeyTable, LAYOUT},
    x11::{KeyboardFocus, X11},
};

/// A toplevel window, from the moment the client creates it. X11 menus are here too.
pub(crate) struct Toplevel {
    id: u64,
    pub window: Window,
    /// Set once the client has attached its first buffer.
    pub mapped: bool,
    pub pid: Option<u32>,
    /// Position and size of an X11 window before it filled the screen.
    pub restore: Option<Rectangle<i32, Logical>>,
}

pub(crate) struct State {
    pub display: DisplayHandle,
    pub signal: LoopSignal,
    pub handle: LoopHandle<'static, Self>,
    pub x11: Option<X11>,
    start: Instant,

    compositor: CompositorState,
    xdg_shell: XdgShellState,
    shm: ShmState,
    seats: SeatState<Self>,
    data_device: DataDeviceState,
    primary_selection: PrimarySelectionState,
    _decoration: XdgDecorationState,
    _output_manager: OutputManagerState,
    _viewporter: ViewporterState,
    _single_pixel: SinglePixelBufferState,

    pub seat: Seat<Self>,
    output: Output,
    pub size: Size<i32, Logical>,
    pub space: Space<Window>,
    popups: PopupManager,
    /// The grab of the open menu, if there is one.
    popup_grab: Option<PopupGrab<Self>>,
    pub toplevels: Vec<Toplevel>,
    next_id: u64,

    pub renderer: ScreenRenderer,
    pub dmabuf: DmabufState,
    pub syncobj: Option<DrmSyncobjState>,
    keys: KeyTable,
}

impl State {
    pub fn new(
        display: DisplayHandle,
        signal: LoopSignal,
        handle: LoopHandle<'static, Self>,
        config: &Config,
    ) -> Result<Self> {
        let size = Size::from((config.width as i32, config.height as i32));

        let mut seats = SeatState::new();
        let mut seat = seats.new_wl_seat(&display, "seat0");
        // A repeat rate of 0 turns key repeat off. A slow moment in the
        // compositor must not turn one key press into several characters.
        let xkb = XkbConfig { layout: LAYOUT, ..Default::default() };
        seat.add_keyboard(xkb, 600, 0)
            .map_err(|error| anyhow!("could not create the keyboard: {error}"))?;
        seat.add_pointer();

        let output = Output::new(
            "HEADLESS-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::None,
                make: "agent-desktop".into(),
                model: "headless".into(),
                serial_number: String::new(),
            },
        );
        let mode = Mode { size: (size.w, size.h).into(), refresh: 60_000 };
        output.change_current_state(Some(mode), Some(Transform::Normal), None, Some((0, 0).into()));
        output.set_preferred(mode);
        output.create_global::<Self>(&display);
        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        let gpu = if config.gpu {
            Gpu::open(&display).unwrap_or_else(|error| {
                tracing::warn!("apps will draw on the CPU: could not use the GPU: {error:#}");
                None
            })
        } else {
            None
        };
        let (renderer, dmabuf, syncobj) = match gpu {
            Some(gpu) => (gpu.renderer, gpu.dmabuf, gpu.syncobj),
            None => (ScreenRenderer::cpu()?, DmabufState::new(), None),
        };

        Ok(Self {
            start: Instant::now(),
            compositor: CompositorState::new::<Self>(&display),
            xdg_shell: XdgShellState::new::<Self>(&display),
            shm: ShmState::new::<Self>(&display, []),
            data_device: DataDeviceState::new::<Self>(&display),
            primary_selection: PrimarySelectionState::new::<Self>(&display),
            _decoration: XdgDecorationState::new::<Self>(&display),
            _output_manager: OutputManagerState::new_with_xdg_output::<Self>(&display),
            _viewporter: ViewporterState::new::<Self>(&display),
            _single_pixel: SinglePixelBufferState::new::<Self>(&display),
            seats,
            seat,
            output,
            size,
            space,
            popups: PopupManager::default(),
            popup_grab: None,
            toplevels: Vec::new(),
            next_id: 1,
            renderer,
            dmabuf,
            syncobj,
            keys: KeyTable::new()?,
            display,
            signal,
            handle,
            x11: None,
        })
    }

    pub fn uses_gpu(&self) -> bool {
        matches!(self.renderer, ScreenRenderer::Gpu(_))
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    /// Runs once per frame. Clients wait for these callbacks before they draw again.
    pub fn frame(&mut self) {
        let time = self.start.elapsed();
        for window in self.space.elements() {
            window.send_frame(&self.output, time, None, |_, _| Some(self.output.clone()));
        }
        self.space.refresh();
        self.popups.cleanup();
        self.end_popup_grab();
    }

    /// Returns the keyboard to the window once its menu has closed. Smithay would
    /// do so only at the next key press, and report no focused window until then.
    fn end_popup_grab(&mut self) {
        let Some(grab) = self.popup_grab.take_if(|grab| grab.has_ended()) else {
            return;
        };
        let keyboard = self.seat.get_keyboard().unwrap();
        if !keyboard.is_grabbed() {
            return;
        }
        keyboard.unset_grab(self);
        match grab.current_grab().filter(|root| root.alive()) {
            Some(root) => keyboard.set_focus(self, Some(root), SERIAL_COUNTER.next_serial()),
            None => self.focus_top(),
        }
    }

    // Windows

    pub fn windows(&self) -> Vec<WindowInfo> {
        let focus = self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus());
        let focus = focus.map(|focus| self.root_surface(focus.into()));
        // `Space` orders its elements bottom to top. Report the top one first.
        self.space
            .elements()
            .rev()
            .filter_map(|window| {
                let entry = self.toplevels.iter().find(|t| t.mapped && t.window == *window)?;
                if self.x11_parent(window).is_some() {
                    return None;
                }
                let surface = window.wl_surface()?;
                let geometry = self.space.element_geometry(window)?;
                let (title, app_id) = match window.x11_surface() {
                    Some(x11) => (x11.title(), x11.class()),
                    None => with_states(&surface, |states| {
                        let data = states.data_map.get::<XdgToplevelSurfaceData>().unwrap();
                        let data = data.lock().unwrap();
                        let text = |text: &Option<String>| text.clone().unwrap_or_default();
                        (text(&data.title), text(&data.app_id))
                    }),
                };
                let popups = PopupManager::popups_for_surface(&surface).map(|(popup, location)| {
                    let location = geometry.loc + location;
                    let mut size = popup.geometry().size;
                    if size.is_empty() {
                        // The client did not declare a geometry, so all of it counts.
                        size = bbox_from_surface_tree(popup.wl_surface(), (0, 0)).size;
                    }
                    Rectangle::new(location, size)
                });
                let popups = popups.chain(self.x11_popups(entry.id));
                let popups = popups.map(|rect| PopupInfo {
                    x: rect.loc.x,
                    y: rect.loc.y,
                    width: rect.size.w,
                    height: rect.size.h,
                });
                Some(WindowInfo {
                    popups: popups.collect(),
                    id: entry.id,
                    title,
                    app_id,
                    x: geometry.loc.x,
                    y: geometry.loc.y,
                    width: geometry.size.w,
                    height: geometry.size.h,
                    focused: focus.as_ref() == Some(&*surface),
                    gpu_buffer: has_gpu_buffer(&surface),
                    pid: entry.pid,
                })
            })
            .collect()
    }

    fn x11_popups(&self, id: u64) -> impl Iterator<Item = Rectangle<i32, Logical>> {
        self.space
            .elements()
            .filter(move |w| self.x11_parent(w).is_some_and(|parent| parent.id == id))
            .filter_map(|w| self.space.element_geometry(w))
    }

    fn window(&self, id: u64) -> Result<Window> {
        self.toplevels
            .iter()
            .find(|t| t.id == id && t.mapped)
            .map(|t| t.window.clone())
            .with_context(|| format!("no window with id {id}"))
    }

    pub fn focus_window(&mut self, id: u64) -> Result<()> {
        let window = self.window(id)?;
        self.focus(Some(window));
        Ok(())
    }

    pub fn close_window(&mut self, id: u64) -> Result<()> {
        match self.window(id)?.underlying_surface() {
            WindowSurface::Wayland(toplevel) => toplevel.send_close(),
            WindowSurface::X11(x11) => x11.close()?,
        }
        Ok(())
    }

    pub fn resize_window(&mut self, id: u64, width: u32, height: u32) -> Result<()> {
        ensure!(
            (1..=crate::MAX_SIZE).contains(&width) && (1..=crate::MAX_SIZE).contains(&height),
            "window size must be from 1 to {} pixels per side",
            crate::MAX_SIZE
        );
        let window = self.window(id)?;
        let toplevel = match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => toplevel,
            WindowSurface::X11(x11) => {
                let _ = x11.set_maximized(false);
                let _ = x11.set_fullscreen(false);
                if let Some(entry) = self.toplevels.iter_mut().find(|t| t.id == id) {
                    entry.restore = None;
                }
                let size = (width as i32, height as i32).into();
                self.place_x11(x11, Rectangle::new(x11.geometry().loc, size));
                return Ok(());
            }
        };
        toplevel.with_pending_state(|state| {
            state.size = Some((width as i32, height as i32).into());
            state.states.unset(xdg_toplevel::State::Maximized);
            state.states.unset(xdg_toplevel::State::Fullscreen);
        });
        toplevel.send_pending_configure();
        Ok(())
    }

    fn focus(&mut self, window: Option<Window>) {
        if let Some(window) = &window {
            self.space.raise_element(window, true);
            self.raise_x11(window);
            // Menus stay above their window.
            let id = self.toplevels.iter().find(|t| t.window == *window).map(|t| t.id);
            let is_menu = |w: &&Window| self.x11_parent(w).is_some_and(|p| Some(p.id) == id);
            let menus: Vec<_> = self.space.elements().filter(is_menu).cloned().collect();
            for menu in menus {
                self.space.raise_element(&menu, false);
                self.raise_x11(&menu);
            }
        } else {
            for window in self.space.elements() {
                window.set_activated(false);
            }
        }
        for window in self.space.elements() {
            if let Some(toplevel) = window.toplevel()
                && toplevel.is_initial_configure_sent()
            {
                toplevel.send_pending_configure();
            }
        }
        let focus = window.as_ref().and_then(KeyboardFocus::of);
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        if let Some(x11) = window.as_ref().and_then(|window| window.x11_surface()) {
            // Keys take another way to the X server than the focus, and must not be
            // first. An answer to any request shows that it has handled the focus.
            let _ = x11.get_client_pid();
        }
    }

    /// Fills the output with the window, or gives the window back its own size.
    fn fill_output(&mut self, surface: &ToplevelSurface, mode: xdg_toplevel::State, fill: bool) {
        surface.with_pending_state(|state| {
            if fill {
                state.states.set(mode);
                state.size = Some(self.size);
            } else {
                state.states.unset(mode);
                state.size = None;
            }
        });
        if let Some(entry) = self.toplevels.iter().find(|t| t.window.toplevel() == Some(surface))
            && fill
            && entry.mapped
        {
            self.space.map_element(entry.window.clone(), (0, 0), false);
        }
        // Before the initial commit, `commit` sends the configure instead.
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    /// The toplevel surface that a popup or subsurface belongs to.
    fn root_surface(&self, mut surface: WlSurface) -> WlSurface {
        while let Some(parent) = get_parent(&surface) {
            surface = parent;
        }
        match self.popups.find_popup(&surface) {
            Some(popup) => find_popup_root_surface(&popup).unwrap_or(surface),
            None => surface,
        }
    }

    pub fn map_or_configure(&mut self, surface: &WlSurface) {
        let Some(index) = self
            .toplevels
            .iter()
            .position(|t| t.window.wl_surface().is_some_and(|s| *s == *surface))
        else {
            return;
        };
        let entry = &mut self.toplevels[index];
        entry.window.on_commit();
        if let Some(toplevel) = entry.window.toplevel()
            && !toplevel.is_initial_configure_sent()
        {
            toplevel.send_configure();
            return;
        }

        let has_buffer =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        let window = entry.window.clone();
        if has_buffer && !entry.mapped {
            entry.mapped = true;
            // X11 apps already know their position.
            let position = match window.x11_surface() {
                Some(x11) => x11.geometry().loc,
                None => self.centered(window.geometry().size),
            };
            self.space.map_element(window.clone(), position, false);
            if self.x11_parent(&window).is_some() {
                self.raise_x11(&window);
            } else {
                self.focus(Some(window));
            }
        } else if !has_buffer && entry.mapped {
            entry.mapped = false;
            self.space.unmap_elem(&window);
            self.focus_top();
        }
    }

    /// The position of a new window.
    pub fn centered(&self, size: Size<i32, Logical>) -> Point<i32, Logical> {
        let x = ((self.size.w - size.w) / 2).max(0);
        let y = ((self.size.h - size.h) / 2).max(0);
        (x, y).into()
    }

    pub fn focus_top(&mut self) {
        let top = self.space.elements().rev().find(|w| self.x11_parent(w).is_none()).cloned();
        self.focus(top);
    }

    pub fn add_toplevel(&mut self, window: Window, pid: Option<u32>) {
        let id = self.next_id;
        self.next_id += 1;
        self.toplevels.push(Toplevel { id, window, mapped: false, pid, restore: None });
    }

    pub fn remove_toplevel(&mut self, is_it: impl Fn(&Toplevel) -> bool) {
        let Some(index) = self.toplevels.iter().position(is_it) else { return };
        let had_parent = self.x11_parent(&self.toplevels[index].window).is_some();
        let entry = self.toplevels.remove(index);
        if entry.mapped {
            self.space.unmap_elem(&entry.window);
            // A closed menu does not change which window is in front.
            if !had_parent {
                self.focus_top();
            }
        }
    }

    fn place_popup(&self, popup: &PopupSurface, positioner: PositionerState) {
        let kind = PopupKind::Xdg(popup.clone());
        let mut geometry = positioner.get_geometry();
        if let Ok(root) = find_popup_root_surface(&kind)
            && let Some(window) = self
                .space
                .elements()
                .find(|w| w.toplevel().is_some_and(|t| *t.wl_surface() == root))
            && let Some(location) = self.space.element_location(window)
        {
            // Keep the popup on the output. The target is relative to its parent.
            let mut target = Rectangle::from_size(self.size);
            target.loc -= location + get_popup_toplevel_coords(&kind);
            geometry = positioner.get_unconstrained_geometry(target);
        }
        popup.with_pending_state(|state| {
            state.geometry = geometry;
            state.positioner = positioner;
        });
    }

    // Input

    fn surface_under(
        &self,
        point: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let (window, location) = self.space.element_under(point)?;
        let (surface, offset) =
            window.surface_under(point - location.to_f64(), WindowSurfaceType::ALL)?;
        Some((surface, (offset + location).to_f64()))
    }

    pub fn pointer_move(&mut self, x: f64, y: f64) -> Result<()> {
        ensure!(
            (0.0..self.size.w as f64).contains(&x) && (0.0..self.size.h as f64).contains(&y),
            "({x}, {y}) is outside the {}x{} screen",
            self.size.w,
            self.size.h
        );
        let location = Point::from((x, y));
        let event =
            MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time: self.time() };
        let focus = self.surface_under(location);
        let pointer = self.seat.get_pointer().unwrap();
        pointer.motion(self, focus, &event);
        pointer.frame(self);
        Ok(())
    }

    pub fn pointer_button(&mut self, button: u32, pressed: bool) {
        let pointer = self.seat.get_pointer().unwrap();
        // Click to focus, unless an open menu or a drag owns the pointer.
        if pressed && !pointer.is_grabbed() {
            let window =
                self.space.element_under(pointer.current_location()).map(|(w, _)| w.clone());
            // X11 menus work without focus.
            if window.as_ref().is_none_or(|window| self.x11_parent(window).is_none()) {
                self.focus(window);
            }
        }
        let event = ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: self.time(),
            button,
            state: if pressed { ButtonState::Pressed } else { ButtonState::Released },
        };
        pointer.button(self, &event);
        pointer.frame(self);
    }

    /// Scrolls by wheel notches. Positive values scroll right and down.
    pub fn scroll(&mut self, horizontal: i32, vertical: i32) {
        let mut frame = AxisFrame::new(self.time()).source(AxisSource::Wheel);
        for (axis, notches) in [(Axis::Horizontal, horizontal), (Axis::Vertical, vertical)] {
            if notches != 0 {
                frame = frame
                    .value(axis, notches as f64 * 15.0)
                    .v120(axis, notches.saturating_mul(120));
            }
        }
        let pointer = self.seat.get_pointer().unwrap();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    fn key(&mut self, code: Keycode, state: KeyState) {
        let time = self.time();
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.input::<(), _>(
            self,
            code,
            state,
            SERIAL_COUNTER.next_serial(),
            time,
            |_, _, _| FilterResult::Forward,
        );
    }

    fn ensure_keyboard_focus(&self) -> Result<()> {
        let focused = self.seat.get_keyboard().unwrap().current_focus().is_some();
        ensure!(focused, "no window has keyboard focus");
        Ok(())
    }

    pub fn press_chord(&mut self, chord: &str) -> Result<()> {
        self.ensure_keyboard_focus()?;
        let codes = self.keys.chord(chord)?;
        for code in &codes {
            self.key(*code, KeyState::Pressed);
        }
        for code in codes.iter().rev() {
            self.key(*code, KeyState::Released);
        }
        Ok(())
    }

    pub fn type_text(&mut self, text: &str) -> Result<()> {
        self.ensure_keyboard_focus()?;
        let shift = self.keys.shift();
        for Key { code, shift: shifted } in self.keys.text(text)? {
            if shifted {
                self.key(shift, KeyState::Pressed);
            }
            self.key(code, KeyState::Pressed);
            self.key(code, KeyState::Released);
            if shifted {
                self.key(shift, KeyState::Released);
            }
        }
        Ok(())
    }

    // Output

    pub fn screenshot(&mut self) -> Result<Screenshot> {
        let pixels = self.renderer.draw(&self.output, &self.space)?;
        let rgb = pixels.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
        Ok(Screenshot { width: self.size.w as u32, height: self.size.h as u32, rgb })
    }
}

fn has_gpu_buffer(surface: &WlSurface) -> bool {
    let is_dmabuf = |buffer: &WlBuffer| get_dmabuf(buffer).is_ok();
    with_renderer_surface_state(surface, |state| state.buffer().is_some_and(|b| is_dmabuf(b)))
        .unwrap_or(false)
}

// Protocol handlers

#[derive(Default)]
pub(crate) struct ClientState {
    compositor: CompositorClientState,
}
impl ClientData for ClientState {}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        match client.get_data::<XWaylandClientData>() {
            Some(data) => &data.compositor_state,
            None => &client.get_data::<ClientState>().unwrap().compositor,
        }
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, |state, _, surface| state.wait_for_gpu(surface));
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        if is_sync_subsurface(surface) {
            return;
        }
        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
            && let Err(error) = popup.send_configure()
        {
            tracing::warn!("could not configure a popup: {error}");
        }
        self.map_or_configure(surface);
        // A subsurface or popup changes the bounds of the window it belongs to.
        let root = self.root_surface(surface.clone());
        if let Some(window) =
            self.space.elements().find(|w| w.wl_surface().is_some_and(|surface| *surface == root))
        {
            window.on_commit();
        }
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| state.bounds = Some(self.size));
        let client = surface.wl_surface().client();
        let credentials = client.and_then(|c| c.get_credentials(&self.display).ok());
        let pid = credentials.and_then(|c| c.pid.try_into().ok());
        self.add_toplevel(Window::new_wayland_window(surface), pid);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.remove_toplevel(|t| t.window.toplevel() == Some(&surface));
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.place_popup(&surface, positioner);
        if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::warn!("could not track a popup: {error}");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        self.place_popup(&surface, positioner);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, _seat: WlSeat, serial: Serial) {
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let seat = self.seat.clone();
        let grab = match self.popups.grab_popup(KeyboardFocus::Wayland(root), kind, &seat, serial) {
            Ok(grab) => grab,
            Err(error) => {
                tracing::debug!("popup grab refused: {error}");
                return;
            }
        };
        let keyboard = seat.get_keyboard().unwrap();
        keyboard.set_focus(self, grab.current_grab(), serial);
        keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        let pointer = seat.get_pointer().unwrap();
        pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        self.popup_grab = Some(grab);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.fill_output(&surface, xdg_toplevel::State::Maximized, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.fill_output(&surface, xdg_toplevel::State::Maximized, false);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        self.fill_output(&surface, xdg_toplevel::State::Fullscreen, true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.fill_output(&surface, xdg_toplevel::State::Fullscreen, false);
    }
}

impl XdgDecorationHandler for State {
    // Server-side mode with nothing drawn: screenshots show only the app.
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel
            .with_pending_state(|state| state.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        self.new_decoration(toplevel);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.new_decoration(toplevel);
    }
}

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&KeyboardFocus>) {
        // Only the focused client may use the clipboard.
        let client = focused.and_then(|f| self.display.get_client(f.surface().id()).ok());
        set_data_device_focus(&self.display, seat, client.clone());
        set_primary_focus(&self.display, seat, client);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device
    }
}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection
    }
}

impl SelectionHandler for State {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        target: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        self.offer_to_x11(target, source.map(|source| source.mime_types()));
    }

    // Only X11 apps set a selection through the compositor.
    fn send_selection(
        &mut self,
        target: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _: &(),
    ) {
        self.read_from_x11(target, mime_type, fd);
    }
}

impl ClientDndGrabHandler for State {}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl OutputHandler for State {}

delegate_compositor!(State);
delegate_data_device!(State);
delegate_output!(State);
delegate_primary_selection!(State);
delegate_seat!(State);
delegate_shm!(State);
delegate_single_pixel_buffer!(State);
delegate_viewporter!(State);
delegate_xdg_decoration!(State);
delegate_xdg_shell!(State);
