//! The label editor component with a real pointer, in memory.

use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, PlatformError};

slint::slint! {
    #[edition = "1.19"]
    import { EditorKey, LabelEditor } from "../ui/label_editor.slint";
    export { EditorKey }

    export component EditorWindow inherits Window {
        callback pressed <=> editor.pressed;
        callback moved <=> editor.moved;
        callback released <=> editor.released;
        callback key-used <=> editor.key-used;
        editor := LabelEditor {
            x: 0px;
            y: 0px;
            width: 640px;
            view: { height: 330 };
        }
    }
}

/// Slint platform whose windows exist only in memory.
struct HeadlessPlatform;

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

/// Show the editor in a window that exists only in memory.
fn show_editor() -> EditorWindow {
    slint::platform::set_platform(Box::new(HeadlessPlatform)).unwrap();
    let window = EditorWindow::new().unwrap();
    window.window().set_size(PhysicalSize::new(640, 400));
    window.show().unwrap();
    window
}

#[test]
fn the_editor_reports_its_keys_and_leaves_the_others() {
    let window = show_editor();
    let keys = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&keys);
    window.on_key_used(move |key| {
        log.borrow_mut().push(key);
        true
    });
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    // The first Tab gives the focus to the editor.
    for key in [
        Key::Tab,
        Key::Tab,
        Key::LeftArrow,
        Key::RightArrow,
        Key::UpArrow,
        Key::DownArrow,
        Key::Return,
        Key::Backtab,
        Key::Escape,
    ] {
        let text = slint::SharedString::from(key);
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
    assert_eq!(
        keys.take(),
        [
            EditorKey::Next,
            EditorKey::Next,
            EditorKey::Left,
            EditorKey::Right,
            EditorKey::Up,
            EditorKey::Down,
            EditorKey::Previous,
            EditorKey::Cancel,
        ]
    );
}

#[test]
fn the_editor_reports_every_step_of_the_pointer() {
    let window = show_editor();
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = |name: &'static str| {
        let events = Rc::clone(&events);
        move |x: f32, y: f32| events.borrow_mut().push((name, x, y))
    };
    window.on_pressed(log("pressed"));
    window.on_moved(log("moved"));
    window.on_released(log("released"));

    let position = LogicalPosition::new;
    let send = |event| window.window().dispatch_event(event);
    let button = PointerEventButton::Left;
    send(WindowEvent::PointerPressed {
        position: position(20.0, 30.0),
        button,
    });
    // The editor keeps the pointer, also outside of its box.
    send(WindowEvent::PointerMoved {
        position: position(25.0, 390.0),
    });
    send(WindowEvent::PointerReleased {
        position: position(25.0, 390.0),
        button,
    });
    send(WindowEvent::PointerPressed {
        position: position(20.0, 30.0),
        button: PointerEventButton::Right,
    });
    let mut events = events.take();
    events.retain(|event| event.0 != "moved" || event.2 == 390.0);
    events.dedup();
    assert_eq!(
        events,
        [
            ("pressed", 20.0, 30.0),
            ("moved", 25.0, 390.0),
            ("released", 25.0, 390.0),
        ]
    );
}
