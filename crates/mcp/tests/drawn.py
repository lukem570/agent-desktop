"""An app that draws its own text and buttons into one image, like a game."""

import os

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402

WIDTH, HEIGHT = 400, 300
# Name, text and rectangle.
BUTTONS = [
    ("start", "Start Game", (20, 60, 160, 36)),
    ("options", "Options", (200, 60, 160, 36)),
    ("buy-1", "Buy", (20, 190, 100, 30)),
    ("buy-2", "Buy", (200, 190, 100, 30)),
    ("close", None, (360, 10, 30, 30)),
]
closed = False


def text(cr, words, x, y, size, color):
    cr.select_font_face("sans-serif")
    cr.set_font_size(size)
    cr.set_source_rgb(*color)
    cr.move_to(x, y)
    cr.show_text(words)


def draw(_area, cr, _width, _height):
    cr.set_source_rgb(0.08, 0.09, 0.12)
    cr.paint()
    if closed:
        text(cr, "Goodbye", 120, 160, 40, (1, 1, 1))
        return
    text(cr, "Space Trader", 20, 36, 22, (0.95, 0.8, 0.3))
    for name, label, (x, y, w, h) in BUTTONS:
        cr.set_source_rgb(*((0.7, 0.2, 0.2) if name == "close" else (0.16, 0.4, 0.75)))
        cr.rectangle(x, y, w, h)
        cr.fill()
        if label:
            text(cr, label, x + 20, y + h / 2 + 5, 14, (1, 1, 1))
        else:
            cr.set_source_rgb(1, 1, 1)
            cr.set_line_width(3)
            for start, end in ((9, 21), (21, 9)):
                cr.move_to(x + start, y + 9)
                cr.line_to(x + end, y + 21)
            cr.stroke()
    text(cr, "Fuel tank", 20, 180, 13, (0.8, 0.8, 0.8))
    text(cr, "Shield", 200, 180, 13, (0.8, 0.8, 0.8))
    text(cr, "Score: 250", 20, 285, 12, (0.6, 0.65, 0.7))


def click(_gesture, _count, px, py):
    global closed
    for name, _, (x, y, w, h) in BUTTONS:
        if x <= px < x + w and y <= py < y + h:
            print("clicked", name, flush=True)
            closed = closed or name == "close"
            area.queue_draw()


def activate(app):
    global area
    area = Gtk.DrawingArea(content_width=WIDTH, content_height=HEIGHT)
    area.set_draw_func(draw)
    gesture = Gtk.GestureClick()
    gesture.connect("pressed", click)
    area.add_controller(gesture)
    decorated = "DECORATED" in os.environ
    Gtk.ApplicationWindow(
        application=app, title="Drawn", child=area, resizable=False, decorated=decorated
    ).present()


app = Gtk.Application(application_id="test.agent_desktop.Drawn")
app.connect("activate", activate)
app.run()
