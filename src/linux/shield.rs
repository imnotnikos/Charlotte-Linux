//! Blocks ads and trackers in the pages of the engine. What to block comes from `blocker`.
use std::{
    collections::HashSet,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed},
    },
};

use cef::*;
use serde_json::json;

pub use crate::blocker::Shield;
use crate::{
    Msg,
    address::{is_web, site},
    blocker::without_codes,
    devtools::{ask, keep_scripts, set_script},
    engine::{Core, Proxy, send},
};
/// The engine asks from several threads.
pub use std::sync::Arc as Shared;

static SHIELD: LazyLock<Arc<Shield>> = LazyLock::new(Arc::default);

/// All windows are one program here, and share it.
pub fn shared() -> Arc<Shield> {
    SHIELD.clone()
}

/// What the shield knows about the page in one tab.
#[derive(Default)]
pub struct Page {
    blocked: AtomicU32,
    /// What was blocked. The engine asks again for a file that it wanted early and didn't get, and that counts once.
    asked: Mutex<HashSet<String>>,
    /// The toolbar already knows that the number went up, and will read it soon.
    announced: AtomicBool,
    /// The address of the page itself. Everything else the tab loads can be blocked.
    top: Mutex<String>,
    /// The last address that lost its tracking codes. If the site adds them again, it may keep them.
    cleaned: Mutex<String>,
    /// The page is requested by sending a form.
    sending: AtomicBool,
    /// The open page is the answer to a sent form.
    posted: AtomicBool,
    /// Goes up with every page, so late answers for an earlier one are ignored.
    turn: AtomicU32,
}

impl Page {
    /// How many requests were blocked.
    pub fn count(&self) -> u32 {
        self.blocked.load(Relaxed)
    }

    /// The same for the toolbar, which will hear about the next one again.
    pub fn news(&self) -> u32 {
        self.announced.store(false, Relaxed);
        self.count()
    }

    pub fn is_posted(&self) -> bool {
        self.posted.load(Relaxed)
    }

    /// Removes the scripts of all sites but one.
    pub fn forget(&self, core: &Core, keep: Option<&str>) -> crate::AnyResult {
        keep_scripts(core, |name| !is_web(name) || Some(site(name)) == keep);
        Ok(())
    }
}

/// What to do instead of opening an address.
pub enum Detour {
    Danger(String),
    /// The same address without tracking codes.
    Clean(String),
}

fn address(request: &Request) -> String {
    CefString::from(&request.url()).to_string()
}

fn is_form(request: &Request) -> bool {
    CefString::from(&request.method()).to_string() == "POST"
}

/// A tab or one of its frames is about to open an address.
pub fn before_browse(browser: &Browser, main: bool, request: &Request, page: &Page) -> Option<Detour> {
    let url = address(request);
    if SHIELD.is_dangerous(&url) {
        return Some(Detour::Danger(url));
    }
    if !main {
        if SHIELD.is_on(&page.top.lock().unwrap()) {
            add_script(browser, &url);
        }
        return None;
    }
    let on = SHIELD.is_on(&url);
    if on
        && !is_form(request)
        && let Some(clean) = without_codes(&url)
        && std::mem::replace(&mut *page.cleaned.lock().unwrap(), clean.clone()) != clean
    {
        return Some(Detour::Clean(clean));
    }
    page.turn.fetch_add(1, Relaxed);
    page.blocked.store(0, Relaxed);
    page.asked.lock().unwrap().clear();
    page.sending.store(false, Relaxed);
    keep_scripts(browser, |name| !is_web(name) || on && site(name) == site(&url));
    if on {
        add_script(browser, &url);
    }
    None
}

/// The page has arrived.
pub fn arrived(page: &Page) {
    page.posted.store(page.sending.load(Relaxed), Relaxed);
}

/// Registers the script for a site that is about to load. It's named after the start of the address.
fn add_script(browser: &Browser, url: &str) {
    if is_web(url)
        && let Some(script) = SHIELD.prepare(url)
    {
        set_script(browser, &format!("https://{}", site(url)), &script);
    }
}

/// Hides what the lists say about the class names and ids in a page, also those that appear later.
pub fn start_sweeping(browser: &Browser, page: &Arc<Page>) {
    let url = browser.main_frame().map(|frame| CefString::from(&frame.url()).to_string()).unwrap_or_default();
    if !SHIELD.is_on(&url) {
        return;
    }
    let (again, page, turn) = (browser.clone(), page.clone(), page.turn.load(Relaxed));
    let sweeper = json!({ "expression": include_str!("../../src/sweeper.js") });
    ask(browser, "Runtime.evaluate", sweeper, move |sweeper| {
        if let Some(id) = sweeper["result"]["objectId"].as_str() {
            sweep(again, page, url, turn, id.into(), String::new());
        }
    });
}

fn sweep(browser: Browser, page: Arc<Page>, url: String, turn: u32, sweeper: String, css: String) {
    let params = json!({
        "objectId": sweeper,
        "functionDeclaration": "function (css) { return this(css); }",
        "arguments": [{ "value": css }],
        "awaitPromise": true,
        "returnByValue": true,
    });
    let again = browser.clone();
    ask(&browser, "Runtime.callFunctionOn", params, move |names| {
        let Ok(names) = serde_json::from_value::<Vec<String>>(names["result"]["value"].clone()) else { return };
        if page.turn.load(Relaxed) == turn {
            let css = SHIELD.hide_names(&url, &names);
            sweep(again, page, url, turn, sweeper, css);
        }
    });
}

/// The type and content that replace a blocked file.
type StandIn = Option<(String, Vec<u8>)>;

/// For one request, with everywhere it's redirected to.
pub fn watch(page: Arc<Page>, proxy: Proxy, tab: u32) -> ResourceRequestHandler {
    Watch::new(page, Arc::default(), proxy, tab)
}

wrap_resource_request_handler! {
    struct Watch {
        page: Arc<Page>,
        stand_in: Arc<Mutex<StandIn>>,
        proxy: Proxy,
        tab: u32,
    }

    impl ResourceRequestHandler {
        // On one of the engine's threads.
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(request) = request else { return ReturnValue::CONTINUE };
            let (url, kind) = (address(request), request.resource_type());
            if kind == ResourceType::MAIN_FRAME {
                self.page.sending.store(is_form(request), Relaxed);
                *self.page.top.lock().unwrap() = url;
            }
            let top = self.page.top.lock().unwrap().clone();
            if !SHIELD.is_on(&top) {
                return ReturnValue::CONTINUE;
            }
            if [ResourceType::MAIN_FRAME, ResourceType::SUB_FRAME].contains(&kind) {
                // Global Privacy Control: in some countries, sites must not sell data then.
                request.set_header_by_name(Some(&"Sec-GPC".into()), Some(&"1".into()), 1);
            }
            let name = match kind {
                ResourceType::MAIN_FRAME => return ReturnValue::CONTINUE,
                ResourceType::SUB_FRAME => "subdocument",
                ResourceType::STYLESHEET => "stylesheet",
                ResourceType::IMAGE => "image",
                ResourceType::MEDIA => "media",
                ResourceType::FONT_RESOURCE => "font",
                ResourceType::SCRIPT => "script",
                ResourceType::PING => "ping",
                ResourceType::XHR => "xhr",
                _ => "other",
            };
            let url = address(request);
            let found = if SHIELD.is_dangerous(&url) {
                Some(None)
            } else {
                SHIELD.check(&url, &top, name, &CefString::from(&request.method()).to_string())
            };
            let Some(stand_in) = found else { return ReturnValue::CONTINUE };
            let new = self.page.asked.lock().unwrap().insert(url);
            self.page.blocked.fetch_add(new.into(), Relaxed);
            if !self.page.announced.swap(true, Relaxed) {
                send(&self.proxy, Msg::Blocked(self.tab));
            }
            if stand_in.is_none() {
                return ReturnValue::CANCEL;
            }
            *self.stand_in.lock().unwrap() = stand_in;
            ReturnValue::CONTINUE
        }
        fn resource_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            let (mime, content) = self.stand_in.lock().unwrap().take()?;
            Some(Content::new(mime, Arc::new(content), Arc::default()))
        }
    }
}

wrap_resource_handler! {
    struct Content {
        mime: String,
        content: Arc<Vec<u8>>,
        sent: Arc<AtomicUsize>,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut Request>,
            handle_request: Option<&mut std::os::raw::c_int>,
            _callback: Option<&mut Callback>,
        ) -> std::os::raw::c_int {
            if let Some(now) = handle_request {
                *now = 1;
            }
            1
        }
        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            if let (Some(response), Some(length)) = (response, response_length) {
                response.set_status(200);
                response.set_mime_type(Some(&self.mime.as_str().into()));
                response.set_header_by_name(Some(&"Access-Control-Allow-Origin".into()), Some(&"*".into()), 1);
                *length = self.content.len() as i64;
            }
        }
        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: std::os::raw::c_int,
            bytes_read: Option<&mut std::os::raw::c_int>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> std::os::raw::c_int {
            let rest = &self.content[self.sent.load(Relaxed)..];
            let count = rest.len().min(bytes_to_read.max(0) as usize);
            // The engine made room for `bytes_to_read`.
            unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), data_out, count) };
            self.sent.fetch_add(count, Relaxed);
            if let Some(read) = bytes_read {
                *read = count as i32;
            }
            (count > 0).into()
        }
    }
}
