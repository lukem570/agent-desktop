---
name: agent-desktop
description: Run, see and control a Linux desktop app on an invisible Wayland screen through the agent-desktop MCP tools. Use when developing or testing a GUI app (GTK, Qt, Electron, Tauri, SDL, winit and others) and you need to launch it, take screenshots, click, type, or check that a UI change works, without opening windows on the user's desktop.
---

# agent-desktop

The `agent-desktop` MCP server runs apps on a private virtual screen. The user
does not see the windows, and your input does not move their mouse.

If the tools are missing, tell the user that the MCP server is not connected.
Do not run the app on the user's own display instead.

## Workflow

1. Build the app with Bash, so that build errors are separate from runtime errors.
2. Start it with `launch_app`: `command: "/path/to/app"`, `args: ["--its-flag"]`.
3. Call `wait_for_window`. `launch_app` returns before the window appears. If the
   app crashes instead, the error contains its output.
4. Call `list_widgets` to see the controls, and `screenshot` to see the look.
   Coordinates for all tools are pixels in the screenshot.
5. Do one action. Prefer `click_widget`, `set_widget_text` and `set_widget_value`
   to coordinates.
   If the app has no widgets, use `click_text` or `mark_screen`. Otherwise use
   `click`, `type_text`, `press_key`, `scroll` or `drag`.
   Set `screenshot: true` to wait for the reaction and see it in the same call.
6. Check the result before the next action. If the app needs longer, call
   `wait_for_widget` or `wait_for_text` for what must appear. Set `gone: true` for
   what must disappear, or `enabled: true` for a widget that is still disabled.
7. Read `app_output` for warnings and errors that the window does not show.
8. Call `stop_app`. After a rebuild, stop the old process and launch again.

## Rules

- **Know what the app can change.** The server's instructions say whether apps
  use the user's real settings and files. If they do, do not use the app to
  delete or overwrite anything that you did not create. For clean settings, set
  `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` in
  `env` to temporary directories, or tell the user about `--temp-settings`.
- **In the sandbox, failed writes and network errors are expected.** They are not
  app bugs. If the app needs access, tell the user about `--allow-write DIR` and
  `--allow-network`. Do not run the app outside the sandbox instead.
- **Call the tools one at a time.** Parallel calls can run in any order.
- **Input tools do not wait.** "clicked" means that the click was sent, not that
  the app handled it. With `screenshot: true` they wait until the screen stops
  changing. "the screen did not change" can mean that the app reacts slowly.
- **Do not poll.** Use the `wait_for` tools instead of repeated screenshots or
  `sleep`. Wait for a specific widget or text if you know one. Use
  `wait_for_idle` only if you do not: an app that works without showing it also
  looks idle.
- **If `wait_for_idle` times out,** the error says which area changes. For an
  endless animation, pass a `region` without it.
- **Each app exit ends one wait.** If you expected the exit, call the tool again.
- **Use widgets first.** `click_widget` with `name: "Save"` and `role: "button"`
  finds the widget again on each call, so it works after the layout changes. If
  several widgets match, the error lists them; add a `role` or an `index`.
- **Only visible widgets are listed.** The widget tools scroll to a widget that is
  out of view, so use its name. If it is not found, use `scroll`. Open menus
  with `screenshot: true`, so that their animation has ended.
- **No widget tree** means that the app is still starting or draws its own
  controls. See "Apps that draw their own controls".
- **A widget list does not show looks.** Use a screenshot to check layout, colors
  and overlapping parts.
- A missing name on a button or text box in `list_widgets` is a real
  accessibility bug. Report it if you are developing the app.
- **Do not guess positions.** Take a new screenshot after anything moves or opens.
- Click a text field before `type_text`. Text goes to the focused window.
- `type_text` accepts only characters on a US keyboard. For other characters,
  use `set_widget_text`.
- Prefer keyboard shortcuts to small click targets.

## Apps that draw their own controls

Games, canvas apps and some other apps have no widgets, or only a title bar.
These tools work from the screen image instead:

- `click_text` clicks text such as a button label. If the text occurs more than
  once, the error lists each one; add an `index`.
- `mark_screen` numbers everything that looks clickable, including icons without
  text. Then call `click_mark` with a number. Call `mark_screen` again after the
  screen changes. Not every mark is a control, and some controls have no mark.
- `read_text` returns all text with positions. Use it to check labels and values.
- `find_image` finds an icon from its PNG file, from half to three times its size.
  The colors must be the same.
- `screenshot` with a `region` and `scale: 3` shows small details.

`read_text` can get single letters wrong, for example `0` and `O`, or `x` and
`X`. Check a surprising value in an enlarged screenshot before you report a bug.

If you are developing the app, offer to add AccessKit. It gives the app a widget
tree, which these tools and screen readers can use:

- **egui with eframe:** keep the `accesskit` feature of `eframe` on. It is a
  default feature, so check for `default-features = false`. For a widget drawn
  with a painter, call `response.widget_info(...)` to give it a role and a name.
- **Other winit apps:** add the `accesskit_winit` crate. Create its `Adapter`
  before the window is first shown, pass window events to it, and send a tree
  update when the interface changes. Handle the action requests that it returns.
- **Other languages:** AccessKit has C and Python bindings.

Then check the result with `list_widgets`: each control needs a role and a name.

## Limits

- X11-only apps need the `Xwayland` program. Apps that support both use Wayland.
  To test the X11 version, set `GDK_BACKEND=x11`, `QT_QPA_PLATFORM=xcb` or
  `SDL_VIDEODRIVER=x11` in `env`.
- Sound is discarded, and desktop notifications fail.
- Apps can use the GPU only if the server instructions say so. Otherwise OpenGL
  apps draw on the CPU, which is slower, and Vulkan apps can fail to start. In the
  sandbox, the GPU needs the server option `--allow-gpu`.
- Reading text needs the `tesseract` program. Text in other languages than
  English needs the server option `--ocr-language`.
- The mouse cursor is not in screenshots.
- Windows have no title bar unless the app draws its own. Use `focus_window`,
  `resize_window` and `close_window` to manage them. Windows cannot be moved.

## Reporting

Say what you did and what the screenshot showed. Do not report that a change
works unless you saw it work.
