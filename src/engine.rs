//! The engine and the window on Windows: WebView2 in a window of tao. `linux/engine.rs` offers the same on Linux.
use std::{
    cell::{Cell, RefCell},
    fs::File,
    path::{Path, PathBuf},
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use base64::prelude::*;
use serde_json::{Value, json};
use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Event, MouseButton, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    platform::windows::{IconExtWindows, WindowBuilderExtWindows, WindowExtWindows},
    window::{CursorIcon, Fullscreen, Icon, ResizeDirection, Theme, WindowBuilder},
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT},
    Win32::{Foundation::HWND, System::Com::IStream},
    core::{BOOL, HSTRING, Interface, PWSTR, h},
};
use wry::{
    MemoryUsageLevel, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use crate::{
    AnyResult, Browser, Msg, PRIVATE, Start, Ui,
    downloads::{Event as News, is_program},
    forms::{MAX_NOTE, Note, WORLD},
    native,
    panes::Area,
    read_restarted, shield, shortcut, trusted_html,
};

/// What to say when the engine crashes again and again.
pub const STOPS: &str = "The web engine stops right after it starts. Restart the computer, or repair the WebView2 Runtime in Windows' settings.";

const PLACE: &str = "window.json";
/// Every window holds this file, so one can tell if it's the only one.
const LOCK: &str = "windows.lock";
const MAX_ICON_BYTES: usize = 256 * 1024;
/// Memory in use, in percent, from which only one background tab stays loaded. Windows' own signal comes too late: with
/// 64 MB left, everything has been slow for a while.
const FULL: u32 = 90;
const MEMORY_CHECK: Duration = Duration::from_secs(5);

/// Brings messages to the browser, from any thread.
pub type Proxy = EventLoopProxy<Msg>;

/// Runs inside WebView2 callbacks, so it only queues work. It fails only once the app is exiting.
pub fn send(proxy: &Proxy, msg: Msg) {
    let _ = proxy.send_event(msg);
}

/// A page, for questions about it. It doesn't keep the page open.
pub type Core = ICoreWebView2;

/// Asks the engine something about a page. See `shield::ask`.
pub fn ask(core: &Core, method: &str, params: Value, answer: impl FnOnce(Value) -> AnyResult + 'static) -> AnyResult {
    Ok(shield::ask(core, method, params, move |value| {
        if let Err(error) = answer(value) {
            eprintln!("{error}");
        }
        Ok(())
    })?)
}

pub fn version() -> AnyResult<String> {
    Ok(format!("WebView2 engine {}", wry::webview_version()?))
}

/// A page on screen. It closes when this is dropped.
pub struct View(WebView);

impl View {
    pub fn core(&self) -> Core {
        self.0.webview()
    }

    pub fn url(&self) -> AnyResult<String> {
        Ok(self.0.url()?)
    }

    pub fn load(&self, url: &str) -> AnyResult {
        Ok(self.0.load_url(url)?)
    }

    pub fn can_go_back(&self) -> AnyResult<bool> {
        Ok(self.0.can_go_back()?)
    }

    pub fn can_go_forward(&self) -> AnyResult<bool> {
        Ok(self.0.can_go_forward()?)
    }

    pub fn go_back(&self) -> AnyResult {
        Ok(self.0.go_back()?)
    }

    pub fn go_forward(&self) -> AnyResult {
        Ok(self.0.go_forward()?)
    }

    pub fn reload(&self) -> AnyResult {
        Ok(self.0.reload()?)
    }

    pub fn run(&self, script: &str) -> AnyResult {
        Ok(self.0.evaluate_script(script)?)
    }

    pub fn focus(&self) -> AnyResult {
        Ok(self.0.focus()?)
    }

    pub fn place(&self, area: Area) -> AnyResult {
        Ok(self.0.set_bounds(bounds(area))?)
    }

    pub fn show(&self, on: bool) -> AnyResult {
        self.0.set_memory_usage_level(if on { MemoryUsageLevel::Normal } else { MemoryUsageLevel::Low })?;
        Ok(self.0.set_visible(on)?)
    }

    pub fn is_playing(&self) -> AnyResult<bool> {
        let mut playing = BOOL::default();
        unsafe { self.core().cast::<ICoreWebView2_8>()?.IsDocumentPlayingAudio(&mut playing)? };
        Ok(playing.as_bool())
    }

    pub fn mute(&self, on: bool) -> AnyResult {
        unsafe { Ok(self.core().cast::<ICoreWebView2_8>()?.SetIsMuted(on)?) }
    }

    /// Whether pages may run scripts, from the next one on.
    pub fn allow_scripts(&self, on: bool) -> AnyResult {
        unsafe { Ok(self.core().Settings()?.SetIsScriptEnabled(on)?) }
    }

    /// Makes a hidden page use less, without losing anything in it.
    pub fn suspend(&self) -> AnyResult {
        let done = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe { Ok(self.core().cast::<ICoreWebView2_3>()?.TrySuspend(&done)?) }
    }

    pub fn zoom(&self) -> AnyResult<f64> {
        let mut zoom = 1.0;
        unsafe { self.0.controller().ZoomFactor(&mut zoom)? };
        Ok(zoom)
    }

    pub fn set_zoom(&self, zoom: f64) -> AnyResult {
        unsafe { Ok(self.0.controller().SetZoomFactor(zoom)?) }
    }

    pub fn find(&self) -> AnyResult {
        self.focus()?;
        unsafe {
            let options = self.0.environment().cast::<ICoreWebView2Environment15>()?.CreateFindOptions()?;
            let done = FindStartCompletedHandler::create(Box::new(|_| Ok(())));
            Ok(self.core().cast::<ICoreWebView2_28>()?.Find()?.Start(&options, &done)?)
        }
    }

    pub fn print(&self) -> AnyResult {
        Ok(self.0.print()?)
    }

    /// Opens the engine's own developer tools, in a window of their own.
    pub fn inspect(&self, _proxy: &Proxy) -> AnyResult {
        unsafe { Ok(self.core().OpenDevToolsWindow()?) }
    }
}

fn bounds(area: Area) -> Rect {
    Rect {
        position: PhysicalPosition::new(area.x, area.y).into(),
        size: PhysicalSize::new(area.width, area.height).into(),
    }
}

/// The window, and what it draws around the pages. Places are in physical pixels, like those of `Area`.
pub struct Window(tao::window::Window);

impl Window {
    fn handle(&self) -> HWND {
        HWND(self.0.hwnd() as _)
    }

    pub fn size(&self) -> (i32, i32) {
        let size = self.0.inner_size();
        (size.width as i32, size.height as i32)
    }

    pub fn scale(&self) -> f64 {
        self.0.scale_factor()
    }

    pub fn is_minimized(&self) -> bool {
        self.0.is_minimized()
    }

    pub fn is_maximized(&self) -> bool {
        self.0.is_maximized()
    }

    pub fn is_focused(&self) -> bool {
        self.0.is_focused()
    }

    pub fn minimize(&self) {
        self.0.set_minimized(true);
    }

    pub fn maximize(&self, on: bool) {
        self.0.set_maximized(on);
    }

    pub fn set_fullscreen(&self, on: bool) {
        self.0.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
    }

    pub fn set_title(&self, title: &str) {
        self.0.set_title(title);
    }

    /// Lets the mouse, which is down on the upper edge, resize the window.
    pub fn resize_from_top(&self) -> AnyResult {
        Ok(self.0.drag_resize_window(ResizeDirection::North)?)
    }

    pub fn set_min_width(&self, width: i32) {
        native::set_min_width(self.handle(), width);
    }

    pub fn show_divider_cursor(&self, on: bool) {
        self.0.set_cursor_icon(if on { CursorIcon::EwResize } else { CursorIcon::Default });
    }

    /// Paints what is between the panes, with a line around the active one.
    pub fn paint(&self, marked: Option<Area>) {
        // Windows colors are 0xBBGGRR. These match ui.html.
        let (background, accent) =
            if self.0.theme() == Theme::Dark { (0x362F2B, 0xF8B48A) } else { (0xFFFFFF, 0xD0570B) };
        native::paint(self.handle(), background, accent, marked);
    }

    /// Lays the toolbar over the window, but only these parts of it show. `_menu` tells if a menu needs room, which is always
    /// there on Windows.
    pub fn place_toolbar(&self, toolbar: &View, whole: Area, parts: &[Area], _menu: bool) -> AnyResult {
        // Growing it for each menu took the engine up to half a second, with a half-drawn menu.
        native::clip(toolbar.0.hwnd(), parts);
        toolbar.place(whole)
    }

    /// Puts the toolbar in front of the pages.
    pub fn raise(&self, toolbar: &View) -> AnyResult {
        Ok(native::raise(toolbar.0.hwnd())?)
    }

    /// Remembers where the next window opens, `shift` pixels down and to the right of this one.
    pub fn save_place(&self, data_dir: &Path, shift: i32) -> AnyResult {
        self.set_fullscreen(false); // Its size isn't the one to remember.
        let (area, maximized) = native::place(self.handle())?;
        Ok(std::fs::write(data_dir.join(PLACE), json!((area.map(|side| side + shift), maximized)).to_string())?)
    }

    pub fn open_file(&self, path: &Path) {
        native::open_file(self.handle(), path);
    }

    /// Asks where to save a file, and hands over the answer later. `None` if the user changed their mind.
    pub fn ask_where(
        &self,
        name: String,
        answer: impl FnOnce(std::result::Result<Option<PathBuf>, String>) + Send + 'static,
    ) {
        let window = self.0.hwnd();
        thread::spawn(move || answer(native::ask_where(window, &name).map_err(|error| error.to_string())));
    }
}

/// Tells if another window is using the same data.
pub struct Lock(File);

impl Lock {
    fn new(data_dir: &Path) -> AnyResult<Self> {
        let file = File::options().read(true).write(true).create(true).truncate(false).open(data_dir.join(LOCK))?;
        file.lock_shared()?;
        Ok(Self(file))
    }

    pub fn is_only_window(&self) -> AnyResult<bool> {
        self.0.unlock()?;
        let only = self.0.try_lock().is_ok();
        if only {
            self.0.unlock()?; // Windows complains about a file that isn't locked.
        }
        self.0.lock_shared()?;
        Ok(only)
    }
}

/// Opens another window.
pub fn open_window(private: bool) -> AnyResult {
    std::process::Command::new(std::env::current_exe()?).args(private.then_some(PRIVATE)).spawn()?;
    Ok(())
}

/// The process that has to end before another Charlotte can use the same data. 0 if there is none.
pub fn process(browser: &Browser) -> u32 {
    let mut engine = 0;
    // It fails if the engine is gone, and then there is nothing to wait for.
    let _ = unsafe { browser.toolbar.core().BrowserProcessId(&mut engine) };
    engine
}

/// The engine's own window: memory, processor and network use of every tab and process.
pub fn open_tasks(browser: &Browser) -> AnyResult {
    unsafe { Ok(browser.toolbar.core().cast::<ICoreWebView2_6>()?.OpenTaskManagerWindow()?) }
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

/// Deletes what the engine has from between two moments, in milliseconds since 1970. `done` hears if that worked.
pub fn clear(browser: &Browser, what: Kinds, start: u64, end: u64, done: impl FnOnce(bool) + 'static) -> AnyResult {
    let mut kinds = 0;
    for (on, kind) in [
        (what.history, COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY),
        (what.history, COREWEBVIEW2_BROWSING_DATA_KINDS_GENERAL_AUTOFILL),
        (what.downloads, COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY),
        (what.cookies, COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_SITE),
        (what.cache, COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE),
    ] {
        kinds |= if on { kind.0 } else { 0 };
    }
    let mut done = Some(done);
    let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |result| {
        if let Some(done) = done.take() {
            done(result.is_ok());
        }
        Ok(())
    }));
    let (kinds, start, end) = (COREWEBVIEW2_BROWSING_DATA_KINDS(kinds), start as f64 / 1000.0, end as f64 / 1000.0);
    unsafe {
        let profile = browser.toolbar.core().cast::<ICoreWebView2_13>()?.Profile()?;
        Ok(profile.cast::<ICoreWebView2Profile2>()?.ClearBrowsingDataInTimeRange(kinds, start, end, &handler)?)
    }
}

/// Makes a hidden page for a tab, and tells the browser what happens in it.
pub fn open_page(browser: &Browser, id: u32, area: Area, page: &Rc<shield::Page>) -> AnyResult<View> {
    let proxy = &browser.proxy;
    let (titles, loads) = (proxy.clone(), proxy.clone());
    let view = WebViewBuilder::new()
        .with_environment(browser.toolbar.0.environment())
        .with_incognito(browser.private)
        .with_bounds(bounds(area))
        .with_visible(false)
        .with_hotkeys_zoom(true)
        .with_devtools(true) // Only for sites. The browser's own pages can control it.
        .with_document_title_changed_handler(move |title| send(&titles, Msg::Title(id, title)))
        .with_on_page_load_handler(move |event, _| {
            send(&loads, Msg::Loading(id, matches!(event, PageLoadEvent::Started)))
        })
        .build_as_child(&browser.window.0)?;
    connect_page(&view, id, proxy)?;
    connect_downloads(&view.webview(), Some(id), proxy)?;
    let forms = proxy.clone();
    connect_forms(&view.webview(), move |world, url, note| send(&forms, Msg::Form(id, world, url, note)))?;
    let (blocks, dangers) = (proxy.clone(), proxy.clone());
    shield::connect(
        &view.webview(),
        view.environment(),
        &browser.shield,
        page,
        move || send(&blocks, Msg::Blocked(id)),
        move |url| send(&dangers, Msg::Danger(id, url)),
    )?;
    connect_keys(&view, proxy)?;
    connect_failure(&view, proxy, move |kind| {
        (kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE).then_some(Msg::Hung(id, true))
    })?;
    connect_focus(&view, proxy, move || Msg::Focused(id))?;
    Ok(View(view))
}

/// Makes the Home Tab of a pane.
pub fn open_home(browser: &Browser, pane: usize) -> AnyResult<View> {
    let proxy = &browser.proxy;
    let view = trusted_page(WebViewBuilder::new(), Ui::Home(pane), include_str!("home.html"), proxy)
        .with_environment(browser.toolbar.0.environment())
        .with_incognito(browser.private)
        .with_background_color((14, 20, 32, 255)) // Until the page is there.
        .with_visible(false)
        .build_as_child(&browser.window.0)?;
    connect_keys(&view, proxy)?;
    connect_failure(&view, proxy, own_failure(Ui::Home(pane)))?;
    connect_focus(&view, proxy, move || Msg::HomeFocused(pane))?;
    connect_downloads(&view.webview(), None, proxy)?;
    Ok(View(view))
}

/// Builds the toolbar again after a crash.
pub fn open_toolbar(browser: &Browser) -> AnyResult<View> {
    let builder =
        WebViewBuilder::new().with_environment(browser.toolbar.0.environment()).with_incognito(browser.private);
    toolbar_view(builder, &browser.window.0, &browser.proxy)
}

/// Puts fill.js next to every page of this view. `tell` gets its reports, with the address of the page.
fn connect_forms(core: &Core, tell: impl Fn(i64, String, Note) + 'static) -> windows::core::Result<()> {
    let handler = DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |core, args| {
        let (Some(core), Some(args)) = (core, args) else { return Ok(()) };
        let (mut text, mut url) = (PWSTR::null(), PWSTR::null());
        unsafe {
            args.ParameterObjectAsJson(&mut text)?;
            core.Source(&mut url)?;
        }
        let event: Value = serde_json::from_str(&take_pwstr(text)).unwrap_or_default();
        let note = event["payload"].as_str().filter(|note| note.len() <= MAX_NOTE);
        if let (Some(note), Some(context)) = (note, event["executionContextId"].as_i64())
            && let Ok(note) = serde_json::from_str(note)
        {
            tell(context, take_pwstr(url), note);
        }
        Ok(())
    }));
    unsafe {
        core.GetDevToolsProtocolEventReceiver(h!("Runtime.bindingCalled"))?
            .add_DevToolsProtocolEventReceived(&handler, &mut Default::default())?;
        // Bindings only follow to new pages after `Runtime.enable`, which sites can notice. So each page gets its own.
        core.cast::<ICoreWebView2_2>()?.add_DOMContentLoaded(
            &DOMContentLoadedEventHandler::create(Box::new(|core, _| {
                let Some(core) = core else { return Ok(()) };
                shield::ask(&core, "Runtime.removeBinding", json!({ "name": "charlotteNote" }), |_| Ok(()))?;
                let binding = json!({ "name": "charlotteNote", "executionContextName": WORLD });
                shield::ask(&core, "Runtime.addBinding", binding, |_| Ok(()))
            })),
            &mut Default::default(),
        )?;
    }
    shield::ask(core, "Page.enable", json!({}), |_| Ok(()))?;
    let script = json!({ "source": include_str!("fill.js"), "worldName": WORLD, "runImmediately": true });
    shield::ask(core, "Page.addScriptToEvaluateOnNewDocument", script, |_| Ok(()))
}

/// A download that is on its way.
pub struct Operation(ICoreWebView2DownloadOperation);

pub enum Progress {
    Running,
    Done,
    Canceled,
    /// What went wrong, and whether it can go on from there.
    Stopped(&'static str, bool),
}

impl Operation {
    pub fn url(&self) -> AnyResult<String> {
        Ok(text(|p| unsafe { self.0.Uri(p) })?)
    }

    pub fn received(&self) -> AnyResult<i64> {
        let mut received = 0;
        unsafe { self.0.BytesReceived(&mut received)? };
        Ok(received)
    }

    /// Not above 0 if the site doesn't say.
    pub fn total(&self) -> AnyResult<i64> {
        let mut total = 0;
        unsafe { self.0.TotalBytesToReceive(&mut total)? };
        Ok(total)
    }

    pub fn progress(&self) -> AnyResult<Progress> {
        let (mut state, mut reason, mut again) = Default::default();
        unsafe {
            self.0.State(&mut state)?;
            self.0.InterruptReason(&mut reason)?;
            self.0.CanResume(&mut again)?;
        }
        Ok(match (state, reason) {
            (COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, _) => Progress::Done,
            (COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED, COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED) => {
                Progress::Canceled
            }
            (COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED, reason)
                if reason != COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED =>
            {
                Progress::Stopped(failure(reason), again.as_bool())
            }
            _ => Progress::Running,
        })
    }

    pub fn pause(&self) -> AnyResult {
        unsafe { Ok(self.0.Pause()?) }
    }

    pub fn resume(&self) -> AnyResult {
        unsafe { Ok(self.0.Resume()?) }
    }

    pub fn cancel(&self) -> AnyResult {
        unsafe { Ok(self.0.Cancel()?) }
    }

    /// Tells about progress a few times a second, and about every change of state.
    pub fn watch(&self, id: u64, proxy: &Proxy) -> AnyResult {
        let (bytes, states) = (proxy.clone(), proxy.clone());
        let last = Cell::new(Instant::now());
        let progress = BytesReceivedChangedEventHandler::create(Box::new(move |_, _| {
            if last.get().elapsed().as_millis() >= 250 {
                last.set(Instant::now());
                send(&bytes, Msg::Download(id, News::Moved));
            }
            Ok(())
        }));
        let state = StateChangedEventHandler::create(Box::new(move |_, _| {
            send(&states, Msg::Download(id, News::Moved));
            Ok(())
        }));
        unsafe {
            self.0.add_BytesReceivedChanged(&progress, &mut Default::default())?;
            Ok(self.0.add_StateChanged(&state, &mut Default::default())?)
        }
    }
}

/// Lets the engine go on with a new download, once it's known where to.
pub struct Waiting(ICoreWebView2DownloadStartingEventArgs, ICoreWebView2Deferral);

impl Waiting {
    /// Where the engine would put it.
    pub fn path(&self) -> AnyResult<PathBuf> {
        Ok(text(|p| unsafe { self.0.ResultFilePath(p) })?.into())
    }

    pub fn save_to(self, file: &Path) -> AnyResult {
        unsafe {
            self.0.SetResultFilePath(&HSTRING::from(file))?;
            Ok(self.1.Complete()?)
        }
    }

    pub fn cancel(self) -> AnyResult {
        unsafe {
            self.0.SetCancel(true)?;
            Ok(self.1.Complete()?)
        }
    }
}

/// A new download with the tab it came from. `None` is the Home Tab.
type Starting = (Option<u32>, Operation, Waiting);

thread_local! {
    static STARTING: RefCell<Vec<Starting>> = const { RefCell::new(Vec::new()) };
    /// The user wants to see the engine's own list of downloads.
    static ASKED: Cell<bool> = const { Cell::new(false) };
}

/// The downloads that the engine has just announced.
pub fn take_starting(_browser: &Browser) -> Vec<Starting> {
    STARTING.take()
}

/// Opens the engine's own list, where SmartScreen has a question about a program from this page.
pub fn open_warning(view: &View) -> AnyResult {
    ASKED.set(true);
    unsafe { Ok(view.core().cast::<ICoreWebView2_9>()?.OpenDefaultDownloadDialog()?) }
}

/// Takes over the downloads of a page from the engine. Its own list stays closed, unless `ASKED` allows it once.
fn connect_downloads(core: &Core, tab: Option<u32>, proxy: &Proxy) -> AnyResult {
    let proxy = proxy.clone();
    let opened = IsDefaultDownloadDialogOpenChangedEventHandler::create(Box::new(move |core, _| {
        let Some(core) = core else { return Ok(()) };
        let (core, mut open) = (core.cast::<ICoreWebView2_9>()?, BOOL::default());
        unsafe { core.IsDefaultDownloadDialogOpen(&mut open)? };
        if open.as_bool() && !ASKED.take() { unsafe { core.CloseDefaultDownloadDialog() } } else { Ok(()) }
    }));
    unsafe {
        core.cast::<ICoreWebView2_9>()?.add_IsDefaultDownloadDialogOpenChanged(&opened, &mut Default::default())?;
    }
    let handler = DownloadStartingEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            unsafe {
                args.SetHandled(!is_program(Path::new(&text(|p| args.ResultFilePath(p))?)))?;
                let (operation, deferral) = (args.DownloadOperation()?, args.GetDeferral()?);
                STARTING.with_borrow_mut(|list| list.push((tab, Operation(operation), Waiting(args, deferral))));
            }
            send(&proxy, Msg::DownloadStarting);
        }
        Ok(())
    }));
    unsafe { core.cast::<ICoreWebView2_4>()?.add_DownloadStarting(&handler, &mut Default::default())? };
    Ok(())
}

fn text(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> windows::core::Result<String> {
    let mut text = PWSTR::null();
    get(&mut text)?;
    Ok(take_pwstr(text))
}

/// What to say about a download that stopped, and whether to offer another try.
fn failure(reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON) -> &'static str {
    match reason {
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS => "Deleted, because it contains a virus.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => "Windows blocked it as dangerous.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => "There isn't enough space on the disk.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED => "Charlotte may not save files in that folder.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TOO_SHORT
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_HASH_MISMATCH
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CONTENT_LENGTH_MISMATCH => "The file arrived damaged.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN => "The site doesn't let you have this file.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CERTIFICATE_PROBLEM => "The site's certificate is wrong.",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT => "The site no longer has this file.",
        _ => "The connection was lost.",
    }
}

/// Turns on what the browser's own pages need, and nothing that lets them leave or be replaced.
fn trusted_page<'a>(builder: WebViewBuilder<'a>, ui: Ui, html: &str, proxy: &Proxy) -> WebViewBuilder<'a> {
    let commands = proxy.clone();
    let loaded = std::cell::Cell::new(false);
    builder
        .with_browser_accelerator_keys(false)
        // shared.js only lets them open in text boxes.
        .with_default_context_menus(true)
        .with_html(trusted_html(html, ""))
        // These pages can control the browser, so they never navigate anywhere else.
        .with_navigation_handler(move |_| !loaded.replace(true))
        .with_ipc_handler(move |request| send(&commands, Msg::Command(ui, request.into_body())))
}

fn toolbar_view(builder: WebViewBuilder, window: &tao::window::Window, proxy: &Proxy) -> AnyResult<View> {
    let view = trusted_page(builder, Ui::Toolbar, include_str!("ui.html"), proxy)
        .with_transparent(true) // For the shadow of its menus.
        .build_as_child(window)?;
    connect_keys(&view, proxy)?;
    connect_failure(&view, proxy, own_failure(Ui::Toolbar))?;
    Ok(View(view))
}

/// Replaces the script that runs before every page in a tab. `Msg::FocusScript` tells what the new one is called.
pub fn set_focus_script(view: &View, id: u32, old: &str, sites: &[String], proxy: &Proxy) -> AnyResult {
    let core = view.core();
    unsafe {
        if !old.is_empty() {
            core.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(old))?;
        }
        if !sites.is_empty() {
            let proxy = proxy.clone();
            let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, script| {
                send(&proxy, Msg::FocusScript(id, script));
                result
            }));
            core.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(crate::focus_script(sites)), &done)?;
        }
    }
    Ok(())
}

fn connect_engine(toolbar: &View, proxy: &Proxy) -> AnyResult {
    let proxy = proxy.clone();
    unsafe {
        // Every tab shares this profile. Strict also blocks many ads, but can break the odd site.
        toolbar
            .core()
            .cast::<ICoreWebView2_13>()?
            .Profile()?
            .cast::<ICoreWebView2Profile3>()?
            .SetPreferredTrackingPreventionLevel(COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT)?;
        // Windows updates the engine by itself, but a running browser keeps the old one until it restarts.
        toolbar.0.environment().add_NewBrowserVersionAvailable(
            &NewBrowserVersionAvailableEventHandler::create(Box::new(move |_, _| {
                send(&proxy, Msg::UpdateReady);
                Ok(())
            })),
            &mut Default::default(),
        )?;
    }
    Ok(())
}

fn connect_page(view: &WebView, id: u32, proxy: &Proxy) -> AnyResult {
    let core = view.webview();
    let mut token = Default::default();
    let (source, history, popups, closes, screens) =
        (proxy.clone(), proxy.clone(), proxy.clone(), proxy.clone(), proxy.clone());
    unsafe {
        // Websites get no channel into the app and can't act as the window's title bar.
        let settings = core.Settings()?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.cast::<ICoreWebView2Settings9>()?.SetIsNonClientRegionSupportEnabled(false)?;
        // The engine would keep its own copy of what is typed in forms. Charlotte's is encrypted.
        settings.cast::<ICoreWebView2Settings4>()?.SetIsGeneralAutofillEnabled(false)?;
        settings.cast::<ICoreWebView2Settings4>()?.SetIsPasswordAutosaveEnabled(false)?;

        let sounds = proxy.clone();
        core.cast::<ICoreWebView2_8>()?.add_IsDocumentPlayingAudioChanged(
            &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |core, _| {
                let mut playing = BOOL::default();
                if let Some(core) = core {
                    core.cast::<ICoreWebView2_8>()?.IsDocumentPlayingAudio(&mut playing)?;
                }
                send(&sounds, Msg::Audio(id, playing.as_bool()));
                Ok(())
            })),
            &mut token,
        )?;

        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |_, _| {
                send(&source, Msg::Changed(id));
                Ok(())
            })),
            &mut token,
        )?;
        core.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |_, _| {
                send(&history, Msg::Changed(id));
                Ok(())
            })),
            &mut token,
        )?;
        core.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                send(&closes, Msg::CloseTab(id));
                Ok(())
            })),
            &mut token,
        )?;
        core.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |core, _| {
                let mut on = BOOL::default();
                if let Some(core) = core {
                    core.ContainsFullScreenElement(&mut on)?;
                }
                send(&screens, Msg::Fullscreen(id, on.as_bool()));
                Ok(())
            })),
            &mut token,
        )?;
        let ready = proxy.clone();
        core.cast::<ICoreWebView2_2>()?.add_DOMContentLoaded(
            &DOMContentLoadedEventHandler::create(Box::new(move |_, _| {
                send(&ready, Msg::DomReady(id));
                Ok(())
            })),
            &mut token,
        )?;
        let (icons, certificates) = (proxy.clone(), proxy.clone());
        core.cast::<ICoreWebView2_15>()?.add_FaviconChanged(
            &FaviconChangedEventHandler::create(Box::new(move |core, _| {
                let Some(core) = core else { return Ok(()) };
                let icons = icons.clone();
                let done = GetFaviconCompletedHandler::create(Box::new(move |result, stream| {
                    let png = match stream {
                        Some(stream) if result.is_ok() => read_icon(&stream)?,
                        _ => Vec::new(),
                    };
                    let usable = !png.is_empty() && png.len() <= MAX_ICON_BYTES;
                    let icon = usable.then(|| format!("data:image/png;base64,{}", BASE64_STANDARD.encode(png)));
                    send(&icons, Msg::Icon(id, icon.unwrap_or_default()));
                    Ok(())
                }));
                core.cast::<ICoreWebView2_15>()?.GetFavicon(COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, &done)
            })),
            &mut token,
        )?;
        core.cast::<ICoreWebView2_14>()?.add_ServerCertificateErrorDetected(
            &ServerCertificateErrorDetectedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    args.RequestUri(&mut uri)?;
                    send(&certificates, Msg::BadCertificate(take_pwstr(uri)));
                }
                Ok(())
            })),
            &mut token,
        )?;
        // wry's own handler runs first and blocks every popup; this one lets through those the user asked for.
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let (mut clicked, mut sized, mut uri) = (BOOL::default(), BOOL::default(), PWSTR::null());
                args.IsUserInitiated(&mut clicked)?;
                args.WindowFeatures()?.HasSize(&mut sized)?;
                args.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                if !clicked.as_bool() {
                    return Ok(());
                }
                if !sized.as_bool() && (uri.starts_with("https://") || uri.starts_with("http://")) {
                    send(&popups, Msg::Link(id, uri));
                } else {
                    // Sign-in popups need their link to the opener, so WebView2 opens a real window.
                    args.SetHandled(false)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

fn connect_keys(view: &WebView, proxy: &Proxy) -> AnyResult {
    let proxy = proxy.clone();
    let handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let (mut kind, mut key) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0);
        unsafe {
            args.KeyEventKind(&mut kind)?;
            args.VirtualKey(&mut key)?;
        }
        // Keys pressed together with Alt are of the second kind.
        if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
            return Ok(());
        }
        let down = |key: u16| unsafe { GetKeyState(key.into()) } < 0;
        let (ctrl, shift, alt) = (down(VK_CONTROL.0), down(VK_SHIFT.0), down(VK_MENU.0));
        let Some(msg) = shortcut(ctrl, shift, alt, key) else { return Ok(()) };
        unsafe { args.SetHandled(true)? };
        send(&proxy, msg);
        Ok(())
    }));
    unsafe { view.controller().add_AcceleratorKeyPressed(&handler, &mut Default::default())? };
    Ok(())
}

/// Tells when a process ends or hangs. `msg` picks what to say, if anything.
fn connect_failure(
    view: &WebView,
    proxy: &Proxy,
    msg: impl Fn(COREWEBVIEW2_PROCESS_FAILED_KIND) -> Option<Msg> + 'static,
) -> AnyResult {
    let proxy = proxy.clone();
    let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
        if let Some(args) = args {
            unsafe { args.ProcessFailedKind(&mut kind)? };
            if let Some(msg) = msg(kind) {
                send(&proxy, msg);
            }
        }
        Ok(())
    }));
    unsafe { view.webview().add_ProcessFailed(&handler, &mut Default::default())? };
    Ok(())
}

/// One of our own pages has to be built again after a crash. If the whole engine is gone, so is everything else.
fn own_failure(ui: Ui) -> impl Fn(COREWEBVIEW2_PROCESS_FAILED_KIND) -> Option<Msg> {
    move |kind| match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => Some(Msg::Failed(ui)),
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => Some(Msg::EngineGone),
        _ => None,
    }
}

fn connect_focus(view: &WebView, proxy: &Proxy, msg: impl Fn() -> Msg + 'static) -> AnyResult {
    let proxy = proxy.clone();
    let handler = FocusChangedEventHandler::create(Box::new(move |_, _| {
        send(&proxy, msg());
        Ok(())
    }));
    unsafe { view.controller().add_GotFocus(&handler, &mut Default::default())? };
    Ok(())
}

fn read_icon(stream: &IStream) -> windows::core::Result<Vec<u8>> {
    let (mut bytes, mut chunk) = (Vec::new(), [0u8; 8192]);
    loop {
        let mut read = 0;
        unsafe { stream.Read(chunk.as_mut_ptr().cast(), chunk.len() as u32, Some(&mut read)).ok()? };
        bytes.extend_from_slice(&chunk[..read as usize]);
        if read == 0 || bytes.len() > MAX_ICON_BYTES {
            return Ok(bytes);
        }
    }
}

/// Tells when memory runs short, and when it no longer does.
fn watch_memory(proxy: Proxy) {
    let limit = std::env::var("CHARLOTTE_MEMORY_FULL").ok().and_then(|s| s.parse().ok()).unwrap_or(FULL);
    thread::spawn(move || {
        let mut was = false;
        loop {
            // It has to drop a little further to count as over, so this doesn't flip back and forth.
            let full = native::memory_load() >= if was { limit.saturating_sub(5) } else { limit };
            if full != was {
                send(&proxy, Msg::Memory(full));
                was = full;
            }
            thread::sleep(MEMORY_CHECK);
        }
    });
}

pub fn run() -> AnyResult {
    let data_dir = PathBuf::from(std::env::var("LOCALAPPDATA")?).join("Charlotte");
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == native::LINK) {
        // All of it is the address, whatever it looks like.
        args = vec![crate::start_url(&args.split_off(1).join(" "))];
    }
    if native::hand_over(&data_dir, &args) {
        return Ok(());
    }
    let private = args.first().is_some_and(|arg| arg == PRIVATE);
    let restarted = read_restarted(&data_dir, &args)?;
    let behind = restarted.as_ref().is_some_and(|s| s.behind);
    let minimized = behind && restarted.as_ref().is_some_and(|s| s.minimized);
    let event_loop = EventLoopBuilder::<Msg>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("Charlotte")
        .with_inner_size(LogicalSize::new(1200.0, 800.0))
        .with_min_inner_size(LogicalSize::new(400.0, 300.0))
        .with_visible(behind) // Only then does it leave the keyboard to others.
        .with_focused(!behind)
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_taskbar_icon(Icon::from_resource(1, None).ok())
        .build(&event_loop)?;

    let hwnd = HWND(window.hwnd() as _);
    native::extend_into_title_bar(hwnd)?;
    if !private {
        let links = proxy.clone();
        native::take_addresses(hwnd, &data_dir, move |url| send(&links, Msg::NewTab(url)))?;
    }
    let place = std::fs::read(data_dir.join(PLACE)).ok().and_then(|text| serde_json::from_slice(&text).ok());
    if let Some((area, maximized)) = place {
        native::set_place(hwnd, area, behind, minimized)?;
        window.set_maximized(maximized && !minimized);
    }
    if !behind {
        window.set_visible(true);
    }

    std::fs::create_dir_all(&data_dir)?;
    let lock = Lock::new(&data_dir)?;
    let mut context = WebContext::new(Some(data_dir.clone()));
    let builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_incognito(private)
        // Replaces wry's default flags, which turn SmartScreen off.
        // Without the last one, the engine slows every page down while the window is minimized or covered. That would
        // defeat Always in Focus. `show_pages` hides the other pages instead.
        .with_additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI,CalculateNativeWinOcclusion");
    let toolbar = toolbar_view(builder, &window, &proxy)?;
    connect_engine(&toolbar, &proxy)?;
    watch_memory(proxy.clone());
    let start = Start { window: Window(window), toolbar, lock, proxy, data_dir, private, restarted, args };
    let mut browser = Browser::new(start)?;

    event_loop.run(move |event, _, control_flow| {
        let result = match event {
            Event::UserEvent(msg) if !browser.tabs.is_empty() => browser.handle(msg),
            Event::WindowEvent { event: WindowEvent::Resized(_), .. } if !browser.tabs.is_empty() => browser
                .layout()
                .and_then(|()| browser.run_script(Ui::Toolbar, "closeMenu()"))
                .and_then(|()| browser.update_toolbar()),
            Event::WindowEvent { event: WindowEvent::ThemeChanged(_), .. } => browser.layout(),
            Event::WindowEvent { event: WindowEvent::CursorMoved { position, .. }, .. } => {
                browser.mouse_moved(position.x, position.y)
            }
            Event::WindowEvent { event: WindowEvent::MouseInput { button: MouseButton::Left, state, .. }, .. } => {
                let (x, y) = browser.mouse;
                browser.dragging = state == ElementState::Pressed && browser.on_divider(x, y);
                Ok(())
            }
            Event::WindowEvent { event: WindowEvent::Focused(true), .. } if !browser.tabs.is_empty() => browser.focus(),
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => browser.quit(),
            Event::NewEvents(_) => browser.unload_unused(),
            _ => Ok(()),
        };
        if let Err(error) = result {
            eprintln!("{error}");
        }
        *control_flow = if browser.tabs.is_empty() {
            browser.end();
            ControlFlow::Exit
        } else {
            browser.next_unload().map_or(ControlFlow::Wait, ControlFlow::WaitUntil)
        };
    })
}
