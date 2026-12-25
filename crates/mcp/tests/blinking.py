"""A GTK app that shows a blinking block, like the cursor of a terminal."""

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk  # noqa: E402

shown = True


def draw(_area, cr, _width, _height):
    if shown:
        cr.rectangle(50, 50, 9, 18)
        cr.fill()


def blink():
    global shown
    shown = not shown
    area.queue_draw()
    return True


def activate(app):
    area.set_draw_func(draw)
    Gtk.ApplicationWindow(application=app, title="Blinking", child=area).present()
    GLib.timeout_add(300, blink)


area = Gtk.DrawingArea(content_width=200, content_height=100)
app = Gtk.Application(application_id="test.agent_desktop.Blinking")
app.connect("activate", activate)
app.run()
