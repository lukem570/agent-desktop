//! A headless Wayland compositor.
//!
//! [`Compositor::start`] runs the compositor on its own thread. Apps connect to
//! [`Compositor::socket_name`]. Nothing is shown on a real display: windows are
//! drawn in memory and read with [`Compositor::screenshot`], and all input comes
//! from the methods of [`Compositor`].

mod gpu;
mod keys;
mod state;
mod x11;

use std::{
    env,
    path::{Path, PathBuf},
    process,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use smithay::reexports::{
    calloop::{
        EventLoop, Interest, Mode, PostAction,
        channel::{self, Event, Sender},
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    wayland_server::{Display, ListeningSocket},
};

use state::{ClientState, State};

/// Largest accepted width or height of the screen or a window.
pub const MAX_SIZE: u32 = 8192;

const FRAME: Duration = Duration::from_millis(16);
/// How often memory of deleted GPU buffers is freed.
const CLEANUP: Duration = Duration::from_secs(1);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// The virtual screen. Its size is in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    /// Whether to start XWayland for X11 apps. Needs the `Xwayland` program.
    pub x11: bool,
    /// Whether apps may use the GPU. Without a usable GPU, this changes nothing.
    pub gpu: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { width: 1280, height: 800, x11: false, gpu: false }
    }
}

/// A visible window. Positions are screen pixels from the top left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub focused: bool,
    /// Whether the app drew the window into GPU memory.
    pub gpu_buffer: bool,
    /// Process id of the app.
    pub pid: Option<u32>,
    /// Open menus and other popups of the window.
    pub popups: Vec<PopupInfo>,
}

/// An open menu, tooltip or similar. Positions are screen pixels from the top left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PopupInfo {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The contents of the virtual screen, three bytes (R, G, B) per pixel.
#[derive(Clone)]
pub struct Screenshot {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

impl Screenshot {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let start = (y as usize * self.width as usize + x as usize) * 3;
        self.rgb[start..start + 3].try_into().unwrap()
    }

    pub fn to_png(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.write_header()?.write_image_data(&self.rgb)?;
        Ok(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    /// Code from the kernel's `input-event-codes.h`.
    fn code(self) -> u32 {
        match self {
            Button::Left => 0x110,
            Button::Right => 0x111,
            Button::Middle => 0x112,
        }
    }
}

type Command = Box<dyn FnOnce(&mut State) + Send>;

/// A running compositor. Dropping it stops the compositor and disconnects its apps.
pub struct Compositor {
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
    socket_name: String,
    config: Config,
    x11_display: Option<u32>,
    uses_gpu: bool,
}

impl Compositor {
    /// Starts a compositor with a socket of its own in `XDG_RUNTIME_DIR`.
    pub fn start(config: Config) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let directory = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("agent-desktop-{}-{number}", process::id());
        Self::start_at(config, &Path::new(&directory).join(name))
    }

    /// Starts a compositor that listens at an absolute socket path.
    pub fn start_at(config: Config, socket: &Path) -> Result<Self> {
        ensure!(
            (1..=MAX_SIZE).contains(&config.width) && (1..=MAX_SIZE).contains(&config.height),
            "screen size must be from 1 to {MAX_SIZE} pixels per side"
        );
        ensure!(socket.is_absolute(), "the socket path must be absolute");
        let socket_name = socket
            .file_name()
            .and_then(|name| name.to_str())
            .context("the socket path has no valid file name")?
            .to_owned();

        let (commands, receiver) = channel::channel::<Command>();
        let (ready, started) = mpsc::channel();
        let path = socket.to_owned();
        let thread =
            thread::Builder::new().name("compositor".into()).spawn(move || {
                match setup(path, &config, receiver) {
                    Ok((mut event_loop, mut state)) => {
                        let x11_display = state.x11.as_ref().map(|x11| x11.display);
                        let _ = ready.send(Ok((x11_display, state.uses_gpu())));
                        let result = event_loop.run(None, &mut state, |state| {
                            if let Err(error) = state.display.flush_clients() {
                                tracing::warn!("could not flush clients: {error}");
                            }
                        });
                        if let Err(error) = result {
                            tracing::error!("compositor stopped: {error}");
                        }
                        state.stop_x11();
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;
        let (x11_display, uses_gpu) =
            started.recv().context("the compositor thread stopped during startup")??;
        Ok(Self { commands, thread: Some(thread), socket_name, config, x11_display, uses_gpu })
    }

    /// File name of the socket: the value of `WAYLAND_DISPLAY` for apps whose
    /// `XDG_RUNTIME_DIR` is the directory of the socket.
    pub fn socket_name(&self) -> &str {
        &self.socket_name
    }

    /// Number of the X11 display: the value of `DISPLAY` without its colon. `None` if
    /// X11 is off or did not start.
    pub fn x11_display(&self) -> Option<u32> {
        self.x11_display
    }

    /// Whether apps can draw on the GPU.
    pub fn uses_gpu(&self) -> bool {
        self.uses_gpu
    }

    pub fn config(&self) -> Config {
        self.config
    }

    /// Runs `f` on the compositor thread and waits for its result.
    fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut State) -> T + Send + 'static,
    ) -> Result<T> {
        let (reply, result) = mpsc::channel();
        self.commands
            .send(Box::new(move |state| {
                let _ = reply.send(f(state));
            }))
            .map_err(|_| anyhow!("the compositor is not running"))?;
        result.recv_timeout(REPLY_TIMEOUT).context("the compositor did not answer")
    }

    /// Visible windows, topmost first.
    pub fn windows(&self) -> Result<Vec<WindowInfo>> {
        self.call(|state| state.windows())
    }

    pub fn screenshot(&self) -> Result<Screenshot> {
        self.call(|state| state.screenshot())?
    }

    /// Raises a window and gives it keyboard focus.
    pub fn focus_window(&self, id: u64) -> Result<()> {
        self.call(move |state| state.focus_window(id))?
    }

    /// Asks a window to close. The app may refuse or show a dialog.
    pub fn close_window(&self, id: u64) -> Result<()> {
        self.call(move |state| state.close_window(id))?
    }

    /// Asks a window to take a size. The app may choose a different one.
    pub fn resize_window(&self, id: u64, width: u32, height: u32) -> Result<()> {
        self.call(move |state| state.resize_window(id, width, height))?
    }

    pub fn move_pointer(&self, x: f64, y: f64) -> Result<()> {
        self.call(move |state| state.pointer_move(x, y))?
    }

    /// Moves the pointer and clicks `count` times.
    pub fn click(&self, x: f64, y: f64, button: Button, count: u32) -> Result<()> {
        self.call(move |state| {
            state.pointer_move(x, y)?;
            for _ in 0..count {
                state.pointer_button(button.code(), true);
                state.pointer_button(button.code(), false);
            }
            Ok(())
        })?
    }

    /// Drags with the left button. Takes about two thirds of a second, because apps need
    /// time to start a drag, and to accept it before the button is released.
    pub fn drag(&self, from: (f64, f64), to: (f64, f64)) -> Result<()> {
        const STEPS: u32 = 10;
        // Check the end point first, so that a bad one cannot leave the button down.
        self.move_pointer(to.0, to.1)?;
        self.move_pointer(from.0, from.1)?;
        self.call(|state| state.pointer_button(Button::Left.code(), true))?;
        for step in 1..=STEPS {
            thread::sleep(FRAME * 2);
            let t = step as f64 / STEPS as f64;
            self.move_pointer(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t)?;
        }
        // Apps look for the place to drop on when the pointer moves. One that is still
        // busy with the start of the drag needs more than the steps above.
        let nudge = if to.0 >= 1.0 { -1.0 } else { 1.0 };
        for step in 1..=STEPS {
            thread::sleep(FRAME * 2);
            self.move_pointer(to.0 + if step % 2 == 1 { nudge } else { 0.0 }, to.1)?;
        }
        thread::sleep(FRAME * 2);
        self.call(|state| state.pointer_button(Button::Left.code(), false))
    }

    /// Scrolls at a position by wheel notches. Positive values scroll right and down.
    pub fn scroll(&self, x: f64, y: f64, horizontal: i32, vertical: i32) -> Result<()> {
        self.call(move |state| {
            state.pointer_move(x, y)?;
            state.scroll(horizontal, vertical);
            Ok(())
        })?
    }

    /// Presses and releases a key or chord, such as `Return` or `ctrl+shift+s`.
    pub fn press_key(&self, chord: &str) -> Result<()> {
        let chord = chord.to_owned();
        self.call(move |state| state.press_chord(&chord))?
    }

    /// Types text into the focused window. Only US layout characters are supported.
    pub fn type_text(&self, text: &str) -> Result<()> {
        let text = text.to_owned();
        self.call(move |state| state.type_text(&text))?
    }
}

impl Compositor {
    /// Stops the compositor and disconnects its apps, like dropping it.
    pub fn stop(&mut self) {
        let _ = self.commands.send(Box::new(|state| state.signal.stop()));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn setup(
    socket_path: PathBuf,
    config: &Config,
    commands: channel::Channel<Command>,
) -> Result<(EventLoop<'static, State>, State)> {
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let handle = event_loop.handle();
    let mut state = State::new(display.handle(), event_loop.get_signal(), handle.clone(), config)?;

    let socket = ListeningSocket::bind_absolute(socket_path.clone()).with_context(|| {
        format!("could not create the Wayland socket {}", socket_path.display())
    })?;
    handle
        .insert_source(Generic::new(socket, Interest::READ, Mode::Level), |_, socket, state| {
            while let Some(stream) = socket.accept()? {
                let client = Arc::new(ClientState::default());
                if let Err(error) = state.display.insert_client(stream, client) {
                    tracing::warn!("could not accept a client: {error}");
                }
            }
            Ok(PostAction::Continue)
        })
        .map_err(|error| anyhow!("{error}"))?;

    handle
        .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state| {
            // SAFETY: the display is owned by this source and is never dropped here.
            unsafe { display.get_mut() }.dispatch_clients(state)?;
            Ok(PostAction::Continue)
        })
        .map_err(|error| anyhow!("{error}"))?;

    handle
        .insert_source(commands, |event, _, state| match event {
            Event::Msg(command) => command(state),
            Event::Closed => state.signal.stop(),
        })
        .map_err(|error| anyhow!("{error}"))?;

    handle
        .insert_source(Timer::from_duration(FRAME), |_, _, state| {
            state.frame();
            TimeoutAction::ToDuration(FRAME)
        })
        .map_err(|error| anyhow!("{error}"))?;

    handle
        .insert_source(Timer::from_duration(CLEANUP), |_, _, state| {
            state.renderer.clean_up();
            TimeoutAction::ToDuration(CLEANUP)
        })
        .map_err(|error| anyhow!("{error}"))?;

    if config.x11
        && let Err(error) = state.start_x11()
    {
        tracing::warn!("X11 apps will not work: could not start Xwayland: {error:#}");
    }

    Ok((event_loop, state))
}
