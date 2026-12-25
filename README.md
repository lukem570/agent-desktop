# agent-desktop

**Let AI agents run, see and use Linux desktop apps, without a single window appearing on your screen.**

agent-desktop gives an agent such as Claude its own invisible Wayland desktop. It can launch the app you are building, look at it, click through it, type into it and read its errors, while you keep working undisturbed.

![KWrite on the virtual screen, with a number on every control](docs/mark-screen.png)

*What an agent gets from `mark_screen`: every control is numbered and ready to click.*

## Why

- **Out of your way.** Windows, mouse and keyboard are all virtual. Your cursor never moves and nothing takes your focus.
- **Works with real apps.** GTK, Qt, Firefox, Electron and egui apps run unmodified, and so do X11 apps.
- **Clicks by name, not by guesswork.** "Click the Save button" works through the accessibility tree, even after the layout changes.
- **Handles custom-drawn apps too.** For games and canvas apps, it reads text and finds buttons in the image itself.
- **Knows when to look.** The agent can wait for a window, a widget or some text to appear or go away, instead of taking screenshot after screenshot.
- **GPU apps included.** OpenGL and Vulkan apps draw on your graphics card, and screenshots show the result.
- **Optional sandbox.** Run apps with read-only files and no network.

## Quick start

You need Linux and Rust 1.88 or newer, plus a few system packages.

**Arch**

```sh
sudo pacman -S --needed at-spi2-core bubblewrap dbus fuse3 libxkbcommon pixman tesseract tesseract-data-eng xorg-xwayland
```

**Debian / Ubuntu**

```sh
sudo apt install at-spi2-core bubblewrap dbus fuse3 libpixman-1-dev libxkbcommon-dev tesseract-ocr xkb-data xwayland
```

**Install it for Claude Code**

Run these from the root of this repository:

```sh
cargo install --path crates/mcp
claude mcp add --scope user agent-desktop -- agent-desktop-mcp --temp-settings

# The skill teaches the agent how to use the tools well
mkdir -p ~/.claude/skills
ln -s "$PWD/skills/agent-desktop" ~/.claude/skills/agent-desktop
```

Then ask for something like:

> Build the app, open it on the virtual desktop, and check that the new settings dialog saves its values.

Just want to try it? Start Claude Code in this repository and approve the `agent-desktop` server. The skill is already linked. That setup runs without `--temp-settings`, so apps use your real settings.

Any other MCP client works as well: `agent-desktop-mcp` speaks MCP over stdin and stdout.

## Tools

| | |
|---|---|
| **Run apps** | `launch_app` `list_apps` `app_output` `stop_app` |
| **Look** | `screenshot` `list_windows` `list_widgets` `read_text` `find_image` `mark_screen` |
| **Click and type** | `click_widget` `set_widget_text` `set_widget_value` `click_text` `click_mark` `click` `drag` `scroll` `move_mouse` `type_text` `press_key` |
| **Wait** | `wait_for_window` `wait_for_widget` `wait_for_text` `wait_for_idle` `wait_for_exit` |
| **Manage windows** | `focus_window` `resize_window` `close_window` |

There are three ways to find things in an app:

1. **Widgets** are the most reliable. They come from the app's own accessibility tree.
2. **Text and marks** work on anything with pixels. Text is read with Tesseract, so a letter can be wrong now and then.
3. **Coordinates** always work, straight from a screenshot.

Every click and typing tool can also wait for the app to react and return a fresh screenshot in the same call. If an app crashes during a wait, the agent gets its output right away.

<details>
<summary><b>Want to test the X11 version of an app?</b></summary>

Apps that support both use Wayland. To switch one to X11, ask the agent to launch it with `GDK_BACKEND=x11` (GTK), `QT_QPA_PLATFORM=xcb` (Qt) or `SDL_VIDEODRIVER=x11` (SDL).

</details>

<details>
<summary><b>An Electron or Chromium app shows no widgets?</b></summary>

Launch it with `--force-renderer-accessibility`.

</details>

## How isolated is it?

Every server gets its own screen, X server, D-Bus session and runtime directory. Sound and notifications never reach your desktop. You choose the rest:

| | Default | `--temp-settings` | `--sandbox` |
|---|---|---|---|
| App settings | ⚠️ yours | temporary | temporary |
| Your files | ⚠️ writable | ⚠️ writable | read-only |
| Network | yes | yes | blocked |
| GPU | yes | yes | blocked |

> [!WARNING]
> By default, apps can change your real settings and files, as if you had started them yourself. Even in the sandbox, apps can still *read* your files.

<details>
<summary><b>All options</b></summary>

| Option | |
|---|---|
| `--size WIDTHxHEIGHT` | Size of the virtual screen, `1280x800` by default |
| `--temp-settings` | Temporary settings that start with a copy of your theme |
| `--sandbox` | Read-only files and no network; includes `--temp-settings` |
| `--allow-write DIR` | Let sandboxed apps write to a directory; can be repeated |
| `--allow-network` | Let sandboxed apps use the network |
| `--allow-gpu` | Let sandboxed apps use the GPU |
| `--no-gpu` | Turn off GPU support, for example to test an app on a computer without a GPU |
| `--ocr-language LANG` | Language of the text on screen, as a Tesseract code; `eng` by default |

Set `RUST_LOG=debug` for more logs, which go to stderr.

</details>

## What doesn't work yet

- Typing characters outside the US keyboard layout, though `set_widget_text` accepts any text in most apps

See [PROGRESS.md](PROGRESS.md) for what is done and what is planned.

## Inside the repository

| | |
|---|---|
| [`crates/compositor`](crates/compositor) | The headless Wayland compositor, built on [Smithay](https://github.com/Smithay/smithay) |
| [`crates/vision`](crates/vision) | Finds text, controls and images in screenshots |
| [`crates/mcp`](crates/mcp) | The MCP server that ties it all together |
| [`crates/accesskit-app`](crates/accesskit-app) | A small app for the tests |
| [`skills/agent-desktop`](skills/agent-desktop) | The skill that teaches agents to use it |

The compositor is also usable on its own as a Rust library:

```rust
use agent_desktop_compositor::{Button, Compositor, Config};

let compositor = Compositor::start(Config { width: 1280, height: 800, x11: false, gpu: false })?;
// Start an app with WAYLAND_DISPLAY set to compositor.socket_name(), then:
compositor.click(100.0, 200.0, Button::Left, 1)?;
compositor.type_text("hello")?;
std::fs::write("screen.png", compositor.screenshot()?.to_png()?)?;
```

### Development

The tests drive real apps, so they also need `dconf` and Python 3 with PyGObject, pycairo, Tk, GTK 4, and PyQt6 or PySide6 with Qt WebEngine and Qt Wayland.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
```

## License

[MIT](LICENSE)
