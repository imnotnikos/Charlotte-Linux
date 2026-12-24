//! The engine and the windows on Linux: Chromium, through CEF and its Views. `../engine.rs` does the same on Windows.
//!
//! All windows belong to one program, because only one can use the engine's data. CEF calls its handlers in the middle of our
//! own calls to it, so they never touch a browser themselves: they send it a message.
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use cef::{Browser as Engine, View as Part, Window as Shell, sys::XEvent, *};
use serde_json::{Value, json};

use crate::{
    AnyResult, Browser, Msg, PRIVATE, RESTORED, Start, Ui,
    address::is_web,
    devtools,
    downloads::Event as News,
    forms::{MAX_NOTE, WORLD},
    native, net,
    panes::{self, Area},
    read_restarted,
    shield::{self, Detour},
    shortcut, trusted_html,
};

#[path = "tasks.rs"]
mod tasks;

/// What to say when the engine crashes again and again.
pub const STOPS: &str = "The web engine stops right after it starts. Restart the computer, or install Charlotte again.";

const PLACE: &str = "window.json";
const MAX_ICON_BYTES: usize = 256 * 1024;
/// Memory in use, in percent, from which only one background tab stays loaded.
const FULL: u32 = 90;
const MEMORY_CHECK: Duration = Duration::from_secs(5);

/// The channel from our own pages to the browser: messages to the console, which only their client listens to.
const BRIDGE: &str = "window.ipc = { postMessage: m => console.log('ipc ' + m) };\n";

/// Between the panes of the split view, to drag. It tells where the mouse is on the screen.
const DIVIDER: &str = "<!doctype html><style>:root { color-scheme: light dark; background: light-dark(#fff, #2b2f36); cursor: ew-resize; touch-action: none }</style>
<script>
  onpointerdown = e => document.documentElement.setPointerCapture(e.pointerId);
  onpointermove = e => { if (e.buttons & 1) window.ipc.postMessage(String(e.screenX)); };
</script>";

/// Tells when something in the page starts or stops to make sound.
// shortcut: it misses sound that comes from no element in the page, such as Web Audio, and from frames of other sites. CEF
// can only tell by taking the sound away from the speakers. Ask upstream for the event before relying on this for more.
const SOUNDS: &str = "{ const all = new Set(); let was = false;
  const tell = () => { const on = [...all].some(m => !m.paused && !m.ended && !m.muted && m.volume > 0);
    if (on !== was && globalThis.charlotteNote) charlotteNote((was = on) ? 'sound on' : 'sound off'); };
  for (const type of ['playing', 'pause', 'ended', 'volumechange', 'emptied'])
    addEventListener(type, e => { all.add(e.target); tell(); }, true);
  addEventListener('load', tell); }";

/// Whose page it is.
#[derive(Clone, Copy, PartialEq)]
enum Who {
    Toolbar,
    Home(usize),
    Tab(u32),
    Divider,
    /// The page of the task manager.
    Tasks,
    /// A window that a site opened to sign in, or the developer tools.
    Popup,
}

impl Who {
    fn ui(self) -> Option<Ui> {
        match self {
            Self::Toolbar => Some(Ui::Toolbar),
            Self::Home(pane) => Some(Ui::Home(pane)),
            _ => None,
        }
    }
}

enum Event {
    Msg(Msg),
    /// Where the toolbar moves the window.
    Drag(Vec<DraggableRegion>),
    Resized,
    /// The mouse drags the divider to this place on the screen.
    Divide(f64),
    /// Whether the user is in this window now.
    Active(bool),
    /// Time to look if the window is minimized.
    Look,
    Close,
    /// Time to look for tabs to unload.
    Wake,
    /// Time to look for a page that hangs.
    Check,
}

/// Brings messages to the browser of one window, from any thread.
#[derive(Clone)]
pub struct Proxy(u32);

thread_local! {
    /// By number, and only on CEF's UI thread. `None` while a browser is at work.
    static WINDOWS: RefCell<HashMap<u32, Option<Browser>>> = RefCell::default();
    /// What private windows share. It's only in memory, and ends with the last of them.
    static PRIVATE_DATA: RefCell<Option<RequestContext>> = const { RefCell::new(None) };
    static WAKE_AT: RefCell<HashMap<u32, Instant>> = RefCell::default();
}
static NEXT_WINDOW: AtomicI32 = AtomicI32::new(1);
/// The switch that tells a running Charlotte what another one was started with.
const ARGS: &str = "charlotte-args";
/// Pages that exist. The program ends with the last one, as CEF asks for.
static PAGES: AtomicUsize = AtomicUsize::new(0);

pub fn send(proxy: &Proxy, msg: Msg) {
    post(proxy.0, Event::Msg(msg), Duration::ZERO);
}

fn post(window: u32, event: Event, after: Duration) {
    let mut task = Deliver::new(window, Arc::new(Mutex::new(Some(event))));
    if after.is_zero() {
        post_task(ThreadId::UI, Some(&mut task));
    } else {
        post_delayed_task(ThreadId::UI, Some(&mut task), after.as_millis() as i64 + 1);
    }
}

wrap_task! {
    struct Deliver {
        window: u32,
        event: Arc<Mutex<Option<Event>>>,
    }

    impl Task {
        fn execute(&self) {
            let Some(event) = self.event.lock().unwrap().take() else { return };
            match WINDOWS.with_borrow_mut(|all| all.get_mut(&self.window).map(Option::take)) {
                Some(Some(browser)) => deliver(self.window, browser, event),
                Some(None) => post(self.window, event, Duration::from_millis(1)), // In the middle of something.
                None => {} // The window is gone.
            }
        }
    }
}

fn deliver(id: u32, mut browser: Browser, event: Event) {
    let result = browser.unload_unused().and_then(|()| match event {
        Event::Msg(msg) => browser.handle(msg),
        Event::Drag(regions) => {
            browser.window.frame.set_draggable_regions(Some(&regions));
            Ok(())
        }
        Event::Resized => {
            browser.window.settle();
            browser
                .layout()
                .and_then(|()| browser.run_script(Ui::Toolbar, "closeMenu()"))
                .and_then(|()| browser.update_toolbar())
        }
        Event::Divide(x) => {
            browser.dragging = true;
            let result = browser.mouse_moved(x - f64::from(browser.window.frame.client_area_bounds_in_screen().x), 0.0);
            browser.dragging = false;
            result
        }
        Event::Active(active) => {
            // The system may take a moment to hide or show it.
            [100, 500].iter().for_each(|ms| post(id, Event::Look, Duration::from_millis(*ms)));
            // Minimizing takes the keyboard from the toolbar, which makes the window active for a moment. Asking for the
            // keyboard then would bring it back.
            let leaving = browser.window.minimized_at.get().is_some_and(|at| at.elapsed() < Duration::from_millis(500));
            if active && !leaving && browser.window.is_focused() { browser.focus() } else { Ok(()) }
        }
        Event::Look if browser.window.was_switched() => {
            let minimized = browser.window.is_minimized();
            let awake = browser.tabs.iter().filter(|tab| tab.keep_awake && !tab.home);
            awake.filter_map(|tab| tab.view.as_ref()).for_each(|view| view.stay_awake(minimized));
            browser.layout().and_then(|()| browser.update_toolbar())
        }
        Event::Look => Ok(()),
        Event::Close => browser.quit(),
        Event::Wake => Ok(()),
        Event::Check => check_page(&browser),
    });
    if let Err(error) = result {
        eprintln!("{error}");
    }
    if browser.tabs.is_empty() {
        return finish(id, browser);
    }
    if let Some(at) = browser.next_unload() {
        let now = Instant::now();
        let known = WAKE_AT.with_borrow(|all| all.get(&id).is_some_and(|known| *known > now && *known <= at));
        if !known {
            WAKE_AT.with_borrow_mut(|all| all.insert(id, at));
            post(id, Event::Wake, at.saturating_duration_since(now));
        }
    }
    WINDOWS.with_borrow_mut(|all| all.insert(id, Some(browser)));
}

/// Closes a window whose browser has no tabs left.
fn finish(id: u32, mut browser: Browser) {
    browser.end();
    let (frame, private) = (browser.window.frame.clone(), browser.private);
    drop(browser);
    WAKE_AT.with_borrow_mut(|all| all.remove(&id));
    let last = WINDOWS.with_borrow_mut(|all| {
        all.remove(&id);
        !all.values().flatten().any(|other| other.private)
    });
    if private && last {
        drop(PRIVATE_DATA.take());
    }
    if WINDOWS.with_borrow(HashMap::is_empty) {
        tasks::close(); // It would keep the program running.
    }
    frame.close();
}

/// A page, for questions about it. It doesn't keep the page open.
pub type Core = Engine;

/// Asks the engine something about a page. It answers when the page does, or never once the page is gone.
pub fn ask(core: &Core, method: &str, params: Value, answer: impl FnOnce(Value) -> AnyResult + 'static) -> AnyResult {
    devtools::ask(core, method, params, move |value| {
        if let Err(error) = answer(value) {
            eprintln!("{error}");
        }
    });
    Ok(())
}

pub fn version() -> AnyResult<String> {
    let full = String::from_utf8_lossy(sys::CEF_VERSION);
    Ok(format!("Chromium engine {}", full.trim_end_matches('\0').rsplit('-').next().unwrap_or_default()))
}

fn text(string: Option<&CefString>) -> String {
    string.map(ToString::to_string).unwrap_or_default()
}

fn place_of(browser: &Engine) -> String {
    browser.main_frame().map(|frame| CefString::from(&frame.url()).to_string()).unwrap_or_default()
}

/// A page between the toolbar and the lower edge, and where it belongs. The engine lays them out side by side.
struct Slot {
    number: i32,
    page: BrowserView,
    /// Has the page inside, and shows as a line around it.
    holder: Panel,
    area: Area,
    visible: bool,
}

type Slots = Rc<RefCell<Vec<Slot>>>;

/// Puts a view inside a panel or window, with this much room around it.
fn fill(panel: &impl ImplPanel, room: i32) {
    panel.set_to_box_layout(Some(&BoxLayoutSettings {
        inside_border_insets: Insets { top: room, left: room, bottom: room, right: room },
        cross_axis_alignment: AxisAlignment::STRETCH,
        default_flex: 1,
        ..Default::default()
    }));
}

/// Gives every visible page its area.
fn arrange(frame: &Shell, slots: &Slots, divider: Option<&BrowserView>) {
    let mut shown: Vec<_> = slots
        .borrow()
        .iter()
        // Those outside the window only have to keep running.
        .filter(|slot| slot.visible && slot.area.x + slot.area.width > 0)
        .map(|slot| (slot.area, slot.holder.clone()))
        .collect();
    shown.sort_by_key(|(area, _)| area.x);
    let line = if shown.len() > 1 { panes::line(1.0) } else { 0 };
    for (area, holder) in &mut shown {
        *area = area.grow(line);
        fill(holder, line);
    }
    let (Some((first, _)), Some((last, _))) = (shown.first(), shown.last()) else { return };
    let (first, last, whole) = (*first, *last, frame.client_area_bounds_in_screen());
    let gap = shown.get(1).map_or(0, |(second, _)| second.x - first.x - first.width);
    let layout = frame.set_to_box_layout(Some(&BoxLayoutSettings {
        horizontal: 1,
        inside_border_insets: Insets {
            top: first.y,
            left: first.x.max(0),
            bottom: (whole.height - first.y - first.height).max(0),
            right: (whole.width - last.x - last.width).max(0),
        },
        between_child_spacing: if divider.is_some() { 0 } else { gap.max(0) },
        cross_axis_alignment: AxisAlignment::STRETCH,
        ..Default::default()
    }));
    for (index, (area, page)) in shown.iter().enumerate() {
        let mut part = Part::from(page);
        if let Some(divider) = divider.filter(|_| index == 1) {
            frame.reorder_child_view(Some(&mut Part::from(divider)), 1);
        }
        frame.reorder_child_view(Some(&mut part), index as i32 * if divider.is_some() { 2 } else { 1 });
        if let Some(layout) = &layout {
            // It only shares out the room beyond what the views ask for themselves.
            let room = area.width - part.preferred_size().width;
            layout.set_flex_for_view(Some(&mut part), room.max(1));
        }
    }
    frame.layout();
    // Their own layout doesn't follow if only the room around the page has changed.
    shown.iter().for_each(|(_, holder)| holder.layout());
}

thread_local! {
    /// Pages that the browser closes itself, by the engine's number. Their tabs stay.
    static UNLOADED: RefCell<HashSet<i32>> = RefCell::default();
    /// Those that have told us about their text. The first page of a tab can be faster than the engine starts to tell.
    static LISTENING: RefCell<HashSet<i32>> = RefCell::default();
}

/// A page on screen. It closes when this is dropped.
pub struct View {
    page: BrowserView,
    holder: Option<Panel>,
    core: Engine,
    frame: Shell,
    slots: Slots,
    divider: Divider,
    /// Puts the toolbar over the pages, so its menus have room.
    bar: Option<OverlayController>,
    /// Where it's going, until the engine knows an address itself.
    target: RefCell<String>,
    playing: Rc<Cell<bool>>,
    /// Is a dialog of the page open? Until it closes, the page answers nothing.
    asking: Rc<Cell<bool>>,
    /// Exists until the page has answered `check_page`.
    checked: RefCell<Weak<()>>,
    frozen: Cell<bool>,
}

impl Drop for View {
    fn drop(&mut self) {
        // The engine ends a page once its last owner is gone, and that's the window.
        match &self.bar {
            Some(bar) => bar.destroy(),
            None => {
                let number = self.core.identifier();
                if self.core.is_valid() == 1 {
                    UNLOADED.with_borrow_mut(|all| all.insert(number));
                }
                let mut was_visible = false;
                self.change(|slot| {
                    was_visible = slot.visible;
                    true
                });
                self.slots.borrow_mut().retain(|slot| slot.number != number);
                if let Some(holder) = &self.holder {
                    holder.remove_child_view(Some(&mut Part::from(&self.page)));
                    self.frame.remove_child_view(Some(&mut Part::from(holder)));
                }
                if was_visible {
                    arrange(&self.frame, &self.slots, self.divider.borrow().as_ref());
                }
            }
        }
    }
}

impl View {
    pub fn core(&self) -> Core {
        self.core.clone()
    }

    fn host(&self) -> AnyResult<BrowserHost> {
        self.core.host().ok_or_else(|| "The page is gone.".into())
    }

    pub fn url(&self) -> AnyResult<String> {
        let url = place_of(&self.core);
        Ok(if url.is_empty() { self.target.borrow().clone() } else { url })
    }

    pub fn load(&self, url: &str) -> AnyResult {
        *self.target.borrow_mut() = url.into();
        self.core.main_frame().ok_or("The page is gone.")?.load_url(Some(&url.into()));
        Ok(())
    }

    pub fn can_go_back(&self) -> AnyResult<bool> {
        Ok(self.core.can_go_back() == 1)
    }

    pub fn can_go_forward(&self) -> AnyResult<bool> {
        Ok(self.core.can_go_forward() == 1)
    }

    pub fn go_back(&self) -> AnyResult {
        self.core.go_back();
        Ok(())
    }

    pub fn go_forward(&self) -> AnyResult {
        self.core.go_forward();
        Ok(())
    }

    pub fn reload(&self) -> AnyResult {
        self.core.reload();
        Ok(())
    }

    pub fn run(&self, script: &str) -> AnyResult {
        self.core.main_frame().ok_or("The page is gone.")?.execute_java_script(Some(&script.into()), None, 0);
        Ok(())
    }

    pub fn focus(&self) -> AnyResult {
        if self.bar.is_none() && self.frame.is_active() == 0 {
            self.frame.activate(); // The toolbar counts as a window of its own.
        }
        self.page.request_focus();
        Ok(())
    }

    fn change(&self, change: impl FnOnce(&mut Slot) -> bool) -> bool {
        let number = self.core.identifier();
        self.slots.borrow_mut().iter_mut().find(|slot| slot.number == number).is_some_and(change)
    }

    pub fn place(&self, area: Area) -> AnyResult {
        if self.change(|slot| std::mem::replace(&mut slot.area, area) != area && slot.visible) {
            arrange(&self.frame, &self.slots, self.divider.borrow().as_ref());
        }
        Ok(())
    }

    // shortcut: an Always in Focus page is hidden here while another tab shows. It believes that it's visible, but the engine
    // may slow it down. A window of its own outside the screen would avoid that.
    pub fn show(&self, on: bool) -> AnyResult {
        if let Some(bar) = &self.bar {
            bar.set_visible(on.into());
            return Ok(());
        }
        let mut outside = false;
        self.change(|slot| {
            slot.visible = on;
            outside = slot.area.x + slot.area.width <= 0;
            true
        });
        if on && self.frozen.replace(false) {
            devtools::ask(&self.core, "Page.setWebLifecycleState", json!({ "state": "active" }), |_| ());
        }
        devtools::ask(&self.core, "Emulation.setFocusEmulationEnabled", json!({ "enabled": on && outside }), |_| ());
        if let Some(holder) = &self.holder {
            holder.set_visible((on && !outside).into());
        }
        arrange(&self.frame, &self.slots, self.divider.borrow().as_ref());
        Ok(())
    }

    /// The engine slows down every page of a minimized window. One that is Always in Focus has to tell it again that it's needed.
    fn stay_awake(&self, minimized: bool) {
        let number = self.core.identifier();
        let outside = self.slots.borrow().iter().any(|s| s.number == number && s.area.x + s.area.width <= 0);
        for on in [false, minimized || outside] {
            devtools::ask(&self.core, "Emulation.setFocusEmulationEnabled", json!({ "enabled": on }), |_| ());
        }
    }

    pub fn is_playing(&self) -> AnyResult<bool> {
        Ok(self.playing.get())
    }

    pub fn mute(&self, on: bool) -> AnyResult {
        self.host()?.set_audio_muted(on.into());
        Ok(())
    }

    /// Whether pages may run scripts, from the next one on.
    pub fn allow_scripts(&self, on: bool) -> AnyResult {
        devtools::ask(&self.core, "Emulation.setScriptExecutionDisabled", json!({ "value": !on }), |_| ());
        Ok(())
    }

    /// Makes a hidden page use less, without losing anything in it.
    pub fn suspend(&self) -> AnyResult {
        self.frozen.set(true);
        devtools::ask(&self.core, "Page.setWebLifecycleState", json!({ "state": "frozen" }), |_| ());
        Ok(())
    }

    pub fn zoom(&self) -> AnyResult<f64> {
        Ok(1.2f64.powf(self.host()?.zoom_level()))
    }

    pub fn set_zoom(&self, zoom: f64) -> AnyResult {
        self.host()?.set_zoom_level(zoom.ln() / 1.2f64.ln());
        Ok(())
    }

    /// Looks for text in the page, or for the next place with it. Nothing ends the search.
    pub fn find(&self, text: &str, forward: bool, next: bool) -> AnyResult {
        let host = self.host()?;
        if text.is_empty() {
            host.stop_finding(1);
        } else {
            host.find(Some(&text.into()), forward.into(), 0, next.into());
        }
        Ok(())
    }

    /// Makes a PDF of the page and opens it in the system's viewer, which can print it.
    // shortcut: CEF has no print dialog of its own on Linux, use GTK's once people miss printing in one step.
    pub fn inspect(&self, proxy: &Proxy) -> AnyResult {
        inspect(&self.host()?, proxy, None);
        Ok(())
    }

    pub fn print(&self) -> AnyResult {
        let folder = std::env::temp_dir().join(format!("charlotte-print-{}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&folder) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error.into()),
            _ => {}
        }
        let file = folder.join(format!("{}.pdf", crate::history::now()));
        let file = file.to_str().ok_or("The temporary folder has an odd name.")?;
        let settings = PdfPrintSettings { print_background: 1, ..Default::default() };
        self.host()?.print_to_pdf(Some(&file.into()), Some(&settings), Some(&mut Printed::new()));
        Ok(())
    }
}

wrap_pdf_print_callback! {
    struct Printed;

    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, path: Option<&CefString>, ok: std::os::raw::c_int) {
            let result = if ok == 1 { native::open(text(path).as_ref()) } else { Err(std::io::Error::other("no PDF")) };
            if let Err(error) = result {
                eprintln!("The page couldn't be printed: {error}");
            }
        }
    }
}

/// Only there while two pages are.
type Divider = Rc<RefCell<Option<BrowserView>>>;

/// The window, and what it draws around the pages. Places are in the engine's own pixels, which it scales itself.
pub struct Window {
    id: u32,
    frame: Shell,
    slots: Slots,
    divider: Divider,
    private: bool,
    min_width: Arc<AtomicI32>,
    /// Was it, when we last looked?
    minimized: Cell<bool>,
    /// When the button for that was pressed.
    minimized_at: Cell<Option<Instant>>,
    /// Where it was before it filled the screen.
    normal: Cell<Option<[i32; 4]>>,
    /// The system doesn't know the smallest width yet.
    narrow: Cell<bool>,
}

impl Window {
    pub fn size(&self) -> (i32, i32) {
        let size = self.frame.client_area_bounds_in_screen();
        (size.width, size.height)
    }

    pub fn scale(&self) -> f64 {
        1.0
    }

    pub fn is_minimized(&self) -> bool {
        self.frame.is_minimized() == 1
    }

    /// Has it been minimized or brought back since the last time? The engine doesn't tell.
    fn was_switched(&self) -> bool {
        self.minimized.replace(self.is_minimized()) != self.is_minimized()
    }

    pub fn is_maximized(&self) -> bool {
        self.frame.is_maximized() == 1
    }

    pub fn is_focused(&self) -> bool {
        self.frame.is_active() == 1
    }

    pub fn minimize(&self) {
        self.minimized_at.set(Some(Instant::now()));
        self.frame.minimize();
    }

    pub fn maximize(&self, on: bool) {
        if on { self.frame.maximize() } else { self.frame.restore() }
    }

    pub fn set_fullscreen(&self, on: bool) {
        if (self.frame.is_fullscreen() == 1) != on {
            self.frame.set_fullscreen(on.into());
        }
    }

    pub fn set_title(&self, title: &str) {
        self.frame.set_title(Some(&title.into()));
    }

    // shortcut: CEF can't start this from a page. The other edges and the keyboard still resize the window.
    pub fn resize_from_top(&self) -> AnyResult {
        Ok(())
    }

    pub fn set_min_width(&self, width: i32) {
        self.min_width.store(width, Relaxed);
        self.narrow.set(true);
        self.settle();
    }

    /// Notes what only holds while the window doesn't fill the screen.
    fn settle(&self) {
        if self.is_maximized() || self.is_minimized() || self.frame.is_fullscreen() == 1 {
            return;
        }
        let area = self.frame.bounds();
        if self.narrow.take() {
            // The engine only tells the system about it when the size changes.
            let width = area.width.max(self.min_width.load(Relaxed));
            for height in [area.height + 1, area.height] {
                self.frame.set_size(Some(&Size { width, height }));
            }
        }
        // It can fill the screen a moment before the engine hears that it's maximized.
        let screen = display_get_matching_bounds(Some(&area), 0).map(|display| display.work_area());
        if screen.is_none_or(|s| (s.width, s.height) != (area.width, area.height)) {
            self.normal.set(Some([area.x, area.y, area.width, area.height]));
        }
    }

    /// The divider has a page of its own, which sets the cursor.
    pub fn show_divider_cursor(&self, _on: bool) {}

    /// Paints what is between the panes, with a line around the active one.
    pub fn paint(&self, marked: Option<Area>) {
        let theme = self.frame.theme_color(sys::cef_color_id_t::CEF_ColorPrimaryBackground as i32).to_le_bytes();
        let dark = theme[..3].iter().map(|part| u32::from(*part)).sum::<u32>() < 3 * 128;
        // These match ui.html.
        let (background, accent) = if dark { (0xFF2B_2F36, 0xFF8A_B4F8) } else { (0xFFFF_FFFF, 0xFF0B_57D0) };
        self.frame.set_background_color(background);
        for slot in self.slots.borrow().iter() {
            let on = slot.visible && Some(slot.area.grow(panes::line(1.0))) == marked;
            slot.holder.set_background_color(if on { accent } else { background });
        }
        if marked.is_some() == self.divider.borrow().is_some() {
            return;
        }
        if marked.is_none() {
            if let Some(old) = self.divider.take() {
                self.frame.remove_child_view(Some(&mut Part::from(&old)));
            }
        } else {
            let html = BASE64_STANDARD.encode(DIVIDER.replace("<script>", &format!("<script>{BRIDGE}")));
            match make_page(
                Who::Divider,
                self.id,
                &format!("data:text/html;base64,{html}"),
                &Arc::default(),
                self.private,
            ) {
                Ok(page) => {
                    self.frame.add_child_view(Some(&mut Part::from(&page)));
                    self.divider.replace(Some(page));
                }
                Err(error) => eprintln!("{error}"),
            }
        }
        arrange(&self.frame, &self.slots, self.divider.borrow().as_ref());
    }

    /// Lays the toolbar over the window. Only `parts` of it show, but the mouse can't reach the page under the rest. So it
    /// only gets all the room while a menu is open, when a click anywhere closes that.
    pub fn place_toolbar(&self, toolbar: &View, whole: Area, parts: &[Area], menu: bool) -> AnyResult {
        let area = if menu { whole } else { *parts.first().unwrap_or(&whole) };
        if let Some(bar) = &toolbar.bar {
            bar.set_bounds(Some(&Rect { x: area.x, y: area.y, width: area.width, height: area.height }));
        }
        Ok(())
    }

    /// The toolbar is always in front.
    pub fn raise(&self, _toolbar: &View) -> AnyResult {
        Ok(())
    }

    /// Remembers where the next window opens, `shift` pixels down and to the right of this one.
    pub fn save_place(&self, data_dir: &Path, shift: i32) -> AnyResult {
        let (maximized, area) = (self.is_maximized(), self.frame.bounds());
        let file = data_dir.join(PLACE);
        let old = (maximized || self.frame.is_fullscreen() == 1)
            .then(|| self.normal.get().or_else(|| read_place(&file).map(|(area, _)| area)))
            .flatten();
        let area = old.unwrap_or([area.x, area.y, area.width, area.height]);
        let area = [area[0] + shift, area[1] + shift, area[2], area[3]];
        Ok(fs::write(file, json!((area, maximized)).to_string())?)
    }

    pub fn open_file(&self, path: &Path) {
        if let Err(error) = native::open(path.as_os_str()) {
            eprintln!("{error}");
        }
    }

    /// Asks where to save a file, and hands over the answer later. `None` if the user changed their mind.
    pub fn ask_where(
        &self,
        name: String,
        answer: impl FnOnce(std::result::Result<Option<PathBuf>, String>) + Send + 'static,
    ) {
        let host = self.slots.borrow().iter().find(|slot| slot.visible).and_then(|slot| slot.page.browser()?.host());
        let Some(host) = host else { return answer(Err("There is no page to ask from.".into())) };
        let start = native::downloads_dir().join(name);
        let answer: Answer = Rc::new(RefCell::new(Some(Box::new(answer))));
        let start = start.to_string_lossy();
        let mut chosen = Chosen::new(answer);
        host.run_file_dialog(FileDialogMode::SAVE, None, Some(&start.as_ref().into()), None, Some(&mut chosen));
    }
}

type Answer = Rc<RefCell<Option<Box<dyn FnOnce(std::result::Result<Option<PathBuf>, String>)>>>>;

wrap_run_file_dialog_callback! {
    struct Chosen {
        answer: Answer,
    }

    impl RunFileDialogCallback {
        fn on_file_dialog_dismissed(&self, file_paths: Option<&mut CefStringList>) {
            let file = file_paths.and_then(|list| std::mem::take(list).into_iter().next()).map(PathBuf::from);
            if let Some(answer) = self.answer.take() {
                answer(Ok(file));
            }
        }
    }
}

fn read_place(file: &Path) -> Option<([i32; 4], bool)> {
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

/// Tells if another window is using the same data. They are all part of this program.
pub struct Lock;

impl Lock {
    pub fn is_only_window(&self) -> AnyResult<bool> {
        Ok(WINDOWS.with_borrow(|all| all.len()) <= 1)
    }
}

/// Opens another window.
pub fn open_window(private: bool) -> AnyResult {
    let args = private.then(|| PRIVATE.to_string()).into_iter().collect();
    post_task(ThreadId::UI, Some(&mut OpenWindow::new(args)));
    Ok(())
}

wrap_task! {
    struct OpenWindow {
        args: Vec<String>,
    }

    impl Task {
        fn execute(&self) {
            let id = NEXT_WINDOW.fetch_add(1, Relaxed) as u32;
            window_create_top_level(Some(&mut MainWindow::new(id, self.args.clone(), Arc::new(AtomicI32::new(400)))));
        }
    }
}

/// The process that has to end before another Charlotte can use the same data.
pub fn process(_browser: &Browser) -> u32 {
    std::process::id()
}

pub fn open_tasks(browser: &Browser) -> AnyResult {
    tasks::open(browser.window.id)
}

/// Kinds of data that the engine keeps.
#[derive(Clone, Copy, Default)]
pub struct Kinds {
    /// Also what it remembers of forms.
    pub history: bool,
    pub downloads: bool,
    /// Everything that sites keep.
    pub cookies: bool,
    pub cache: bool,
}

/// Deletes what the engine has. `done` hears if that worked. It keeps no history or list of downloads here.
// shortcut: CEF can't delete by time, so cookies and the cache always go completely.
// shortcut: what sites keep besides cookies is only deleted for the sites that are open. Delete the folders at the next start.
pub fn clear(browser: &Browser, what: Kinds, _start: u64, _end: u64, done: impl FnOnce(bool) + 'static) -> AnyResult {
    let host = browser.toolbar.host()?;
    let context = host.request_context().ok_or("The engine has no data.")?;
    if what.cache {
        context.clear_http_cache(Some(&mut Emptied::new())); // The engine crashes without someone to tell.
    }
    if what.cookies {
        for view in browser.tabs.iter().filter_map(|tab| tab.view.as_ref()) {
            if let Some(origin) = crate::vault::origin(&view.url()?) {
                let what = json!({ "origin": origin, "storageTypes": "all" });
                devtools::ask(&view.core, "Storage.clearDataForOrigin", what, |_| ());
            }
        }
        let cookies = context.cookie_manager(None).ok_or("The engine has no cookies.")?;
        let done: Done = Rc::new(RefCell::new(Some(Box::new(done))));
        if cookies.delete_cookies(None, None, Some(&mut Deleted::new(done.clone()))) != 1
            && let Some(done) = done.take()
        {
            done(false);
        }
    } else {
        done(true);
    }
    Ok(())
}

type Done = Rc<RefCell<Option<Box<dyn FnOnce(bool)>>>>;

wrap_completion_callback! {
    struct Emptied {}

    impl CompletionCallback {}
}

wrap_delete_cookies_callback! {
    struct Deleted {
        done: Done,
    }

    impl DeleteCookiesCallback {
        fn on_complete(&self, _num_deleted: std::os::raw::c_int) {
            if let Some(done) = self.done.take() {
                done(true);
            }
        }
    }
}

/// Makes a page that is nowhere yet.
fn make_page(who: Who, window: u32, url: &str, shield: &Arc<shield::Page>, private: bool) -> AnyResult<BrowserView> {
    let mut client = PageClient::new(who, Proxy(window), shield.clone());
    let background_color = match who {
        Who::Toolbar => 0,           // For the shadow of its menus.
        Who::Home(_) => 0xFF0E_1420, // Until the page is there.
        _ => 0xFFFF_FFFF,
    };
    let settings = BrowserSettings { background_color, ..Default::default() };
    let mut context = private.then(|| {
        PRIVATE_DATA.with_borrow_mut(|data| {
            data.get_or_insert_with(|| {
                request_context_create_context(Some(&RequestContextSettings::default()), None)
                    .expect("the engine makes contexts")
            })
            .clone()
        })
    });
    let (url, mut delegate) = (CefString::from(url), PageDelegate::new(who == Who::Divider));
    let (client, settings, delegate) = (Some(&mut client), Some(&settings), Some(&mut delegate));
    browser_view_create(client, Some(&url), settings, None, context.as_mut(), delegate)
        .ok_or_else(|| "The engine can't make a page.".into())
}

/// Everything that one window's pages have in common.
struct Place<'a> {
    window: u32,
    frame: &'a Shell,
    slots: &'a Slots,
    divider: &'a Divider,
    private: bool,
}

impl<'a> Place<'a> {
    fn of(browser: &'a Browser) -> Self {
        let Window { id, frame, slots, divider, private, .. } = &browser.window;
        Self { window: *id, frame, slots, divider, private: *private }
    }

    /// Makes a hidden page.
    fn open(&self, who: Who, url: &str, shield: &Arc<shield::Page>) -> AnyResult<View> {
        let page = make_page(who, self.window, url, shield, self.private)?;
        let mut part = Part::from(&page);
        let bar = if who == Who::Toolbar {
            part.set_background_color(0);
            let bar = self.frame.add_overlay_view(Some(&mut part), DockingMode::CUSTOM, 1);
            Some(bar.ok_or("The window has no room for the toolbar.")?)
        } else {
            None
        };
        let holder = if bar.is_none() {
            let holder = panel_create(None).ok_or("The engine can't make a panel.")?;
            holder.set_visible(0);
            fill(&holder, 0);
            holder.add_child_view(Some(&mut part));
            self.frame.add_child_view(Some(&mut Part::from(&holder)));
            Some(holder)
        } else {
            None
        };
        let core = page.browser().ok_or("The engine didn't open the page.")?;
        if let Some(holder) = holder.clone() {
            let (number, page) = (core.identifier(), page.clone());
            let slot = Slot { number, page, holder, area: Area::default(), visible: false };
            self.slots.borrow_mut().push(slot);
        }
        Ok(View {
            page,
            holder,
            core,
            frame: self.frame.clone(),
            slots: self.slots.clone(),
            divider: self.divider.clone(),
            bar,
            target: RefCell::default(),
            playing: Rc::default(),
            asking: Rc::default(),
            checked: RefCell::default(),
            frozen: Cell::new(false),
        })
    }

    /// One of the browser's own pages. Only they get a channel to the browser, so they never go anywhere else.
    fn open_trusted(&self, who: Who, html: &str) -> AnyResult<View> {
        let html = BASE64_STANDARD.encode(trusted_html(html, BRIDGE));
        self.open(who, &format!("data:text/html;charset=utf-8;base64,{html}"), &Arc::default())
    }
}

/// Makes a hidden page for a tab, and tells the browser what happens in it.
pub fn open_page(browser: &Browser, id: u32, area: Area, page: &Arc<shield::Page>) -> AnyResult<View> {
    let view = Place::of(browser).open(Who::Tab(id), "", page)?;
    view.place(area)?;
    let (proxy, playing, asking, core) = (browser.proxy.clone(), view.playing.clone(), view.asking.clone(), &view.core);
    devtools::listen(core, move |core, event, about| match event {
        "Page.javascriptDialogOpening" => asking.set(true),
        "Page.javascriptDialogClosed" => asking.set(false),
        "Page.domContentEventFired" => has_text(core, id, &proxy),
        "Runtime.bindingCalled" => {
            let note = about["payload"].as_str().filter(|note| note.len() <= MAX_NOTE);
            let (Some(note), Some(context)) = (note, about["executionContextId"].as_i64()) else { return };
            if let Some(sound) = note.strip_prefix("sound ") {
                playing.set(sound == "on");
                send(&proxy, Msg::Audio(id, sound == "on"));
            } else if let Ok(note) = serde_json::from_str(note) {
                send(&proxy, Msg::Form(id, context, place_of(core), note));
            }
        }
        _ => {}
    });
    let source = format!("{}\n{SOUNDS}", include_str!("../fill.js"));
    let script = json!({ "source": source, "worldName": WORLD, "runImmediately": true });
    devtools::ask(core, "Page.addScriptToEvaluateOnNewDocument", script, |_| ());
    Ok(view)
}

/// The text of a page is there, so our script can start to tell about it.
fn has_text(core: &Engine, tab: u32, proxy: &Proxy) {
    LISTENING.with_borrow_mut(|all| all.insert(core.identifier()));
    // Bindings only follow to new pages after `Runtime.enable`, which sites can notice. So each page gets its own.
    devtools::ask(core, "Runtime.removeBinding", json!({ "name": "charlotteNote" }), |_| ());
    let binding = json!({ "name": "charlotteNote", "executionContextName": WORLD });
    devtools::ask(core, "Runtime.addBinding", binding, |_| ());
    send(proxy, Msg::DomReady(tab));
}

/// Makes the Home Tab of a pane.
pub fn open_home(browser: &Browser, pane: usize) -> AnyResult<View> {
    Place::of(browser).open_trusted(Who::Home(pane), include_str!("../home.html"))
}

/// Builds the toolbar again after a crash.
pub fn open_toolbar(browser: &Browser) -> AnyResult<View> {
    Place::of(browser).open_trusted(Who::Toolbar, include_str!("../ui.html"))
}

/// Replaces the script that runs before every page in a tab.
pub fn set_focus_script(view: &View, _id: u32, _old: &str, sites: &[String], _proxy: &Proxy) -> AnyResult {
    let script = if sites.is_empty() { String::new() } else { crate::focus_script(sites) };
    devtools::set_script(&view.core, "focus", &script);
    Ok(())
}

pub enum Progress {
    Running,
    Done,
    Canceled,
    /// What went wrong, and whether it can go on from there.
    Stopped(&'static str, bool),
}

/// The last that the engine said about a download.
struct Load {
    url: String,
    received: i64,
    total: i64,
    state: fn() -> Progress,
    controls: Option<DownloadItemCallback>,
    /// Who wants to hear about it.
    listener: Option<(u64, Proxy)>,
    told: Instant,
}

/// A download that is on its way.
pub struct Operation(Rc<RefCell<Load>>);

impl Operation {
    pub fn url(&self) -> AnyResult<String> {
        Ok(self.0.borrow().url.clone())
    }

    pub fn received(&self) -> AnyResult<i64> {
        Ok(self.0.borrow().received)
    }

    /// Not above 0 if the site doesn't say.
    pub fn total(&self) -> AnyResult<i64> {
        Ok(self.0.borrow().total)
    }

    pub fn progress(&self) -> AnyResult<Progress> {
        Ok((self.0.borrow().state)())
    }

    /// Outside of the borrow, because the engine may answer at once.
    fn control(&self, act: impl FnOnce(&DownloadItemCallback)) -> AnyResult {
        let controls = self.0.borrow().controls.clone();
        act(&controls.ok_or("The download hasn't started.")?);
        Ok(())
    }

    pub fn pause(&self) -> AnyResult {
        self.control(|download| download.pause())
    }

    pub fn resume(&self) -> AnyResult {
        self.control(|download| download.resume())
    }

    pub fn cancel(&self) -> AnyResult {
        self.control(|download| download.cancel())
    }

    /// Tells about progress a few times a second, and about every change of state.
    pub fn watch(&self, id: u64, proxy: &Proxy) -> AnyResult {
        self.0.borrow_mut().listener = Some((id, proxy.clone()));
        send(proxy, Msg::Download(id, News::Moved)); // It may be done by now.
        Ok(())
    }
}

/// Lets the engine go on with a new download, once it's known where to. The engine cancels it if this is dropped.
pub struct Waiting(BeforeDownloadCallback, PathBuf);

impl Waiting {
    /// Where the engine would put it.
    pub fn path(&self) -> AnyResult<PathBuf> {
        Ok(self.1.clone())
    }

    pub fn save_to(self, file: &Path) -> AnyResult {
        self.0.cont(Some(&file.to_str().ok_or("The folder has an odd name.")?.into()), 0);
        Ok(())
    }

    pub fn cancel(self) -> AnyResult {
        Ok(())
    }
}

/// A new download with the tab it came from. `None` is the Home Tab.
type Starting = (Option<u32>, Operation, Waiting);

thread_local! {
    static STARTING: RefCell<Vec<(u32, Starting)>> = const { RefCell::new(Vec::new()) };
    /// By the engine's number.
    static LOADS: RefCell<HashMap<u32, Rc<RefCell<Load>>>> = RefCell::default();
}

/// The downloads that the engine has just announced.
pub fn take_starting(browser: &Browser) -> Vec<Starting> {
    STARTING.with_borrow_mut(|all| {
        all.extract_if(.., |(window, _)| *window == browser.window.id).map(|(_, new)| new).collect()
    })
}

/// Only Windows has a second opinion about programs.
pub fn open_warning(_view: &View) -> AnyResult {
    Ok(())
}

fn state(item: &DownloadItem) -> fn() -> Progress {
    if item.is_complete() == 1 {
        || Progress::Done
    } else if item.is_canceled() == 1 {
        || Progress::Canceled
    } else if item.is_interrupted() == 1 {
        match item.interrupt_reason() {
            DownloadInterruptReason::USER_CANCELED => || Progress::Canceled,
            DownloadInterruptReason::FILE_NO_SPACE => {
                || Progress::Stopped("There isn't enough space on the disk.", true)
            }
            DownloadInterruptReason::FILE_ACCESS_DENIED => {
                || Progress::Stopped("Charlotte may not save files in that folder.", false)
            }
            DownloadInterruptReason::FILE_TOO_SHORT
            | DownloadInterruptReason::FILE_HASH_MISMATCH
            | DownloadInterruptReason::SERVER_CONTENT_LENGTH_MISMATCH => {
                || Progress::Stopped("The file arrived damaged.", false)
            }
            DownloadInterruptReason::SERVER_UNAUTHORIZED | DownloadInterruptReason::SERVER_FORBIDDEN => {
                || Progress::Stopped("The site doesn't let you have this file.", false)
            }
            DownloadInterruptReason::SERVER_CERT_PROBLEM => {
                || Progress::Stopped("The site's certificate is wrong.", false)
            }
            DownloadInterruptReason::SERVER_BAD_CONTENT => {
                || Progress::Stopped("The site no longer has this file.", false)
            }
            _ => || Progress::Stopped("The connection was lost.", true),
        }
    } else {
        || Progress::Running
    }
}

wrap_download_handler! {
    struct PageDownloads {
        who: Who,
        proxy: Proxy,
    }

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Engine>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> std::os::raw::c_int {
            1
        }
        fn on_before_download(
            &self,
            _browser: Option<&mut Engine>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> std::os::raw::c_int {
            let (Some(item), Some(callback)) = (download_item, callback) else { return 1 };
            let load = Rc::new(RefCell::new(Load {
                url: CefString::from(&item.url()).to_string(),
                received: item.received_bytes(),
                total: item.total_bytes(),
                state: state(item),
                controls: None,
                listener: None,
                told: Instant::now(),
            }));
            LOADS.with_borrow_mut(|all| all.insert(item.id(), load.clone()));
            let name = text(suggested_name);
            // A site never gets to pick the folder.
            let name = Path::new(&name).file_name().map_or("download".into(), |name| name.to_os_string());
            let waiting = Waiting(callback.clone(), native::downloads_dir().join(name));
            let tab = if let Who::Tab(id) = self.who { Some(id) } else { None };
            STARTING.with_borrow_mut(|all| all.push((self.proxy.0, (tab, Operation(load), waiting))));
            send(&self.proxy, Msg::DownloadStarting);
            1
        }
        fn on_download_updated(
            &self,
            _browser: Option<&mut Engine>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            let Some(load) = LOADS.with_borrow(|all| all.get(&item.id()).cloned()) else { return };
            let mut load = load.borrow_mut();
            let running = item.is_in_progress() == 1;
            (load.received, load.total, load.state) = (item.received_bytes(), item.total_bytes(), state(item));
            if let Some(callback) = callback {
                load.controls = Some(callback.clone());
            }
            if running && load.told.elapsed() < Duration::from_millis(250) {
                return;
            }
            load.told = Instant::now();
            if let Some((id, proxy)) = &load.listener {
                send(proxy, Msg::Download(*id, News::Moved));
            }
            if item.is_complete() == 1 || item.is_canceled() == 1 {
                LOADS.with_borrow_mut(|all| all.remove(&item.id()));
            }
        }
    }
}

/// What the user says to a question of a site.
pub enum Reply {
    No,
    Yes,
    /// The name and password for a site that asks for them before it shows anything.
    SignIn(String, String),
}

struct Question {
    number: u64,
    answer: Box<dyn FnOnce(Reply)>,
}

thread_local! {
    static QUESTIONS: RefCell<Vec<Question>> = const { RefCell::new(Vec::new()) };
    static NEXT_QUESTION: Cell<u64> = const { Cell::new(1) };
}

/// Shows a question in the toolbar. Its text is ours, with only the address from the site.
fn ask_user(proxy: &Proxy, text: &str, sign_in: bool, answer: impl FnOnce(Reply) + 'static) -> u64 {
    let number = NEXT_QUESTION.replace(NEXT_QUESTION.get() + 1);
    QUESTIONS.with_borrow_mut(|all| all.push(Question { number, answer: Box::new(answer) }));
    send(proxy, Msg::Script(Ui::Toolbar, format!("askUser({number}, {}, {sign_in})", json!(text))));
    number
}

/// The user has answered. A question that is gone doesn't matter any more.
pub fn answer(number: u64, reply: Reply) {
    // Outside of the borrow, because the engine may ask the next one at once.
    let found = QUESTIONS.with_borrow_mut(|all| {
        let index = all.iter().position(|question| question.number == number)?;
        Some(all.remove(index))
    });
    if let Some(question) = found {
        (question.answer)(reply);
    }
}

/// What a site wants, from the bits of a list.
fn wishes(asked: u32, names: &[(u32, &str)]) -> String {
    let found: Vec<_> = names.iter().filter(|(bits, _)| asked & bits != 0).map(|(_, name)| *name).collect();
    if found.is_empty() { "use a special feature of this computer".into() } else { found.join(" and ") }
}

const DEVICES: [(u32, &str); 3] =
    [(1, "use your microphone"), (2, "use your camera"), (4 | 8, "see your whole screen")];
const FEATURES: [(u32, &str); 12] = [
    (2 | 4, "use your camera"),
    (16, "see what you copied"),
    (128, "see which fonts you have"),
    (256, "know where you are"),
    (2048, "know when you're away"),
    (4096, "use your microphone"),
    (8192, "use your MIDI devices"),
    (16_384, "download several files"),
    (32_768, "show notifications"),
    (32 | 1_048_576, "use its cookies inside other sites"),
    (16_777_216, "change files on this computer"),
    (33_554_432 | 67_108_864 | 134_217_728, "reach other devices in your network"),
];

wrap_permission_handler! {
    struct PageWishes {
        proxy: Proxy,
        // The engine's number of a question, and ours.
        open: Rc<RefCell<HashMap<u64, u64>>>,
    }

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> std::os::raw::c_int {
            let Some(callback) = callback.map(|callback| callback.clone()) else { return 0 };
            let text = format!("{} wants to {}.", text(requesting_origin), wishes(requested_permissions, &DEVICES));
            ask_user(&self.proxy, &text, false, move |reply| match reply {
                Reply::Yes => callback.cont(requested_permissions),
                _ => callback.cancel(),
            });
            1
        }
        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Engine>,
            prompt_id: u64,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> std::os::raw::c_int {
            let Some(callback) = callback.map(|callback| callback.clone()) else { return 0 };
            let text = format!("{} wants to {}.", text(requesting_origin), wishes(requested_permissions, &FEATURES));
            let number = ask_user(&self.proxy, &text, false, move |reply| {
                let yes = matches!(reply, Reply::Yes);
                callback.cont(if yes { PermissionRequestResult::ACCEPT } else { PermissionRequestResult::DENY });
            });
            self.open.borrow_mut().insert(prompt_id, number);
            1
        }
        fn on_dismiss_permission_prompt(
            &self,
            _browser: Option<&mut Engine>,
            prompt_id: u64,
            _result: PermissionRequestResult,
        ) {
            if let Some(number) = self.open.borrow_mut().remove(&prompt_id) {
                QUESTIONS.with_borrow_mut(|all| all.retain(|question| question.number != number));
                send(&self.proxy, Msg::Script(Ui::Toolbar, format!("forgetQuestion({number})")));
            }
        }
    }
}

wrap_task! {
    struct AskSignIn {
        proxy: Proxy,
        text: String,
        callback: AuthCallback,
    }

    impl Task {
        fn execute(&self) {
            let callback = self.callback.clone();
            ask_user(&self.proxy, &self.text, true, move |reply| match reply {
                Reply::SignIn(name, password) => {
                    callback.cont(Some(&name.as_str().into()), Some(&password.as_str().into()));
                }
                _ => callback.cancel(),
            });
        }
    }
}

wrap_client! {
    struct PageClient {
        who: Who,
        proxy: Proxy,
        shield: Arc<shield::Page>,
    }

    impl Client {
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(PageMenu::new(self.who, self.proxy.clone()))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(PageDisplay::new(self.who, self.proxy.clone()))
        }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(PageDownloads::new(self.who, self.proxy.clone()))
        }
        fn drag_handler(&self) -> Option<DragHandler> {
            (self.who == Who::Toolbar).then(|| ToolbarDrag::new(self.proxy.clone()))
        }
        fn find_handler(&self) -> Option<FindHandler> {
            Some(PageFind::new(self.proxy.clone()))
        }
        fn focus_handler(&self) -> Option<FocusHandler> {
            Some(PageFocus::new(self.who, self.proxy.clone()))
        }
        fn keyboard_handler(&self) -> Option<KeyboardHandler> {
            (self.who != Who::Popup).then(|| PageKeys::new(self.who, self.proxy.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(PageLife::new(self.who, self.proxy.clone()))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(PageLoad::new(self.who, self.proxy.clone(), self.shield.clone()))
        }
        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(PageWishes::new(self.proxy.clone(), Rc::default()))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            (self.who != Who::Popup).then(|| PageRequests::new(self.who, self.proxy.clone(), self.shield.clone()))
        }
    }
}

/// Our own entries in the engine's menu of a page.
const OPEN_LINK: i32 = 26_500;
const SAVE_LINK: i32 = 26_501;
const SAVE_IMAGE: i32 = 26_502;
const COPY_LINK: i32 = 26_503;
const INSPECT: i32 = 26_504;

/// Opens the engine's own developer tools in a window of their own, at this place of the page if there is one.
fn inspect(host: &BrowserHost, proxy: &Proxy, at: Option<&Point>) {
    let mut client = PageClient::new(Who::Popup, proxy.clone(), Arc::default());
    host.show_dev_tools(None, Some(&mut client), None, at);
}

wrap_context_menu_handler! {
    struct PageMenu {
        who: Who,
        proxy: Proxy,
    }

    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            _browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            let (Some(params), Some(model), Who::Tab(_)) = (params, model, self.who) else { return };
            let mut entries = Vec::new();
            if is_web(&CefString::from(&params.link_url()).to_string()) {
                entries.extend([
                    (OPEN_LINK, "Open link in new tab"),
                    (COPY_LINK, "Copy link address"),
                    (SAVE_LINK, "Save link as..."),
                ]);
            }
            if params.has_image_contents() == 1 {
                entries.push((SAVE_IMAGE, "Save image as..."));
            }
            model.add_separator();
            model.add_item(INSPECT, Some(&"Inspect element".into()));
            if entries.is_empty() {
                return;
            }
            model.insert_separator_at(0);
            for (index, (id, label)) in entries.into_iter().enumerate() {
                model.insert_item_at(index, id, Some(&label.into()));
            }
        }
        fn on_context_menu_command(
            &self,
            browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            command_id: std::os::raw::c_int,
            _event_flags: EventFlags,
        ) -> std::os::raw::c_int {
            let (Some(browser), Some(params), Who::Tab(tab)) = (browser, params, self.who) else { return 0 };
            let link = CefString::from(&params.link_url());
            match command_id {
                OPEN_LINK => send(&self.proxy, Msg::Link(tab, link.to_string())),
                COPY_LINK => copy(browser, &link.to_string()),
                INSPECT => {
                    let at = Point { x: params.xcoord(), y: params.ycoord() };
                    browser.host().into_iter().for_each(|host| inspect(&host, &self.proxy, Some(&at)));
                }
                SAVE_LINK => browser.host().into_iter().for_each(|host| host.start_download(Some(&link))),
                SAVE_IMAGE => {
                    let image = CefString::from(&params.source_url());
                    browser.host().into_iter().for_each(|host| host.start_download(Some(&image)));
                }
                _ => return 0,
            }
            1
        }
    }
}

/// Puts text on the clipboard, by way of the page's own copying.
fn copy(browser: &Engine, text: &str) {
    let script = format!(
        "{{ const put = e => {{ e.clipboardData.setData('text/plain', {}); e.preventDefault(); e.stopImmediatePropagation(); }};
        addEventListener('copy', put, true); document.execCommand('copy'); removeEventListener('copy', put, true); }}",
        json!(text)
    );
    devtools::ask(browser, "Runtime.evaluate", json!({ "expression": script, "userGesture": true }), |_| ());
}

wrap_display_handler! {
    struct PageDisplay {
        who: Who,
        proxy: Proxy,
    }

    impl DisplayHandler {
        fn on_title_change(&self, browser: Option<&mut Engine>, title: Option<&CefString>) {
            match self.who {
                Who::Tab(id) => send(&self.proxy, Msg::Title(id, text(title))),
                // The engine makes these windows, but doesn't name them.
                Who::Popup => {
                    if let Some(window) = browser_view_get_for_browser(browser).and_then(|view| view.window()) {
                        window.set_title(title);
                    }
                }
                _ => {}
            }
        }
        fn on_address_change(&self, _browser: Option<&mut Engine>, frame: Option<&mut Frame>, _url: Option<&CefString>) {
            if let Who::Tab(id) = self.who
                && frame.is_some_and(|f| f.is_main() == 1)
            {
                send(&self.proxy, Msg::Changed(id));
            }
        }
        fn on_favicon_urlchange(&self, browser: Option<&mut Engine>, icon_urls: Option<&mut CefStringList>) {
            let (Who::Tab(id), Some(browser)) = (self.who, browser) else { return };
            let url = icon_urls.and_then(|list| std::mem::take(list).into_iter().next()).unwrap_or_default();
            if let Some(host) = browser.host() {
                let mut done = GotIcon::new(id, self.proxy.clone());
                host.download_image(Some(&url.as_str().into()), 1, 32, 0, Some(&mut done));
            }
        }
        fn on_fullscreen_mode_change(&self, _browser: Option<&mut Engine>, fullscreen: std::os::raw::c_int) {
            if let Who::Tab(id) = self.who {
                send(&self.proxy, Msg::Fullscreen(id, fullscreen == 1));
            }
        }
        fn on_console_message(
            &self,
            browser: Option<&mut Engine>,
            _level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: std::os::raw::c_int,
        ) -> std::os::raw::c_int {
            if let (Who::Divider, Some(x)) = (self.who, text(message).strip_prefix("ipc ").and_then(|x| x.parse().ok())) {
                post(self.proxy.0, Event::Divide(x), Duration::ZERO);
            }
            if let (Who::Tasks, Some(browser), Some(command)) = (self.who, browser, text(message).strip_prefix("ipc ")) {
                tasks::command(browser, command);
            }
            // Whatever a site says, it isn't a command.
            if let Some(ui) = self.who.ui() {
                let message = text(message);
                match message.strip_prefix("ipc ") {
                    Some(command) => send(&self.proxy, Msg::Command(ui, command.into())),
                    None => eprintln!("{message}"),
                }
            }
            1 // Never into CEF's log file.
        }
    }
}

fn svg_icon(url: &str) -> Option<String> {
    if url.starts_with("data:image/svg+xml") {
        return (url.len() <= MAX_ICON_BYTES).then(|| url.into());
    }
    let reply =
        net::get_up_to(url, MAX_ICON_BYTES).inspect_err(|error| eprintln!("No icon from {url}: {error}")).ok()?;
    let svg = reply.content_type == "image/svg+xml" && reply.bytes.len() < MAX_ICON_BYTES;
    svg.then(|| format!("data:image/svg+xml;base64,{}", BASE64_STANDARD.encode(reply.bytes)))
}

wrap_download_image_callback! {
    struct GotIcon {
        tab: u32,
        proxy: Proxy,
    }

    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            image_url: Option<&CefString>,
            _http_status_code: std::os::raw::c_int,
            image: Option<&mut Image>,
        ) {
            let png = image.and_then(|image| image.as_png(1.0, 1, None, None)).map(|png| {
                let mut bytes = vec![0; png.size()];
                let count = png.data(Some(&mut bytes), 0);
                bytes.truncate(count);
                bytes
            });
            let png = png.filter(|png| !png.is_empty() && png.len() <= MAX_ICON_BYTES);
            let (url, tab, proxy) = (text(image_url), self.tab, self.proxy.clone());
            if let Some(png) = png {
                return send(&proxy, Msg::Icon(tab, format!("data:image/png;base64,{}", BASE64_STANDARD.encode(png))));
            }
            // The engine can't draw an SVG icon of no fixed size. The toolbar can, and as an image it runs no scripts.
            thread::spawn(move || send(&proxy, Msg::Icon(tab, svg_icon(&url).unwrap_or_default())));
        }
    }
}

wrap_drag_handler! {
    struct ToolbarDrag {
        proxy: Proxy,
    }

    impl DragHandler {
        fn on_draggable_regions_changed(
            &self,
            _browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            regions: Option<&[DraggableRegion]>,
        ) {
            post(self.proxy.0, Event::Drag(regions.unwrap_or_default().to_vec()), Duration::ZERO);
        }
    }
}

wrap_find_handler! {
    struct PageFind {
        proxy: Proxy,
    }

    impl FindHandler {
        fn on_find_result(
            &self,
            _browser: Option<&mut Engine>,
            _identifier: std::os::raw::c_int,
            count: std::os::raw::c_int,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: std::os::raw::c_int,
            _final_update: std::os::raw::c_int,
        ) {
            let script = format!("found({active_match_ordinal}, {count})");
            send(&self.proxy, Msg::Script(Ui::Toolbar, script));
        }
    }
}

wrap_focus_handler! {
    struct PageFocus {
        who: Who,
        proxy: Proxy,
    }

    impl FocusHandler {
        // A page that has just loaded must not take the keyboard from someone who types in the address bar.
        fn on_set_focus(&self, _browser: Option<&mut Engine>, source: FocusSource) -> std::os::raw::c_int {
            (self.who != Who::Popup && source == FocusSource::NAVIGATION).into()
        }
        fn on_got_focus(&self, _browser: Option<&mut Engine>) {
            match self.who {
                Who::Tab(id) => send(&self.proxy, Msg::Focused(id)),
                Who::Home(pane) => send(&self.proxy, Msg::HomeFocused(pane)),
                _ => {}
            }
        }
    }
}

/// Whether Ctrl, Shift and Alt are held, and the key that goes down with them.
fn pressed(event: Option<&KeyEvent>) -> Option<(bool, bool, bool, u32)> {
    let event = event.filter(|event| event.type_ == KeyEventType::RAWKEYDOWN)?;
    let held = |bit: u32| event.modifiers & 1 << bit != 0;
    Some((held(2), held(1), held(3), event.windows_key_code as u32))
}

wrap_keyboard_handler! {
    struct PageKeys {
        who: Who,
        proxy: Proxy,
    }

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: Option<&mut Engine>,
            event: Option<&KeyEvent>,
            _os_event: Option<&mut XEvent>,
            _is_keyboard_shortcut: Option<&mut std::os::raw::c_int>,
        ) -> std::os::raw::c_int {
            const PLUS: [u32; 2] = [0xBB, 0x6B];
            const MINUS: [u32; 2] = [0xBD, 0x6D];
            const ZERO: [u32; 2] = [0x30, 0x60];
            let Some((ctrl, shift, alt, key)) = pressed(event) else { return 0 };
            if let Some(msg) = shortcut(ctrl, shift, alt, key) {
                send(&self.proxy, msg);
                return 1;
            }
            // What the engine does by itself on Windows.
            let (Who::Tab(_), Some(host)) = (self.who, browser.and_then(|browser| browser.host())) else { return 0 };
            let zoom = |arg: &str| send(&self.proxy, Msg::Command(Ui::Toolbar, format!("zoom {arg}")));
            match (ctrl, alt, key) {
                (true, false, key) if PLUS.contains(&key) => zoom("in"),
                (true, false, key) if MINUS.contains(&key) => zoom("out"),
                (true, false, key) if ZERO.contains(&key) => host.set_zoom_level(0.0),
                (true, false, 0x43) if shift => inspect(&host, &self.proxy, None), // C
                _ => return 0,
            }
            1
        }
    }
}

wrap_life_span_handler! {
    struct PageLife {
        who: Who,
        proxy: Proxy,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            _popup_id: std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut std::os::raw::c_int>,
        ) -> std::os::raw::c_int {
            let (Who::Tab(id), 1) = (self.who, user_gesture) else { return 1 };
            let url = text(target_url);
            if target_disposition == WindowOpenDisposition::NEW_POPUP {
                // Sign-in popups need their link to the opener, so they get a real window.
                if let Some(client) = client {
                    *client = Some(PageClient::new(Who::Popup, self.proxy.clone(), Arc::default()));
                }
                return 0;
            }
            if is_web(&url) {
                send(&self.proxy, Msg::Link(id, url));
            }
            1
        }
        fn on_after_created(&self, browser: Option<&mut Engine>) {
            if let Some(browser) = browser.filter(|_| self.who != Who::Popup) {
                devtools::connect(browser);
            }
            PAGES.fetch_add(1, Relaxed);
        }
        fn on_before_close(&self, browser: Option<&mut Engine>) {
            let mut unloaded = false;
            if let Some(browser) = browser {
                devtools::disconnect(browser);
                LISTENING.with_borrow_mut(|all| all.remove(&browser.identifier()));
                unloaded = UNLOADED.with_borrow_mut(|all| all.remove(&browser.identifier()));
            }
            // A page that closes itself takes its tab with it.
            if let (Who::Tab(id), false) = (self.who, unloaded) {
                send(&self.proxy, Msg::CloseTab(id));
            }
            if PAGES.fetch_sub(1, Relaxed) == 1 {
                quit_message_loop();
            }
        }
    }
}

wrap_load_handler! {
    struct PageLoad {
        who: Who,
        proxy: Proxy,
        shield: Arc<shield::Page>,
    }

    impl LoadHandler {
        fn on_load_start(&self, _browser: Option<&mut Engine>, frame: Option<&mut Frame>, _transition: TransitionType) {
            if frame.is_some_and(|f| f.is_main() == 1) {
                shield::arrived(&self.shield);
            }
        }
        fn on_load_end(&self, browser: Option<&mut Engine>, frame: Option<&mut Frame>, _status: std::os::raw::c_int) {
            if let (Who::Tab(id), Some(browser), Some(1)) = (self.who, browser, frame.map(|f| f.is_main()))
                && !LISTENING.with_borrow(|all| all.contains(&browser.identifier()))
            {
                has_text(browser, id, &self.proxy);
            }
        }
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Engine>,
            is_loading: std::os::raw::c_int,
            _can_go_back: std::os::raw::c_int,
            _can_go_forward: std::os::raw::c_int,
        ) {
            if let Who::Tab(id) = self.who {
                send(&self.proxy, Msg::Loading(id, is_loading == 1));
                send(&self.proxy, Msg::Changed(id)); // Back and forward may be possible now.
            }
        }
    }
}

wrap_request_handler! {
    struct PageRequests {
        who: Who,
        proxy: Proxy,
        shield: Arc<shield::Page>,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            browser: Option<&mut Engine>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: std::os::raw::c_int,
            _is_redirect: std::os::raw::c_int,
        ) -> std::os::raw::c_int {
            let (Some(browser), Some(frame), Some(request)) = (browser, frame, request) else { return 1 };
            let Who::Tab(id) = self.who else {
                // The engine doesn't let a page open a `data:` address itself, so ours can only be the one we gave it.
                return (!CefString::from(&request.url()).to_string().starts_with("data:text/html;")).into();
            };
            let main = frame.is_main() == 1;
            match shield::before_browse(browser, main, request, &self.shield) {
                None => return 0,
                Some(Detour::Clean(url)) => {
                    post_task(ThreadId::UI, Some(&mut Go::new(browser.clone(), url)));
                }
                Some(Detour::Danger(url)) if main => send(&self.proxy, Msg::Danger(id, url)),
                Some(Detour::Danger(_)) => {}
            }
            1
        }
        /// Ctrl+click and the middle button.
        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: std::os::raw::c_int,
        ) -> std::os::raw::c_int {
            let url = text(target_url);
            if let (Who::Tab(id), 1, true) = (self.who, user_gesture, is_web(&url)) {
                // The page's own script says what the link is called, and that takes a little longer.
                let behind = target_disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB;
                post(self.proxy.0, Event::Msg(Msg::Link(id, url)), Duration::from_millis(if behind { 60 } else { 0 }));
            }
            1
        }
        fn resource_request_handler(
            &self,
            _browser: Option<&mut Engine>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: std::os::raw::c_int,
            is_download: std::os::raw::c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            let Who::Tab(id) = self.who else { return None };
            // shortcut: requests of service workers belong to no page and aren't checked, and neither are web sockets. The
            // first need a handler for the whole engine.
            (is_download == 0).then(|| shield::watch(self.shield.clone(), self.proxy.clone(), id))
        }
        fn on_document_available_in_main_frame(&self, browser: Option<&mut Engine>) {
            if let (Who::Tab(_), Some(browser)) = (self.who, browser) {
                shield::start_sweeping(browser, &self.shield);
            }
        }
        // On one of the engine's threads.
        fn auth_credentials(
            &self,
            _browser: Option<&mut Engine>,
            _origin_url: Option<&CefString>,
            is_proxy: std::os::raw::c_int,
            host: Option<&CefString>,
            port: std::os::raw::c_int,
            _realm: Option<&CefString>,
            _scheme: Option<&CefString>,
            callback: Option<&mut AuthCallback>,
        ) -> std::os::raw::c_int {
            let (Who::Tab(_), Some(callback)) = (self.who, callback) else { return 0 };
            let kind = if is_proxy == 1 { "The proxy " } else { "" };
            let text = format!("{kind}{}:{port} asks for a name and password.", text(host));
            post_task(ThreadId::UI, Some(&mut AskSignIn::new(self.proxy.clone(), text, callback.clone())));
            1
        }
        fn on_certificate_error(
            &self,
            _browser: Option<&mut Engine>,
            _cert_error: Errorcode,
            request_url: Option<&CefString>,
            _ssl_info: Option<&mut Sslinfo>,
            _callback: Option<&mut Callback>,
        ) -> std::os::raw::c_int {
            send(&self.proxy, Msg::BadCertificate(text(request_url)));
            0 // The page doesn't load.
        }
        fn on_render_process_unresponsive(
            &self,
            _browser: Option<&mut Engine>,
            _callback: Option<&mut UnresponsiveProcessCallback>,
        ) -> std::os::raw::c_int {
            if let Who::Tab(id) = self.who {
                send(&self.proxy, Msg::Hung(id, true));
            }
            1
        }
        fn on_render_process_responsive(&self, _browser: Option<&mut Engine>) {
            if let Who::Tab(id) = self.who {
                send(&self.proxy, Msg::Hung(id, false));
            }
        }
        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Engine>,
            status: TerminationStatus,
            error_code: std::os::raw::c_int,
            _error_string: Option<&CefString>,
        ) {
            eprintln!("A page's process ended: {status:?} {error_code}");
            match (self.who, self.who.ui()) {
                (_, Some(ui)) => send(&self.proxy, Msg::Failed(ui)),
                (Who::Tab(id), _) => send(&self.proxy, Msg::Hung(id, true)),
                _ => {}
            }
        }
    }
}

wrap_task! {
    struct Go {
        browser: Engine,
        url: String,
    }

    impl Task {
        fn execute(&self) {
            if let Some(frame) = self.browser.main_frame() {
                frame.load_url(Some(&self.url.as_str().into()));
            }
        }
    }
}

wrap_browser_view_delegate! {
    struct PageDelegate {
        divider: bool,
    }

    impl ViewDelegate {
        fn preferred_size(&self, _view: Option<&mut Part>) -> Size {
            // Pages share the room that the divider leaves.
            Size { width: if self.divider { panes::GAP as i32 } else { 1 }, height: 1 }
        }
    }

    impl BrowserViewDelegate {
        fn browser_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::ALLOY // Only the page, without any of Chrome's own interface.
        }
    }
}

wrap_window_delegate! {
    struct MainWindow {
        id: u32,
        args: Vec<String>,
        min_width: Arc<AtomicI32>,
    }

    impl ViewDelegate {
        fn minimum_size(&self, _view: Option<&mut Part>) -> Size {
            Size { width: self.min_width.load(Relaxed), height: 300 }
        }
    }

    impl PanelDelegate {}

    impl WindowDelegate {
        fn on_window_created(&self, window: Option<&mut Shell>) {
            let Some(window) = window else { return };
            WINDOWS.with_borrow_mut(|all| all.insert(self.id, None));
            match open_browser(window, self.id, self.args.clone(), self.min_width.clone()) {
                Ok(browser) => {
                    WINDOWS.with_borrow_mut(|all| all.insert(self.id, Some(browser)));
                    window.show();
                    post(self.id, Event::Resized, Duration::ZERO);
                }
                Err(error) => {
                    WINDOWS.with_borrow_mut(|all| all.remove(&self.id));
                    native::show_error(&error.to_string());
                    window.close();
                }
            }
        }
        fn on_window_bounds_changed(&self, _window: Option<&mut Shell>, _new_bounds: Option<&Rect>) {
            post(self.id, Event::Resized, Duration::ZERO);
        }
        /// Keys that no page gets, because a click beside the tabs takes the keyboard away from all of them.
        fn on_key_event(&self, _window: Option<&mut Shell>, event: Option<&KeyEvent>) -> std::os::raw::c_int {
            let Some(msg) = pressed(event).and_then(|(ctrl, shift, alt, key)| shortcut(ctrl, shift, alt, key)) else {
                return 0;
            };
            send(&Proxy(self.id), msg);
            1
        }
        fn on_window_activation_changed(&self, _window: Option<&mut Shell>, active: std::os::raw::c_int) {
            post(self.id, Event::Active(active == 1), Duration::ZERO);
        }
        fn initial_bounds(&self, _window: Option<&mut Shell>) -> Rect {
            let place = native::data_dir().and_then(|dir| read_place(&dir.join(PLACE)));
            let [x, y, width, height] = place.map_or([0, 0, 1200, 800], |(area, _)| area);
            let mut place = Rect { x, y, width: width.max(400), height: height.max(300) };
            // The screen it was on may be gone.
            if let Some(screen) = display_get_matching_bounds(Some(&place), 0).map(|display| display.work_area()) {
                (place.width, place.height) = (place.width.min(screen.width), place.height.min(screen.height));
                place.x = place.x.clamp(screen.x, screen.x + screen.width - place.width);
                place.y = place.y.clamp(screen.y, screen.y + screen.height - place.height);
            }
            place
        }
        fn initial_show_state(&self, _window: Option<&mut Shell>) -> ShowState {
            let place = native::data_dir().and_then(|dir| read_place(&dir.join(PLACE)));
            if place.is_some_and(|(_, maximized)| maximized) { ShowState::MAXIMIZED } else { ShowState::NORMAL }
        }
        // ui.html draws the title bar.
        fn is_frameless(&self, _window: Option<&mut Shell>) -> std::os::raw::c_int {
            1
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
        /// The browser decides, because a download may still be on its way.
        fn can_close(&self, _window: Option<&mut Shell>) -> std::os::raw::c_int {
            let gone = WINDOWS.with_borrow(|all| !all.contains_key(&self.id));
            if !gone {
                post(self.id, Event::Close, Duration::ZERO);
            }
            gone.into()
        }
        fn window_runtime_style(&self) -> RuntimeStyle {
            RuntimeStyle::ALLOY
        }
        fn linux_window_properties(
            &self,
            _window: Option<&mut Shell>,
            properties: Option<&mut LinuxWindowProperties>,
        ) -> std::os::raw::c_int {
            name_window(properties)
        }
    }
}

fn name_window(properties: Option<&mut LinuxWindowProperties>) -> std::os::raw::c_int {
    let Some(properties) = properties else { return 0 };
    // The name of the .desktop file, so the system shows our icon.
    properties.wayland_app_id = "charlotte".into();
    properties.wm_class_class = "charlotte".into();
    properties.wm_class_name = "charlotte".into();
    1
}

/// Fills a new window.
fn open_browser(frame: &Shell, id: u32, args: Vec<String>, min_width: Arc<AtomicI32>) -> AnyResult<Browser> {
    let data_dir = native::data_dir().ok_or("There is no home folder.")?;
    let private = args.first().is_some_and(|arg| arg == PRIVATE);
    let restarted = read_restarted(&data_dir, &args)?;
    let slots = Slots::default();
    let divider = Divider::default();
    let window = Window {
        id,
        frame: frame.clone(),
        slots: slots.clone(),
        divider: divider.clone(),
        private,
        min_width,
        minimized: Cell::default(),
        minimized_at: Cell::default(),
        normal: Cell::default(),
        narrow: Cell::default(),
    };
    let place = Place { window: id, frame, slots: &slots, divider: &divider, private };
    let toolbar = place.open_trusted(Who::Toolbar, include_str!("../ui.html"))?;
    Browser::new(Start { window, toolbar, lock: Lock, proxy: Proxy(id), data_dir, private, restarted, args })
}

wrap_browser_process_handler! {
    struct Process;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            OpenWindow::new(std::env::args().skip(1).collect()).execute();
            watch_memory();
        }
        /// Someone started Charlotte again. That one ends, and this one opens the window.
        fn on_already_running_app_relaunch(
            &self,
            command_line: Option<&mut CommandLine>,
            _current_directory: Option<&CefString>,
        ) -> std::os::raw::c_int {
            let sent = command_line.map(|line| CefString::from(&line.switch_value(Some(&ARGS.into()))).to_string());
            let mut args: Vec<String> = sent.and_then(|sent| serde_json::from_str(&sent).ok()).unwrap_or_default();
            args.retain(|arg| !arg.starts_with("--") || arg == PRIVATE);
            // Links from other programs open in the newest window, if it isn't a private one.
            let window = WINDOWS.with_borrow(|all| {
                let mut open: Vec<_> = all.iter().filter_map(|(id, b)| Some((*id, b.as_ref()?))).collect();
                open.retain(|(_, browser)| !browser.private);
                open.into_iter().max_by_key(|(id, _)| *id).map(|(id, browser)| (id, browser.window.frame.clone()))
            });
            if let Some((id, frame)) = window.filter(|_| !args.is_empty() && args.iter().all(|arg| is_web(arg))) {
                args.into_iter().for_each(|url| send(&Proxy(id), Msg::NewTab(url)));
                if frame.is_minimized() == 1 {
                    frame.restore();
                }
                frame.activate();
                return 1;
            }
            post_task(ThreadId::UI, Some(&mut OpenWindow::new(args)));
            1
        }
    }
}

wrap_app! {
    struct Charlotte;

    impl App {
        fn on_before_command_line_processing(&self, kind: Option<&CefString>, line: Option<&mut CommandLine>) {
            // Every site in a process of its own, whatever the engine finds best for this computer.
            if let Some(line) = line.filter(|_| text(kind).is_empty()) {
                line.append_switch(Some(&"site-per-process".into()));
                // The engine drops what we were started with, but a Charlotte that already runs has to hear it.
                let args: Vec<_> = std::env::args().skip(1).collect();
                line.append_switch_with_value(Some(&ARGS.into()), Some(&json!(args).to_string().as_str().into()));
            }
        }
        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(Process::new())
        }
    }
}

/// Asks the page in front for an answer. One that still owes the last answer hangs.
/// The engine looks for that too, but not in pages that its developer tools are connected to, and that's all of ours.
fn check_page(browser: &Browser) -> AnyResult {
    let tab = browser.active_tab();
    let Some(view) = tab.view.as_ref().filter(|view| !tab.home && !tab.hung && !view.asking.get()) else {
        return Ok(());
    };
    if browser.window.is_minimized() {
        return Ok(());
    }
    if view.checked.borrow().strong_count() > 0 {
        send(&browser.proxy, Msg::Hung(tab.id, true));
        return Ok(());
    }
    let owed = Rc::new(());
    *view.checked.borrow_mut() = Rc::downgrade(&owed);
    ask(&view.core, "Runtime.evaluate", json!({ "expression": "0" }), move |_| {
        drop(owed);
        Ok(())
    })
}

/// Tells every window when memory runs short, and when it no longer does.
fn watch_memory() {
    let limit = std::env::var("CHARLOTTE_MEMORY_FULL").ok().and_then(|s| s.parse().ok()).unwrap_or(FULL);
    thread::spawn(move || {
        let mut was = false;
        loop {
            // It has to drop a little further to count as over, so this doesn't flip back and forth.
            let full = native::memory_load() >= if was { limit.saturating_sub(5) } else { limit };
            if full != was {
                (1..NEXT_WINDOW.load(Relaxed)).for_each(|id| send(&Proxy(id as u32), Msg::Memory(full)));
                was = full;
            }
            let ids: Vec<_> = (1..NEXT_WINDOW.load(Relaxed)).collect();
            ids.into_iter().for_each(|id| post(id as u32, Event::Check, Duration::ZERO));
            thread::sleep(MEMORY_CHECK);
        }
    });
}

/// CEF starts this same program for each of its processes. Without a working sandbox, it ends itself.
pub fn run() -> AnyResult {
    native::save_memory();
    api_hash(sys::CEF_API_VERSION_LAST, 0); // Settles the version before anything else.
    let (args, mut app, none) = (args::Args::new(), Charlotte::new(), std::ptr::null_mut());
    native::keep_no_dumps();
    let code = execute_process(Some(args.as_main_args()), Some(&mut app), none);
    if code >= 0 {
        std::process::exit(code);
    }
    if let [first, engine, ..] = &std::env::args().skip(1).collect::<Vec<_>>()[..]
        && first == RESTORED
    {
        native::wait_for_exit(engine.parse()?); // It would only get this window's addresses.
    }
    let engine = native::data_dir().ok_or("There is no home folder.")?.join("engine");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&engine)?;
    let engine = engine.to_str().ok_or("The home folder has an odd name.")?;
    let settings = Settings {
        root_cache_path: engine.into(),
        cache_path: engine.into(),
        command_line_args_disabled: 1, // Such as one that turns the sandbox off.
        // Only for the tests, which drive the browser from outside.
        remote_debugging_port: std::env::var("CHARLOTTE_DEBUG_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(0),
        ..Default::default()
    };
    if initialize(Some(args.as_main_args()), Some(&settings), Some(&mut app), none) != 1 {
        // The Charlotte that is already running has taken over.
        return if get_exit_code() == sys::cef_resultcode_t::CEF_RESULT_CODE_NORMAL_EXIT_PROCESS_NOTIFIED as i32 {
            Ok(())
        } else {
            Err("The engine didn't start.".into())
        };
    }
    run_message_loop();
    shutdown();
    Ok(())
}
