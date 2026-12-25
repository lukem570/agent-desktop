"""An X11 app that prints what happens to it."""

import tkinter

root = tkinter.Tk(className="X11test")
root.title("X11 app")
root.geometry("300x200")

text = tkinter.StringVar()
text.trace_add("write", lambda *_: print("text", text.get(), flush=True))
entry = tkinter.Entry(root, textvariable=text)
entry.place(x=10, y=10, width=200, height=30)
entry.focus_set()
entry.bind("<FocusIn>", lambda _: print("ready", flush=True))

box = tkinter.Frame(root, bg="#c02040")
box.place(x=0, y=50, width=200, height=100)


def copy():
    root.clipboard_clear()
    root.clipboard_append("from X11")
    print("chose Copy", flush=True)


def paste():
    print("pasted", root.clipboard_get(type="UTF8_STRING"), flush=True)


menu = tkinter.Menu(root, tearoff=0)
menu.add_command(label="Copy", command=copy)
menu.add_command(label="Paste", command=paste)

box.bind("<Button-1>", lambda event: print("clicked", event.x, event.y + 50, flush=True))
box.bind("<Button-3>", lambda event: menu.post(event.x_root, event.y_root))
for wheel in ["<Button-5>", "<MouseWheel>"]:
    box.bind(wheel, lambda _: print("scrolled", flush=True))
root.bind("<F5>", lambda _: paste())
root.bind(
    "<Configure>",
    lambda event: event.widget is root and print("size", event.width, event.height, flush=True),
)
root.mainloop()
