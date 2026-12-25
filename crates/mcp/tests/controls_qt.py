"""The Qt version of `controls_gtk.py`."""

import sys

try:
    from PyQt6 import QtCore, QtWidgets
except ImportError:
    from PySide6 import QtCore, QtWidgets

app = QtWidgets.QApplication(sys.argv)
window = QtWidgets.QWidget(windowTitle="Controls")
volume = QtWidgets.QSlider(QtCore.Qt.Orientation.Horizontal, accessibleName="Volume")
volume.setRange(0, 100)
volume.setValue(20)
volume.valueChanged.connect(lambda value: print("volume", value, flush=True))
rows = QtWidgets.QWidget()
layout = QtWidgets.QVBoxLayout(rows)
for number in range(40):
    row = QtWidgets.QPushButton(f"Row {number}")
    row.clicked.connect(lambda _, row=row: print("clicked", row.text(), flush=True))
    layout.addWidget(row)
area = QtWidgets.QScrollArea()
area.setWidget(rows)
box = QtWidgets.QVBoxLayout(window)
box.addWidget(volume)
box.addWidget(area)
window.resize(300, 300)
window.show()
app.exec()
