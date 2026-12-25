"""A GTK app that opens late, shows changing text for a while, and exits with status 3.

`FOREVER` keeps the text changing. `CRASH` makes the app exit before it opens a window."""

import os
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk  # noqa: E402

STEP, STEPS = 60, 25


def open_window(app):
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    label = Gtk.Label(label="Loading")
    quit_button = Gtk.Button(label="Quit")
    open_button = Gtk.Button(label="Open", sensitive=False)
    count = 0

    def leave(_button):
        print("bye", flush=True)
        GLib.timeout_add(200, lambda: os._exit(3))

    def step():
        nonlocal count
        count += 1
        label.set_text("Loading " + "|" * (count % 20))
        if count < STEPS or "FOREVER" in os.environ:
            return True
        label.set_text("Finished 250 files")
        open_button.set_sensitive(True)
        return False

    quit_button.connect("clicked", leave)
    box.append(label)
    box.append(quit_button)
    box.append(open_button)
    Gtk.ApplicationWindow(application=app, title="Slow", child=box, default_width=400).present()
    GLib.timeout_add(STEP, step)
    app.release()


def activate(app):
    app.hold()
    GLib.timeout_add(400, lambda: open_window(app))


if "CRASH" in os.environ:
    sys.exit("no window today")

app = Gtk.Application(application_id="test.agent_desktop.Slow")
app.connect("activate", activate)
sys.exit(app.run())
