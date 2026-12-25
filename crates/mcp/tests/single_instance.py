"""A single-instance GTK app. Each start opens a window in the running copy."""

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402

app = Gtk.Application(application_id="test.agent_desktop.SingleInstance")
app.connect("activate", lambda app: Gtk.ApplicationWindow(application=app).present())
app.run()
