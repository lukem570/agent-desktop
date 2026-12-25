"""A GTK app that prints what happens to its widgets."""

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402


def report(*words):
    print(*words, flush=True)


def activate(app):
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
    entry = Gtk.Entry()
    entry.connect("changed", lambda entry: report("text", entry.get_text()))
    save = Gtk.Button(label="Save")
    save.connect("clicked", lambda _: report("save"))
    save_as = Gtk.Button(label="Save As")
    save_as.connect("clicked", lambda _: report("save as"))
    locked = Gtk.Button(label="Locked", sensitive=False)
    check = Gtk.CheckButton(label="Remember")
    check.connect("toggled", lambda check: report("remember", check.get_active()))
    choice = Gtk.DropDown.new_from_strings(["One", "Two", "Three"])
    choice.connect("notify::selected", lambda *_: report("choice", choice.get_selected()))
    for widget in (entry, save, save_as, locked, check, choice, Gtk.Label(label="Ready")):
        box.append(widget)
    hidden = Gtk.Button(label="Hidden", visible=False)
    box.append(hidden)
    Gtk.ApplicationWindow(application=app, title="Widgets", child=box, default_width=400).present()


app = Gtk.Application(application_id="test.agent_desktop.Widgets")
app.connect("activate", activate)
app.run()
