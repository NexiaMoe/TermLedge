use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, DataTransfer, LogicalPosition, ModelRc, PhysicalSize, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use termledge_ui::{AppWindow, ExplorerEntry, FileExplorer, PaneItem, Workspace};

struct Headless(Rc<MinimalSoftwareWindow>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn sidebar_drag_reaches_the_hovered_terminal_without_stealing_row_clicks() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
    let app = AppWindow::new().unwrap();
    let explorer = app.global::<FileExplorer>();
    let workspace = app.global::<Workspace>();
    let rows = [("/project files", true), ("/read me.txt", false)];
    explorer.set_entries(ModelRc::new(VecModel::from(
        rows.map(|(path, is_dir)| ExplorerEntry {
            path: path.into(),
            name: path[1..].into(),
            is_dir,
            ..Default::default()
        })
        .to_vec(),
    )));
    workspace.set_panes(ModelRc::new(VecModel::from(
        [0, 1]
            .map(|i| PaneItem {
                id: i + 1,
                x: i as f32 * 300.0,
                width: 300.0,
                height: 480.0,
                focused: i == 0,
                ..Default::default()
            })
            .to_vec(),
    )));
    explorer.on_path_data(|path| {
        let mut data = DataTransfer::default();
        data.set_user_data(Rc::new(path.to_string()));
        data
    });
    explorer.on_accepts_path(|_, data| data.user_data().is_some_and(|item| item.is::<String>()));
    let focus = Rc::new(RefCell::new(Vec::new()));
    let opened = Rc::new(RefCell::new(Vec::new()));
    let log = opened.clone();
    explorer.on_navigate(move |path| log.borrow_mut().push((path.to_string(), true)));
    let log = opened.clone();
    explorer.on_open_file(move |path| log.borrow_mut().push((path.to_string(), false)));
    let focused = focus.clone();
    workspace.on_pane_focused(move |id| focused.borrow_mut().push(id));
    let drops = Rc::new(RefCell::new(Vec::new()));
    let log = drops.clone();
    explorer.on_drop_path(move |id, data| {
        let path = data.user_data().unwrap().downcast::<String>().unwrap();
        log.borrow_mut().push((id, (*path).clone()));
        true
    });
    app.show().unwrap();
    window.set_size(PhysicalSize::new(900, 540));
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut vec![slint::Rgb8Pixel::default(); 900 * 540], 900);
    });

    let scrolls = Rc::new(RefCell::new(Vec::new()));
    let log = scrolls.clone();
    workspace.on_term_scroll(move |id, delta, x, y, shift| {
        log.borrow_mut().push((id, delta, x, y, shift));
    });
    let position = LogicalPosition::new(695.0, 245.0);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.0,
        delta_y: 3.0,
    });
    let [(2, 3.0, x, y, false)] = scrolls.borrow()[..] else {
        panic!("unexpected wheel input {:?}", scrolls.borrow());
    };
    assert!((0.0..300.0).contains(&x) && (0.0..245.0).contains(&y));
    assert!(focus.borrow().is_empty());

    let gesture = |y, button, drop_x: Option<f32>| {
        let start = LogicalPosition::new(80.0, y);
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button,
        });
        let mut position = start;
        if let Some(x) = drop_x {
            for next in [
                LogicalPosition::new(110.0, y),
                LogicalPosition::new(x, 245.0),
            ] {
                position = next;
                window.dispatch_event(WindowEvent::PointerMoved { position });
            }
        }
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
    };
    // Two 26px rows below the title, path and filter fields.
    gesture(164.0, PointerEventButton::Left, None);
    assert_eq!(explorer.get_selected_path(), rows[0].0);
    gesture(164.0, PointerEventButton::Left, Some(695.0));
    gesture(190.0, PointerEventButton::Left, Some(400.0));
    assert_eq!(
        *drops.borrow(),
        [(2, rows[0].0.into()), (1, rows[1].0.into())]
    );
    assert_eq!(*focus.borrow(), [2, 1]);
    assert!(opened.borrow().is_empty());
    for y in [164.0, 190.0] {
        gesture(y, PointerEventButton::Left, None);
        gesture(y, PointerEventButton::Left, None);
    }
    assert_eq!(*opened.borrow(), rows.map(|(p, dir)| (p.to_string(), dir)));
    gesture(190.0, PointerEventButton::Right, None);
    assert!(explorer.get_menu_open());
    assert_eq!(explorer.get_menu_entry_path(), rows[1].0);
    app.hide().unwrap();
}
