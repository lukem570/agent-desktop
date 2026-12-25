"""A GTK app with a slider and more buttons than fit. The other `controls_` files show the
same with other toolkits."""

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402


def activate(app):
    volume = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 100, 1)
    volume.set_value(20)
    volume.update_property([Gtk.AccessibleProperty.LABEL], ["Volume"])
    volume.connect("value-changed", lambda v: print("volume", round(v.get_value()), flush=True))
    rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    for number in range(40):
        row = Gtk.Button(label=f"Row {number}")
        row.connect("clicked", lambda row: print("clicked", row.get_label(), flush=True))
        rows.append(row)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    box.append(volume)
    box.append(Gtk.ScrolledWindow(child=rows, vexpand=True))
    window = Gtk.ApplicationWindow(application=app, title="Controls", child=box)
    window.set_default_size(300, 300)
    window.present()


app = Gtk.Application(application_id="test.agent_desktop.Controls")
app.connect("activate", activate)
app.run()
