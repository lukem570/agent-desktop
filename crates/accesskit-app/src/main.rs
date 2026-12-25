//! A window with a button and a slider, drawn into one buffer. AccessKit describes them.
//! Prints what happens to them.

use std::{num::NonZeroU32, rc::Rc};

use accesskit::{Action, ActionData, Node, NodeId, Rect, Role, TreeId, TreeInfo, TreeUpdate};
use accesskit_winit::{Adapter, WindowEvent as AccessEvent};
use softbuffer::{Context, Surface};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition},
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};

const ROOT: NodeId = NodeId(0);
const BUTTON: NodeId = NodeId(1);
const SLIDER: NodeId = NodeId(2);
const BUTTON_RECT: Rect = Rect { x0: 20.0, y0: 20.0, x1: 140.0, y1: 60.0 };
const SLIDER_RECT: Rect = Rect { x0: 20.0, y0: 80.0, x1: 280.0, y1: 100.0 };

struct View {
    window: Rc<Window>,
    adapter: Adapter,
    surface: Surface<Rc<Window>, Rc<Window>>,
    pointer: PhysicalPosition<f64>,
    volume: f64,
}

impl View {
    fn tree(&self) -> TreeUpdate {
        let mut root = Node::new(Role::Window);
        root.set_children([BUTTON, SLIDER]);
        root.set_label("AccessKit");
        let mut button = Node::new(Role::Button);
        button.set_label("Launch");
        button.set_bounds(BUTTON_RECT);
        button.add_action(Action::Click);
        let mut slider = Node::new(Role::Slider);
        slider.set_label("Volume");
        slider.set_bounds(SLIDER_RECT);
        slider.set_min_numeric_value(0.0);
        slider.set_max_numeric_value(100.0);
        slider.set_numeric_value(self.volume);
        slider.add_action(Action::SetValue);
        TreeUpdate {
            nodes: vec![(ROOT, root), (BUTTON, button), (SLIDER, slider)],
            tree: Some(TreeInfo::new(ROOT)),
            tree_id: TreeId::ROOT,
            focus: ROOT,
        }
    }

    fn draw(&mut self) {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        self.surface.resize(width, height).unwrap();
        let mut buffer = self.surface.buffer_mut().unwrap();
        for (index, pixel) in buffer.iter_mut().enumerate() {
            let x = (index % width.get() as usize) as f64;
            let y = (index / width.get() as usize) as f64;
            let is_in = |r: Rect| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1;
            *pixel = if is_in(BUTTON_RECT) {
                0x3070c0
            } else if is_in(SLIDER_RECT) {
                0x808080
            } else {
                0x202020
            };
        }
        buffer.present().unwrap();
    }
}

struct App {
    proxy: EventLoopProxy<accesskit_winit::Event>,
    view: Option<View>,
}

impl ApplicationHandler<accesskit_winit::Event> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = Window::default_attributes()
            .with_title("AccessKit")
            .with_inner_size(LogicalSize::new(300, 120))
            .with_visible(false);
        let window = Rc::new(event_loop.create_window(attributes).unwrap());
        let adapter = Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
        window.set_visible(true);
        let context = Context::new(window.clone()).unwrap();
        let surface = Surface::new(&context, window.clone()).unwrap();
        let pointer = PhysicalPosition::default();
        window.request_redraw();
        self.view = Some(View { window, adapter, surface, pointer, volume: 20.0 });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(view) = &mut self.view else { return };
        view.adapter.process_event(&view.window, &event);
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => view.draw(),
            WindowEvent::Resized(_) => view.window.request_redraw(),
            WindowEvent::CursorMoved { position, .. } => view.pointer = position,
            WindowEvent::MouseInput { state: ElementState::Pressed, .. } => {
                let PhysicalPosition { x, y } = view.pointer;
                if BUTTON_RECT.contains((x, y).into()) {
                    println!("clicked Launch");
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: accesskit_winit::Event) {
        let Some(view) = &mut self.view else { return };
        if let AccessEvent::ActionRequested(request) = &event.window_event
            && request.target_node == SLIDER
            && let Some(ActionData::NumericValue(value)) = request.data
        {
            view.volume = value;
            println!("volume {value}");
        }
        let tree = view.tree();
        view.adapter.update_if_active(|| tree);
    }
}

fn main() {
    let event_loop = EventLoop::with_user_event().build().unwrap();
    let mut app = App { proxy: event_loop.create_proxy(), view: None };
    event_loop.run_app(&mut app).unwrap();
}
