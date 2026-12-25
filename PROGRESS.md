# agent-desktop progress

Author: Luke
Date: 2026-12-25

## Definitions

| Term | Definition |
|---|---|
| AccessKit | A Rust library that sends the widget tree of a custom-drawn app to AT-SPI. |
| AT-SPI | Assistive Technology Service Provider Interface. The Linux D-Bus interface that describes an app's widgets. |
| Custom-drawn app | An app that draws its whole window as one image, without toolkit widgets. Examples: games, canvas apps and some egui apps. |
| dconf | The database in which GNOME stores settings. |
| `linux-dmabuf` | The Wayland protocol with which apps share images in GPU memory. |
| OCR | Optical character recognition. It finds text in an image. |
| Portal | A D-Bus service that shows dialogs, such as a file chooser, for an app. |
| XWayland | An X server that shows X11 apps on a Wayland compositor. |

## Abstract

These sections list the work on agent-desktop. A checked box marks finished work.

| Item | Description |
|---|---|
| Basic compositor | Shows, captures and controls app windows. |
| Isolation | Separates apps from the user's session and files. |
| Accessibility | Finds and operates widgets by role and name. |
| Custom-drawn apps | Finds text and controls in the screen image when an app has no widget tree. |
| Waiting | Replaces repeated screenshots with calls that wait for a condition. |
| X11 apps | Runs apps that do not support Wayland. |
| GPU apps | Shows apps that draw with OpenGL or Vulkan. |
| Later | Lists work that has no planned order. |

## Basic compositor

- [x] Headless screen drawn on the CPU
- [x] Windows, menus, subsurfaces, maximize and fullscreen
- [x] Keyboard, pointer buttons, wheel and drag
- [x] Clipboard between apps on the virtual screen
- [x] Screenshots as PNG
- [x] MCP server that starts apps and reads their output
- [x] Agent skill
- [x] Tests with a real Wayland client

Checked by hand with a GTK 4 app and KWrite (Qt 6). Firefox and VS Code (Electron) start and take input. Tauri and SDL apps are not checked.

## Isolation

- [x] Private D-Bus session for each server, without `dbus-run-session`
- [x] Private `XDG_RUNTIME_DIR`
- [x] Option for temporary config, data, state and cache directories (`--temp-settings`)
- [x] Copy of the theme settings in the temporary config directory
- [x] No access to the user's sound and notifications
- [x] Optional `bwrap` sandbox for files and network (`--sandbox`)
- [x] Test that a single-instance app opens on the virtual screen while another copy runs
- [x] Copy of the theme settings that GNOME stores in dconf
- [x] Portals for sandboxed apps, including file dialogs
- [x] Deletion of directories left by a server that was killed

Checked by hand: a file dialog of the KDE portal opens in the sandbox.

## Accessibility

- [x] AT-SPI registry on the private D-Bus session
- [x] AT-SPI for sandboxed apps
- [x] Accessibility support in GTK, Qt, Firefox and Chromium apps
- [x] Tool that returns the widget tree with role, name, state and position (`list_widgets`)
- [x] Widget positions as screen positions, including widgets in open menus
- [x] Tool that clicks a widget by role and name (`click_widget`)
- [x] Tool that sets the text of a widget (`set_widget_text`)
- [x] Error for apps without a widget tree, with the names of the tools for custom-drawn apps
- [x] Scrolling a widget into view before it is used
- [x] Number and range of sliders and similar widgets in `list_widgets`
- [x] Tool that sets the number of a widget (`set_widget_value`)
- [x] Tests with GTK 4, Qt 6 and Chromium (Qt WebEngine) apps

Checked by hand with KWrite, Firefox and VS Code.

VS Code menus do not report entries that are out of view. Use `scroll` to show these entries.

## Custom-drawn apps

These tools use the screen image, so they do not need AT-SPI.

- [x] Detection of apps with no widget tree, or a tree with only a window frame
- [x] Comparison of OCR engines on small and light-on-dark text
- [x] Tool that returns the text on the screen with positions (`read_text`)
- [x] Tool that clicks text, with an error if the text occurs more than once (`click_text`)
- [x] Detection of icons and boxes by their edges
- [x] Numbered marks on each widget, text, box and icon (`mark_screen`)
- [x] Tool that clicks a mark by its number (`click_mark`)
- [x] Tool that finds a given image, such as an icon file, on the screen (`find_image`)
- [x] Screenshots of one window or region, with an option to enlarge them
- [x] OCR text and AT-SPI widgets in the same format, with the source of each item
- [x] Widgets of apps that use AccessKit
- [x] Instructions in the skill for adding AccessKit to an app
- [x] Tests with an app that draws its own text and buttons into one buffer
- [x] Test with an AccessKit app (`crates/accesskit-app`)
- [x] Correction of `x` and `X`, `0` and `O`, and `0` and `8`, by height, shape and neighboring letters
- [x] Finding images at half to three times their size

Checked by hand with an egui app, KWrite and VS Code.

OCR comparison on 24 generated images with text of 10 to 16 pixels:

| Engine | Phrases without an error |
|---|---|
| Tesseract, image not prepared | 62% |
| `ocrs`, best size | 74% |
| Tesseract, two prepared images | 93% |
| Tesseract, two prepared images, corrected letters | 96% |

On 24 other images with more digits and capital letters, the correction raised the result from 82% to 88%.

## Waiting

- [x] `wait_for_window`, with a title or app id and a timeout
- [x] `wait_for_idle`, which returns when the screen stops changing
- [x] `wait_for_exit`, which returns the exit status of an app
- [x] `wait_for_widget`
- [x] `wait_for_text`
- [x] Early return with the app output if the app exits during a wait
- [x] Option of input tools that waits and returns a screenshot (`screenshot`)
- [x] Waiting until a window, widget or text disappears (`gone`)
- [x] Waiting until a widget is enabled (`enabled`)
- [x] Blinking block cursors and focus marks do not count as a change in `wait_for_idle`

Checked by hand with KWrite and VS Code. The tests use a GTK 4 app that opens late.

## X11 apps

- [x] X server for each virtual screen, with its own display number (XWayland)
- [x] Windows, menus, focus, maximize and fullscreen
- [x] Keyboard, pointer, screenshots and widgets
- [x] Clipboard between X11 and Wayland apps
- [x] X11 apps in the sandbox
- [x] New X server after a crash
- [x] Choice of X11 for apps that support both, with `env` in `launch_app`

The tests use a Tk app and a Qt 6 app.

## GPU apps

- [x] Images in GPU memory (`linux-dmabuf`) from OpenGL and Vulkan apps
- [x] The same for X11 apps
- [x] Screen drawn on the GPU, or on the CPU if no GPU works
- [x] Screenshots only of images that the GPU has finished
- [x] Option that gives sandboxed apps the GPU (`--allow-gpu`)
- [x] Option that turns off GPU support (`--no-gpu`)
- [ ] Check with AMD and Intel GPUs
- [ ] GPU tests in CI

Checked by hand on an NVIDIA GPU with `es2gears`, `glxgears`, `vkcube`, Firefox and VS Code. The tests use a GTK 4 app. They pass without a check on computers that have no GPU.

## Later

- [ ] A B testing to reduce cost and token usage
- [ ] Evaluating agent performance on a suite of test applications
- [ ] Cursor in screenshots
- [ ] Image comparison between two screenshots
- [ ] Characters outside the US keyboard layout
- [ ] Moving windows, by tool and by title bar drag
- [ ] Held keys and key repeat
- [ ] Touch input
- [ ] Output scale and screen resize while running
- [ ] Several virtual screens in one server
- [ ] Video recording
