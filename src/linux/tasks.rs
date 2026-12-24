//! The browser's task manager, in a window of its own. CEF has the numbers, but no window for them.
use std::cell::RefCell;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use cef::{Browser as Engine, View as Part, Window as Shell, *};
use serde_json::{Value, json};

use super::{BRIDGE, Who, fill, make_page};
use crate::{AnyResult, shield};

thread_local! {
    /// There is only one, and it's about all windows.
    static OPEN: RefCell<Option<Shell>> = const { RefCell::new(None) };
}

pub fn open(window: u32) -> AnyResult {
    if let Some(open) = OPEN.with_borrow(Clone::clone) {
        open.activate();
        return Ok(());
    }
    let html = include_str!("tasks.html").replacen("<script>", &format!("<script>{BRIDGE}"), 1);
    let url = format!("data:text/html;charset=utf-8;base64,{}", BASE64_STANDARD.encode(html));
    let page = make_page(Who::Tasks, window, &url, &shield::Shared::<shield::Page>::default(), false)?;
    window_create_top_level(Some(&mut TasksWindow::new(page))).ok_or("The task manager doesn't open.")?;
    Ok(())
}

pub fn close() {
    if let Some(open) = OPEN.with_borrow(Clone::clone) {
        open.close();
    }
}

/// Does what our page asks for.
pub fn command(page: &Engine, text: &str) {
    let Some(manager) = task_manager_get() else { return };
    match text.split_once(' ') {
        Some(("end", id)) => {
            if let Ok(id) = id.parse() {
                manager.kill_task(id);
            }
        }
        None if text == "list" => {
            if let Some(frame) = page.main_frame() {
                let script = format!("show({})", json!(list(&manager)));
                frame.execute_java_script(Some(&script.as_str().into()), None, 0);
            }
        }
        None if text == "close" => close(),
        _ => {}
    }
}

fn list(manager: &TaskManager) -> Vec<Value> {
    let mut ids = vec![0; manager.tasks_count()];
    if manager.task_ids_list(Some(&mut ids)) != 1 {
        return Vec::new();
    }
    let known = |id: &i64| {
        let mut info = TaskInfo::default();
        (manager.task_info(*id, Some(&mut info)) == 1).then(|| {
            json!({ "id": id, "title": info.title.to_string(), "memory": info.memory, "cpu": info.cpu_usage,
                "end": info.is_killable == 1 })
        })
    };
    ids.iter().filter_map(known).collect()
}

wrap_window_delegate! {
    struct TasksWindow {
        page: BrowserView,
    }

    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut Part>) -> Size {
            Size { width: 640, height: 480 }
        }
        fn minimum_size(&self, _view: Option<&mut Part>) -> Size {
            Size { width: 400, height: 200 }
        }
    }

    impl PanelDelegate {}

    impl WindowDelegate {
        fn on_window_created(&self, window: Option<&mut Shell>) {
            let Some(window) = window else { return };
            window.set_title(Some(&"Browser task manager".into()));
            fill(window, 0);
            window.add_child_view(Some(&mut Part::from(&self.page)));
            window.show();
            OPEN.replace(Some(window.clone()));
        }
        fn on_window_destroyed(&self, _window: Option<&mut Shell>) {
            OPEN.take();
        }
        fn can_resize(&self, _window: Option<&mut Shell>) -> std::os::raw::c_int {
            1
        }
        fn can_maximize(&self, _window: Option<&mut Shell>) -> std::os::raw::c_int {
            1
        }
        fn can_minimize(&self, _window: Option<&mut Shell>) -> std::os::raw::c_int {
            1
        }
        fn can_close(&self, _window: Option<&mut Shell>) -> std::os::raw::c_int {
            1
        }
        fn window_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::ALLOY
        }
        fn linux_window_properties(
            &self,
            _window: Option<&mut Shell>,
            properties: Option<&mut LinuxWindowProperties>,
        ) -> std::os::raw::c_int {
            super::name_window(properties)
        }
    }
}
