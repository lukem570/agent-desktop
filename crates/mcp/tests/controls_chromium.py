"""The Chromium version of `controls_gtk.py`, in a Qt window."""

import os
import sys

# This Chromium cannot start its own sandbox inside another one.
os.environ["QTWEBENGINE_DISABLE_SANDBOX"] = "1"
os.environ["QTWEBENGINE_CHROMIUM_FLAGS"] = "--force-renderer-accessibility --disable-gpu"

try:
    from PyQt6 import QtWebEngineCore, QtWebEngineWidgets, QtWidgets
except ImportError:
    from PySide6 import QtWebEngineCore, QtWebEngineWidgets, QtWidgets

PAGE = """
<input type="range" aria-label="Volume" min="0" max="100" value="20"
       oninput="console.log('volume ' + value)" onchange="console.log('volume ' + value)">
<div style="height: 200px; overflow: auto" id="rows"></div>
<script>
for (let number = 0; number < 40; number++) {
    const row = document.createElement("button");
    row.textContent = "Row " + number;
    row.style.display = "block";
    row.onclick = () => console.log("clicked " + row.textContent);
    rows.append(row);
}
</script>
"""


class Page(QtWebEngineCore.QWebEnginePage):
    def javaScriptConsoleMessage(self, _level, message, _line, _source):
        print(message, flush=True)


app = QtWidgets.QApplication(sys.argv)
view = QtWebEngineWidgets.QWebEngineView()
page = Page(view)
view.setPage(page)
view.setHtml(PAGE)
view.setWindowTitle("Controls")
view.resize(300, 300)
view.show()
app.exec()
