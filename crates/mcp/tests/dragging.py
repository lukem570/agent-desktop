"""A GTK app that prints the text that is dragged from its left to its right half."""

import gi

gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, GObject, Gtk  # noqa: E402


def drop(_target, value, _x, _y):
    print("dropped", value, flush=True)
    return True


def activate(app):
    box = Gtk.Box(homogeneous=True)
    source = Gtk.Label(label="From")
    drag = Gtk.DragSource()
    drag.set_content(Gdk.ContentProvider.new_for_value("some text"))
    source.add_controller(drag)
    target = Gtk.Label(label="To")
    drop_target = Gtk.DropTarget.new(GObject.TYPE_STRING, Gdk.DragAction.COPY)
    drop_target.connect("drop", drop)
    target.add_controller(drop_target)
    box.append(source)
    box.append(target)
    window = Gtk.ApplicationWindow(application=app, title="Dragging", child=box)
    window.set_default_size(400, 200)
    window.present()


app = Gtk.Application(application_id="test.agent_desktop.Dragging")
app.connect("activate", activate)
app.run()
