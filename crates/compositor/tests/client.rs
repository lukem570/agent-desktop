//! Runs a small real Wayland client against the compositor.

use std::{
    env,
    io::Write,
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use agent_desktop_compositor::{Button, Compositor, Config, PopupInfo};
use rustix::fs::{MemfdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard,
        wl_pointer, wl_pointer::WlPointer, wl_registry, wl_registry::WlRegistry, wl_seat,
        wl_seat::WlSeat, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
    },
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::XdgPopup, xdg_positioner::XdgPositioner, xdg_surface, xdg_surface::XdgSurface,
    xdg_toplevel, xdg_toplevel::XdgToplevel, xdg_wm_base, xdg_wm_base::XdgWmBase,
};

const SCREEN: Config = Config { width: 400, height: 300, x11: false, gpu: false };
const WINDOW: (i32, i32) = (200, 100);
const COLOR: [u8; 3] = [200, 30, 60];
const BACKGROUND: [u8; 3] = [38, 38, 38];

/// Events that the client received.
#[derive(Default)]
struct Client {
    configured: bool,
    closed: bool,
    size: (i32, i32),
    /// Key code and whether it was pressed.
    keys: Vec<(u32, bool)>,
    motion: Option<(f64, f64)>,
    buttons: Vec<(u32, bool)>,
    scroll: f64,
    /// Serial of the last button event. A menu needs it to take a grab.
    serial: u32,
}

struct TestWindow {
    queue: EventQueue<Client>,
    client: Client,
    shm: WlShm,
    seat: WlSeat,
    wl_compositor: WlCompositor,
    wm_base: XdgWmBase,
    xdg_surface: XdgSurface,
}

impl TestWindow {
    fn open(compositor: &Compositor) -> Self {
        let runtime_dir = env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR must be set");
        let path = Path::new(&runtime_dir).join(compositor.socket_name());
        let connection = Connection::from_socket(UnixStream::connect(path).unwrap()).unwrap();
        let (globals, queue) = registry_queue_init::<Client>(&connection).unwrap();
        let qh = queue.handle();

        let wl_compositor: WlCompositor = globals.bind(&qh, 1..=6, ()).unwrap();
        let shm: WlShm = globals.bind(&qh, 1..=1, ()).unwrap();
        let wm_base: XdgWmBase = globals.bind(&qh, 1..=5, ()).unwrap();
        let seat: WlSeat = globals.bind(&qh, 5..=9, ()).unwrap();
        seat.get_keyboard(&qh, ());
        seat.get_pointer(&qh, ());

        let surface = wl_compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_title("Test window".into());
        toplevel.set_app_id("test.client".into());
        surface.commit();

        let mut window = Self {
            queue,
            client: Client::default(),
            shm,
            seat,
            wl_compositor,
            wm_base,
            xdg_surface,
        };
        window.draw(&surface, WINDOW);
        window
    }

    /// Waits for the surface to be configured, then fills it with `COLOR`.
    fn draw(&mut self, surface: &WlSurface, (width, height): (i32, i32)) {
        self.client.configured = false;
        while !self.client.configured {
            self.queue.blocking_dispatch(&mut self.client).unwrap();
        }
        let qh = self.queue.handle();
        let pixel = [COLOR[2], COLOR[1], COLOR[0], 255];
        let mut file = std::fs::File::from(memfd_create("pixels", MemfdFlags::CLOEXEC).unwrap());
        file.write_all(&pixel.repeat((width * height) as usize)).unwrap();
        let pool = self.shm.create_pool(file.as_fd(), width * height * 4, &qh, ());
        let format = wl_shm::Format::Xrgb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width, height);
        surface.commit();
        self.sync();
    }

    /// Opens a menu below the window. The client must have received a click.
    fn open_menu(&mut self) -> (XdgPopup, XdgSurface) {
        let qh = self.queue.handle();
        let positioner = self.wm_base.create_positioner(&qh, ());
        positioner.set_size(50, 40);
        positioner.set_anchor_rect(0, WINDOW.1, 1, 1);
        let surface = self.wl_compositor.create_surface(&qh, ());
        let xdg_surface = self.wm_base.get_xdg_surface(&surface, &qh, ());
        let popup = xdg_surface.get_popup(Some(&self.xdg_surface), &positioner, &qh, ());
        popup.grab(&self.seat, self.client.serial);
        surface.commit();
        self.draw(&surface, (50, 40));
        (popup, xdg_surface)
    }

    /// Receives everything that the compositor has sent so far.
    fn sync(&mut self) -> &Client {
        self.queue.roundtrip(&mut self.client).unwrap();
        &self.client
    }
}

#[test]
fn shows_a_window() {
    let compositor = Compositor::start(SCREEN).unwrap();
    assert!(compositor.windows().unwrap().is_empty());
    assert_eq!(compositor.screenshot().unwrap().pixel(200, 150), BACKGROUND);

    let window = TestWindow::open(&compositor);
    let windows = compositor.windows().unwrap();
    assert_eq!(windows.len(), 1);
    let info = &windows[0];
    assert_eq!((info.title.as_str(), info.app_id.as_str()), ("Test window", "test.client"));
    assert_eq!((info.x, info.y, info.width, info.height), (100, 100, WINDOW.0, WINDOW.1));
    assert!(info.focused);
    assert_eq!(info.pid, Some(std::process::id()));

    let screenshot = compositor.screenshot().unwrap();
    assert_eq!((screenshot.width, screenshot.height), (SCREEN.width, SCREEN.height));
    // Both sides of the top left and bottom right corners.
    assert_eq!(screenshot.pixel(100, 100), COLOR);
    assert_eq!(screenshot.pixel(99, 99), BACKGROUND);
    assert_eq!(screenshot.pixel(299, 199), COLOR);
    assert_eq!(screenshot.pixel(300, 200), BACKGROUND);
    assert!(screenshot.to_png().unwrap().starts_with(b"\x89PNG"));

    drop(window);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !compositor.windows().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the window of a disconnected client stayed open");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn sends_keyboard_input() {
    let compositor = Compositor::start(SCREEN).unwrap();
    assert!(compositor.type_text("a").is_err(), "typing without a focused window must fail");
    let mut window = TestWindow::open(&compositor);

    compositor.type_text("aB").unwrap();
    // Codes from input-event-codes.h: KEY_A 30, KEY_B 48, KEY_LEFTSHIFT 42.
    let typed = [(30, true), (30, false), (42, true), (48, true), (48, false), (42, false)];
    assert_eq!(window.sync().keys, typed);

    window.client.keys.clear();
    compositor.press_key("ctrl+s").unwrap();
    // KEY_LEFTCTRL 29, KEY_S 31.
    assert_eq!(window.sync().keys, [(29, true), (31, true), (31, false), (29, false)]);

    window.client.keys.clear();
    assert!(compositor.type_text("a\u{e9}").is_err());
    assert!(window.sync().keys.is_empty(), "rejected text must not be typed in part");
}

#[test]
fn sends_pointer_input() {
    let compositor = Compositor::start(SCREEN).unwrap();
    let mut window = TestWindow::open(&compositor);

    compositor.click(110.0, 120.0, Button::Right, 1).unwrap();
    compositor.scroll(110.0, 120.0, 0, 2).unwrap();
    let client = window.sync();
    assert_eq!(client.motion, Some((10.0, 20.0)));
    assert_eq!(client.buttons, [(0x111, true), (0x111, false)]);
    assert!(client.scroll > 0.0);

    window.client.buttons.clear();
    compositor.drag((110.0, 110.0), (250.0, 180.0)).unwrap();
    let client = window.sync();
    assert_eq!(client.buttons, [(0x110, true), (0x110, false)]);
    assert_eq!(client.motion, Some((150.0, 80.0)));

    assert!(compositor.move_pointer(400.0, 0.0).is_err());
    assert!(compositor.move_pointer(f64::NAN, 0.0).is_err());
}

#[test]
fn controls_windows() {
    let compositor = Compositor::start(SCREEN).unwrap();
    let mut first = TestWindow::open(&compositor);
    let _second = TestWindow::open(&compositor);

    let windows = compositor.windows().unwrap();
    assert!(windows[0].focused && !windows[1].focused);
    let id = windows[1].id;
    compositor.focus_window(id).unwrap();
    let windows = compositor.windows().unwrap();
    assert_eq!(windows[0].id, id);
    assert!(windows[0].focused && !windows[1].focused);

    // Clicking the background removes the focus.
    compositor.click(5.0, 5.0, Button::Left, 1).unwrap();
    assert!(compositor.windows().unwrap().iter().all(|window| !window.focused));

    compositor.resize_window(id, 320, 240).unwrap();
    assert_eq!(first.sync().size, (320, 240));
    compositor.close_window(id).unwrap();
    assert!(first.sync().closed);
    assert!(compositor.close_window(999).is_err());
}

#[test]
fn menu_returns_the_focus_when_it_closes() {
    let compositor = Compositor::start(SCREEN).unwrap();
    let mut window = TestWindow::open(&compositor);
    compositor.click(110.0, 110.0, Button::Left, 1).unwrap();
    window.sync();

    let (popup, xdg_surface) = window.open_menu();
    // The menu is centered on its anchor, the bottom left corner of the window.
    assert_eq!(compositor.screenshot().unwrap().pixel(90, 210), COLOR);
    let info = &compositor.windows().unwrap()[0];
    assert!(info.focused);
    assert_eq!(info.popups, [PopupInfo { x: 75, y: 180, width: 50, height: 40 }]);

    popup.destroy();
    xdg_surface.destroy();
    window.sync();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(compositor.screenshot().unwrap().pixel(90, 210), BACKGROUND);
    assert!(compositor.windows().unwrap()[0].focused);
    window.client.keys.clear();
    compositor.type_text("a").unwrap();
    assert_eq!(window.sync().keys, [(30, true), (30, false)]);
}

#[test]
fn rejects_bad_screen_sizes() {
    assert!(Compositor::start(Config { width: 0, ..SCREEN }).is_err());
    assert!(Compositor::start(Config { height: 100_000, ..SCREEN }).is_err());
}

impl Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Implements `Dispatch` with a short handler for one interface.
macro_rules! on_event {
    ($proxy:ty, $event:path, |$client:ident, $object:ident, $e:ident| $body:expr) => {
        impl Dispatch<$proxy, ()> for Client {
            fn event(
                $client: &mut Self,
                $object: &$proxy,
                $e: $event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                $body
            }
        }
    };
}

on_event!(XdgWmBase, xdg_wm_base::Event, |_client, base, event| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        base.pong(serial);
    }
});
on_event!(XdgSurface, xdg_surface::Event, |client, surface, event| {
    if let xdg_surface::Event::Configure { serial } = event {
        surface.ack_configure(serial);
        client.configured = true;
    }
});
on_event!(XdgToplevel, xdg_toplevel::Event, |client, _toplevel, event| match event {
    xdg_toplevel::Event::Configure { width, height, .. } => client.size = (width, height),
    xdg_toplevel::Event::Close => client.closed = true,
    _ => {}
});
on_event!(WlKeyboard, wl_keyboard::Event, |client, _keyboard, event| {
    if let wl_keyboard::Event::Key { key, state, .. } = event {
        client.keys.push((key, state == WEnum::Value(wl_keyboard::KeyState::Pressed)));
    }
});
on_event!(WlPointer, wl_pointer::Event, |client, _pointer, event| match event {
    wl_pointer::Event::Enter { surface_x, surface_y, .. }
    | wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
        client.motion = Some((surface_x, surface_y));
    }
    wl_pointer::Event::Button { serial, button, state, .. } => {
        client.serial = serial;
        client.buttons.push((button, state == WEnum::Value(wl_pointer::ButtonState::Pressed)));
    }
    wl_pointer::Event::Axis { value, .. } => client.scroll += value,
    _ => {}
});
delegate_noop!(Client: ignore XdgPopup);
delegate_noop!(Client: XdgPositioner);
on_event!(WlSeat, wl_seat::Event, |_client, _seat, _event| {});
delegate_noop!(Client: WlCompositor);
delegate_noop!(Client: WlShmPool);
delegate_noop!(Client: ignore WlShm);
delegate_noop!(Client: ignore WlBuffer);
delegate_noop!(Client: ignore WlSurface);
