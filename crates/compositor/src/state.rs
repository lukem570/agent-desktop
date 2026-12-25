//! Compositor state and the Wayland protocol handlers.

use std::{os::fd::OwnedFd, time::Instant};

use anyhow::{Context, Result, anyhow, ensure};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::{Axis, AxisSource, ButtonState, KeyState},
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            element::surface::WaylandSurfaceRenderElement,
            pixman::PixmanRenderer,
            utils::{on_commit_buffer_handler, with_renderer_surface_state},
        },
    },
    delegate_compositor, delegate_data_device, delegate_output, delegate_primary_selection,
    delegate_seat, delegate_shm, delegate_single_pixel_buffer, delegate_viewporter,
    delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{
        PopupGrab, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, Space, Window,
        WindowSurfaceType, find_popup_root_surface, get_popup_toplevel_coords,
        utils::bbox_from_surface_tree,
    },
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, Keycode, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, CursorImageStatus, Focus, MotionEvent},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::LoopSignal,
        pixman,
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
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, get_parent,
            is_sync_subsurface, with_states,
        },
        output::{OutputHandler, OutputManagerState},
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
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
};

use crate::{
    Config, PopupInfo, Screenshot, WindowInfo,
    keys::{Key, KeyTable, LAYOUT},
};

/// A toplevel window, from the moment the client creates it.
struct Toplevel {
    id: u64,
    window: Window,
    /// Set once the client has attached its first buffer.
    mapped: bool,
}

pub(crate) struct State {
    pub display: DisplayHandle,
    pub signal: LoopSignal,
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

    seat: Seat<Self>,
    output: Output,
    size: Size<i32, Logical>,
    space: Space<Window>,
    popups: PopupManager,
    /// The grab of the open menu, if there is one.
    popup_grab: Option<PopupGrab<Self>>,
    toplevels: Vec<Toplevel>,
    next_id: u64,

    renderer: PixmanRenderer,
    keys: KeyTable,
}

impl State {
    pub fn new(display: DisplayHandle, signal: LoopSignal, config: &Config) -> Result<Self> {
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
            },
        );
        let mode = Mode { size: (size.w, size.h).into(), refresh: 60_000 };
        output.change_current_state(Some(mode), Some(Transform::Normal), None, Some((0, 0).into()));
        output.set_preferred(mode);
        output.create_global::<Self>(&display);
        let mut space = Space::default();
        space.map_output(&output, (0, 0));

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
            renderer: PixmanRenderer::new().context("could not create the renderer")?,
            keys: KeyTable::new()?,
            display,
            signal,
        })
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
        match grab.current_grab().filter(|root| root.is_alive()) {
            Some(root) => keyboard.set_focus(self, Some(root), SERIAL_COUNTER.next_serial()),
            None => self.focus_top(),
        }
    }

    // Windows

    pub fn windows(&self) -> Vec<WindowInfo> {
        let focus = self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus());
        let focus = focus.map(|surface| self.root_surface(surface));
        // `Space` orders its elements bottom to top. Report the top one first.
        self.space
            .elements()
            .rev()
            .filter_map(|window| {
                let entry = self.toplevels.iter().find(|t| t.mapped && t.window == *window)?;
                let surface = window.toplevel()?.wl_surface();
                let geometry = self.space.element_geometry(window)?;
                let (title, app_id) = with_states(surface, |states| {
                    let data =
                        states.data_map.get::<XdgToplevelSurfaceData>().unwrap().lock().unwrap();
                    (data.title.clone(), data.app_id.clone())
                });
                let client = surface.client();
                let credentials = client.and_then(|c| c.get_credentials(&self.display).ok());
                let popups = PopupManager::popups_for_surface(surface).map(|(popup, location)| {
                    let location = geometry.loc + location;
                    let mut size = popup.geometry().size;
                    if size.is_empty() {
                        // The client did not declare a geometry, so all of it counts.
                        size = bbox_from_surface_tree(popup.wl_surface(), (0, 0)).size;
                    }
                    PopupInfo { x: location.x, y: location.y, width: size.w, height: size.h }
                });
                Some(WindowInfo {
                    popups: popups.collect(),
                    id: entry.id,
                    title: title.unwrap_or_default(),
                    app_id: app_id.unwrap_or_default(),
                    x: geometry.loc.x,
                    y: geometry.loc.y,
                    width: geometry.size.w,
                    height: geometry.size.h,
                    focused: focus.as_ref() == Some(surface),
                    pid: credentials.and_then(|c| c.pid.try_into().ok()),
                })
            })
            .collect()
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
        self.window(id)?.toplevel().unwrap().send_close();
        Ok(())
    }

    pub fn resize_window(&mut self, id: u64, width: u32, height: u32) -> Result<()> {
        ensure!(
            (1..=crate::MAX_SIZE).contains(&width) && (1..=crate::MAX_SIZE).contains(&height),
            "window size must be from 1 to {} pixels per side",
            crate::MAX_SIZE
        );
        let window = self.window(id)?;
        let toplevel = window.toplevel().unwrap();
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
        let surface = window.and_then(|w| w.toplevel().map(|t| t.wl_surface().clone()));
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(self, surface, SERIAL_COUNTER.next_serial());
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

    fn map_or_configure(&mut self, surface: &WlSurface) {
        let Some(index) = self
            .toplevels
            .iter()
            .position(|t| t.window.toplevel().is_some_and(|t| t.wl_surface() == surface))
        else {
            return;
        };
        let entry = &mut self.toplevels[index];
        entry.window.on_commit();
        let toplevel = entry.window.toplevel().unwrap();
        if !toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
            return;
        }

        let has_buffer =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        let window = entry.window.clone();
        if has_buffer && !entry.mapped {
            entry.mapped = true;
            let size = window.geometry().size;
            let x = ((self.size.w - size.w) / 2).max(0);
            let y = ((self.size.h - size.h) / 2).max(0);
            self.space.map_element(window.clone(), (x, y), true);
            self.focus(Some(window));
        } else if !has_buffer && entry.mapped {
            entry.mapped = false;
            self.space.unmap_elem(&window);
            self.focus_top();
        }
    }

    fn focus_top(&mut self) {
        let top = self.space.elements().next_back().cloned();
        self.focus(top);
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
            self.focus(window);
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
        let size = (self.size.w, self.size.h);
        let mut image: pixman::Image<'static, 'static> =
            self.renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        let mut target = self.renderer.bind(&mut image)?;
        let mut damage = OutputDamageTracker::from_output(&self.output);
        smithay::desktop::space::render_output::<
            _,
            WaylandSurfaceRenderElement<PixmanRenderer>,
            _,
            _,
        >(
            &self.output,
            &mut self.renderer,
            &mut target,
            1.0,
            0,
            [&self.space],
            &[],
            &mut damage,
            [0.15, 0.15, 0.15, 1.0],
        )
        .map_err(|error| anyhow!("rendering failed: {error}"))?;

        let region = Rectangle::from_size(size.into());
        let mapping = self.renderer.copy_framebuffer(&target, region, Fourcc::Argb8888)?;
        let pixels = self.renderer.map_texture(&mapping)?;
        // ARGB8888 is stored as B, G, R, A in memory.
        let rgb = pixels.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
        Ok(Screenshot { width: size.0 as u32, height: size.1 as u32, rgb })
    }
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
        &client.get_data::<ClientState>().unwrap().compositor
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
            self.space.elements().find(|w| w.toplevel().is_some_and(|t| *t.wl_surface() == root))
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
        let id = self.next_id;
        self.next_id += 1;
        self.toplevels.push(Toplevel {
            id,
            window: Window::new_wayland_window(surface),
            mapped: false,
        });
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let Some(index) = self.toplevels.iter().position(|t| t.window.toplevel() == Some(&surface))
        else {
            return;
        };
        let entry = self.toplevels.remove(index);
        if entry.mapped {
            self.space.unmap_elem(&entry.window);
            self.focus_top();
        }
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
        let grab = match self.popups.grab_popup(root, kind, &seat, serial) {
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
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        // Only the focused client may use the clipboard.
        let client = focused.and_then(|surface| self.display.get_client(surface.id()).ok());
        set_data_device_focus(&self.display, seat, client.clone());
        set_primary_focus(&self.display, seat, client);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}
}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection
    }
}

impl SelectionHandler for State {
    type SelectionUserData = ();
}

impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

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
