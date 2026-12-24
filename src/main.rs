#![cfg_attr(windows, windows_subsystem = "windows")]

mod address;
mod blocker;
mod bookmarks;
#[cfg(not(windows))]
#[path = "linux/devtools.rs"]
mod devtools;
mod downloads;
#[cfg_attr(not(windows), path = "linux/engine.rs")]
mod engine;
mod forms;
mod history;
mod home;
mod lists;
mod menus;
#[cfg_attr(not(windows), path = "linux/native.rs")]
mod native;
#[cfg_attr(not(windows), path = "linux/net.rs")]
mod net;
mod panes;
mod session;
#[cfg(windows)]
mod setup;
#[cfg_attr(not(windows), path = "linux/shield.rs")]
mod shield;
mod store;
mod usage;
mod vault;
mod wiki;

use std::{
    cell::Cell,
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use address::{as_address, is_web, percent_encode, site, to_url};
use base64::prelude::*;
use bookmarks::{Bookmarks, Node};
use downloads::{Download, Downloads};
use engine::{Kinds, Lock, Proxy, View, Window, ask, send};
use forms::{Forms, Note};
use home::Home;
use menus::Item;
use panes::{Area, Split};
use serde_json::json;
use session::{SavedTab, Session};
use shield::{Shared, Shield};
use store::Store;
use usage::Usage;
use vault::Vault;

// In CSS pixels. They match ui.html.
const TOOLBAR_HEIGHT: f64 = 80.0;
const BOOKMARKS_BAR_HEIGHT: f64 = 34.0;

const ZOOM_STEPS: [f64; 17] =
    [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0];

const WALLPAPER: &str = "wallpaper.jpg";
const FILTERS: &str = "filters";
const HISTORY: &str = "history.jsonl";
/// Icons of visited sites, for the suggestions.
const ICONS: &str = "icons";
const VAULT: &str = "passwords.json";
/// How often Charlotte looks for history that has become too old.
const EXPIRE_CHECK: Duration = Duration::from_secs(3600);
const DOWNLOADS: &str = "downloads.json";
/// Followed by the process id of the engine that has to close first, and the number of the file with the tabs.
const RESTORED: &str = "--restored";
/// Opens a window that keeps no history or cookies.
const PRIVATE: &str = "--private";

const MAX_WALLPAPER_CHARS: usize = 20 * 1024 * 1024;
/// How many sites the suggestions know, and how many of them get their icon.
const MAX_SITES: usize = 5000;
const MAX_SITE_ICONS: usize = 300;
const SLEEP_RETRY: Duration = Duration::from_secs(60);
const LOADING_RETRY: Duration = Duration::from_secs(2);
/// From one tab to the next faster than this, and the user is only passing by.
const PASSING: Duration = Duration::from_millis(500);
/// How long the user has to stay on a tab then before its page loads.
const STOP: Duration = Duration::from_millis(250);
/// Charlotte only restarts by itself for an update after nobody has touched the computer for this long.
const IDLE: Duration = Duration::from_secs(10 * 60);
const UPDATE_CHECK: Duration = Duration::from_secs(60);
/// An update that's still waiting so soon after a restart won't come with another one.
const UPDATE_PAUSE: Duration = Duration::from_secs(60 * 60);
/// A page that takes longer to say whether it holds typed text counts as holding some.
const WORK_WAIT: Duration = Duration::from_secs(2);
/// If the engine crashes sooner than this, the open page may be the reason.
const EARLY: Duration = Duration::from_secs(60);
const MAX_CLOSED: usize = 25;
/// How fast a tab stops being one that you keep coming back to.
const HALF_LIFE: Duration = Duration::from_secs(30 * 60);

type AnyResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The pages that belong to the browser. Only they can send it commands.
#[derive(Clone, Copy)]
enum Ui {
    Toolbar,
    /// The Home Tab in the first or second pane.
    Home(usize),
}

/// A visited site, for the suggestions.
#[derive(serde::Serialize)]
struct Suggestion {
    host: String,
    url: String,
    icon: String,
}

enum Msg {
    Command(Ui, String),
    /// Runs the answer of a background request in the page that asked for it.
    Script(Ui, String),
    /// The visited sites, the most used first.
    Sites(Ui, Vec<Suggestion>),
    NewTab(String),
    /// A page opened a link in a new tab.
    Link(u32, String),
    /// Whether the computer is short of memory.
    Memory(bool),
    CloseTab(u32),
    CloseActive,
    Changed(u32),
    Title(u32, String),
    Icon(u32, String),
    BadCertificate(String),
    Loading(u32, bool),
    /// The page's text is there, but maybe not its images.
    DomReady(u32),
    /// Whether Wiki Mode found enough to show.
    Wiki(u32, bool),
    /// The answer to `Browser::unload`: may the page go, and the addresses before and after it.
    Unload(u32, bool, [Vec<String>; 2], Option<bool>),
    /// Something happened in a form: the tab, the script's world, the page's address, and what.
    Form(u32, i64, String, Note),
    Focused(u32),
    HomeFocused(usize),
    #[cfg_attr(not(windows), allow(dead_code))]
    FocusScript(u32, String),
    Fullscreen(u32, bool),
    FocusAddress,
    Cycle(isize),
    Nth(usize),
    Reload,
    UpdateReady,
    /// The whole engine crashed.
    #[cfg_attr(not(windows), allow(dead_code))]
    EngineGone,
    /// A page doesn't answer any more, or does again.
    Hung(u32, bool),
    Audio(u32, bool),
    /// The answer to `Browser::ask_work`: its number, whether Charlotte asked by itself, and if something would be lost.
    Work(u32, bool, bool),
    /// The process of one of our own pages crashed or was ended.
    Failed(Ui),
    /// New filter lists, ready to use.
    Filters(Vec<u8>),
    /// The engine has a new download in `Browser::starting`.
    DownloadStarting,
    Download(u64, downloads::Event),
    /// Hashes of dangerous places.
    Dangers(Vec<u64>),
    /// A tab was about to open a dangerous address.
    Danger(u32, String),
    /// The number of blocked requests went up.
    Blocked(u32),
}

struct Tab {
    id: u32,
    shield: Shared<shield::Page>,
    /// The page. Empty tabs and unloaded ones have none, and use almost no memory.
    view: Option<View>,
    /// The address, also while there is no view.
    url: String,
    /// Where back and forward lead once the view can't go further. The nearest is last.
    past: Vec<String>,
    future: Vec<String>,
    title: String,
    icon: String,
    loading: bool,
    /// At about:blank, where the Home Tab is shown in place of the page.
    home: bool,
    visible: bool,
    /// Set on Always in Focus sites.
    keep_awake: bool,
    /// The engine's name for the script that `focus.js` became.
    focus_script: String,
    /// When an unused tab is unloaded.
    sleep_at: Option<Instant>,
    usage: Usage,
    /// Being unloaded, or kept because of sound, a download or a form. Doesn't count towards the limit.
    busy: bool,
    forms: Forms,
    /// The last address that went into the history.
    visited: String,
    wiki: wiki::Mode,
    /// Wiki Mode has been on in this tab, so pages in its history may still be restyled.
    wiki_used: bool,
    wiki_failed: bool,
    pinned: bool,
    muted: bool,
    audible: bool,
    /// Its page doesn't answer.
    hung: bool,
}

impl Tab {
    fn url(&self) -> AnyResult<String> {
        self.view.as_ref().map_or_else(|| Ok(self.url.clone()), |view| view.url())
    }

    fn name(&self) -> &str {
        match screen(&self.url) {
            Some("") => "New tab",
            Some(name) if name.starts_with("history") => "History",
            Some(name) if name.starts_with("danger") => "Dangerous site",
            Some(_) => "Settings",
            None if self.title.is_empty() => site(&self.url),
            None => &self.title,
        }
    }

    /// A picture, or the name of a symbol in icons.svg.
    fn picture(&self) -> &str {
        match screen(&self.url) {
            Some("") => "spider",
            Some(name) if name.starts_with("history") => "history",
            Some(name) if name.starts_with("danger") => "warn",
            Some(_) => "gear",
            None if self.icon.is_empty() => "globe",
            None => &self.icon,
        }
    }

    /// What to remember of this tab.
    fn save(&self) -> SavedTab {
        SavedTab {
            url: self.url().unwrap_or_else(|_| self.url.clone()), // The engine may be gone.
            title: self.title.clone(),
            pinned: self.pinned,
            muted: self.muted,
            past: self.past.clone(),
            future: self.future.clone(),
        }
    }
}

/// The part of the Home view that an address stands for: empty for the Home Tab itself, or such as `settings/privacy`.
fn screen(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("about:blank")?;
    if rest.is_empty() { Some("") } else { rest.strip_prefix('#') }
}

/// Shown in place of the page on every empty tab, so new tabs cost almost nothing.
struct HomeView {
    view: View,
    visible: bool,
    /// Its page has loaded. Until then, scripts wait.
    ready: bool,
    waiting: Vec<String>,
    screen: String,
}

// Fields drop in order: the web views must go before the window that hosts them.
struct Browser {
    tabs: Vec<Tab>,
    toolbar: View,
    /// One, or one per pane once both have been empty.
    homes: Vec<HomeView>,
    window: Window,
    /// The tab that the toolbar and shortcuts work on.
    active: u32,
    split: Option<Split>,
    dragging: bool,
    mouse: (f64, f64),
    next_id: u32,
    fullscreen: bool,
    /// Fullscreen for one page only, even with a split.
    solo: bool,
    /// When the user went to another tab.
    switched: Option<Instant>,
    /// When the active tab gets its page, while the user is passing by.
    load_at: Option<Instant>,
    memory_full: bool,
    /// Replaces the setting in tests.
    unload_after: Option<Duration>,
    /// When the hidden Home views are closed.
    homes_until: Option<Instant>,
    /// Height of the suggestions under the address bar, in CSS pixels.
    panel: f64,
    /// The toolbar view covers the window, to have room for menus.
    menu_open: bool,
    /// Where open menus are, in CSS pixels. Empty until they have been drawn.
    overlay: Vec<[f64; 4]>,
    bookmarks: Store<Bookmarks>,
    settings: Store<Home>,
    vault: Vault,
    /// Downloads on their way, the newest last.
    downloads: Vec<Download>,
    /// Pages of closed tabs that still download something. The engine would stop with the page.
    leaving: Vec<(u32, View)>,
    /// The list of finished ones.
    finished: Store<Downloads>,
    data_dir: PathBuf,
    shield: Shared<Shield>,
    /// Asks for new filter lists now.
    update_lists: mpsc::Sender<()>,
    /// Sites whose certificate failed. The user can click past the warning, but they never get a lock.
    bad_certificates: HashSet<String>,
    proxy: Proxy,
    started: Instant,
    /// Closed tabs and where they were. The last one is last.
    closed: Vec<(usize, SavedTab)>,
    /// The number of the last question to all pages.
    asked: u32,
    /// Keeps no history, cookies or list of tabs.
    private: bool,
    /// This window came from a restart.
    restarted: bool,
    /// Another one is about to take over.
    restarting: bool,
    /// When to see if the waiting update can be applied.
    update_at: Option<Instant>,
    /// An update waits, whether or not Charlotte may restart by itself. A toolbar that loads later has to hear it too.
    update: bool,
    idle: Duration,
    lock: Lock,
    /// When to see if something in the history has become too old.
    expire_at: Option<Instant>,
}

impl Browser {
    fn new(start: Start) -> AnyResult<Self> {
        let Start { window, toolbar, lock, proxy, data_dir, private, restarted, args } = start;
        let bookmarks = Store::<Bookmarks>::open(data_dir.join("bookmarks.json"))?;
        let settings = Store::<Home>::open(data_dir.join("home.json"))?;
        let vault = Vault::open(data_dir.join(VAULT))?;
        let mut finished = Store::<Downloads>::open(data_dir.join(DOWNLOADS))?;
        if private {
            finished.data = Downloads::default(); // It starts with an empty list, and never saves it.
        }
        let dir = data_dir.clone();
        // An icon that can't be deleted now is tried again at the next start.
        thread::spawn(move || drop(history::drop_icons(&dir.join(ICONS), &history::read(&dir.join(HISTORY)))));
        let shield = shield::shared();
        *shield.paused.write().unwrap() = settings.data.unblocked_sites.clone();
        let (update_lists, updates) = mpsc::channel();
        let (filters, lists) = (data_dir.join(FILTERS), proxy.clone());
        thread::spawn(move || {
            let ready = |engine| send(&lists, Msg::Filters(engine));
            lists::keep_updated(filters, updates, ready, |dangers| send(&lists, Msg::Dangers(dangers)));
        });
        // Real updates are rare, so the tests pretend that one waits and that nobody is there.
        let pretend = std::env::var_os("CHARLOTTE_PRETEND_UPDATE").is_some();
        if pretend {
            send(&proxy, Msg::UpdateReady);
        }
        let unload_after =
            std::env::var("CHARLOTTE_SLEEP_SECS").ok().and_then(|s| s.parse().ok()).map(Duration::from_secs);
        let mut browser = Self {
            tabs: Vec::new(),
            toolbar,
            homes: Vec::new(),
            window,
            active: 0,
            split: None,
            dragging: false,
            mouse: (0.0, 0.0),
            next_id: 1,
            fullscreen: false,
            solo: false,
            switched: None,
            load_at: None,
            memory_full: false,
            unload_after,
            started: Instant::now(),
            closed: Vec::new(),
            asked: 0,
            private,
            restarted: restarted.is_some(),
            restarting: false,
            update_at: None,
            update: false,
            idle: if pretend { Duration::ZERO } else { IDLE },
            lock,
            expire_at: (!private).then(Instant::now),
            homes_until: None,
            panel: 0.0,
            menu_open: false,
            overlay: Vec::new(),
            bookmarks,
            settings,
            vault,
            downloads: Vec::new(),
            leaving: Vec::new(),
            finished,
            data_dir,
            shield,
            update_lists,
            bad_certificates: HashSet::new(),
            proxy,
        };
        // What a crash left behind, and the engine's own list, which can only be deleted while it runs.
        if !browser.restarted
            && !private
            && browser.settings.data.history_keep == "close"
            && browser.is_only_window()?
        {
            browser.forget_before(history::now())?;
        }
        browser.clean_downloads()?;
        browser.open_first_tabs(restarted, &args)?;
        Ok(browser)
    }

    /// The last thing to do, once no tabs are left.
    fn end(&mut self) {
        self.downloads.iter_mut().for_each(Download::drop_file);
        for result in [self.window.save_place(&self.data_dir, 0), self.forget_on_close()] {
            if let Err(error) = result {
                eprintln!("{error}");
            }
        }
    }

    fn tab(&mut self, id: u32) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn active_index(&self) -> usize {
        self.tabs.iter().position(|t| t.id == self.active).unwrap_or(0)
    }

    fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_index()]
    }

    fn px(&self, css: f64) -> i32 {
        (css * self.window.scale()).round() as i32
    }

    /// The tabs on screen: one, or the left and right one.
    fn panes(&self) -> Vec<u32> {
        self.split.as_ref().map_or_else(|| vec![self.active], |split| split.tabs.to_vec())
    }

    fn active_pane(&self) -> usize {
        self.panes().iter().position(|id| *id == self.active).unwrap_or(0)
    }

    /// Everything below the toolbar.
    fn page_area(&self) -> Area {
        let (width, height) = self.window.size();
        let bar = if self.settings.data.bookmarks_bar { BOOKMARKS_BAR_HEIGHT } else { 0.0 };
        let top = if self.fullscreen { 0 } else { self.px(TOOLBAR_HEIGHT + bar) };
        Area { x: 0, y: top, width, height: (height - top).max(0) }
    }

    fn pane_areas(&self) -> [Area; 2] {
        let area = self.page_area();
        match &self.split {
            Some(split) if !self.solo => panes::split(area, split.ratio, self.window.scale()),
            _ => [area; 2],
        }
    }

    /// Puts every view where it belongs.
    fn layout(&mut self) -> AnyResult {
        if self.window.is_minimized() {
            return self.show_pages(true); // Its size is zero now, which the pages shouldn't see.
        }
        self.place_toolbar()?;
        self.place_pages()?;
        let scale = self.window.scale();
        let marked = (self.split.is_some() && !self.solo)
            .then(|| self.pane_areas()[self.active_pane()].grow(panes::line(scale)));
        self.window.paint(marked);
        Ok(())
    }

    fn place_toolbar(&self) -> AnyResult {
        let page = self.page_area();
        let bar = Area { y: 0, height: page.y + self.px(self.panel), ..page };
        self.toolbar.show(!self.fullscreen)?;
        // Only the bar and open menus show.
        let mut parts = vec![bar];
        parts.extend(self.overlay.iter().map(|[x, y, width, height]| Area {
            x: self.px(*x),
            y: self.px(*y),
            width: self.px(*width),
            height: self.px(*height),
        }));
        self.window.place_toolbar(&self.toolbar, Area { height: page.y + page.height, ..bar }, &parts, self.menu_open)
    }

    /// Each pane shows its tab's page, or the Home Tab. All other tabs are hidden and will go to sleep.
    fn place_pages(&mut self) -> AnyResult {
        let (panes, areas) = (self.panes(), self.pane_areas());
        let mut homes = [false; 2];
        for tab in &mut self.tabs {
            tab.url = tab.url()?;
            tab.home = screen(&tab.url).is_some();
            tab.keep_awake = self.settings.data.focus_sites.iter().any(|s| s == site(&tab.url));
        }
        let (active, passing) = (self.active, self.load_at.is_some());
        let needed = |t: &&Tab| {
            t.view.is_none() && !t.home && (t.keep_awake || panes.contains(&t.id) && !(passing && t.id == active))
        };
        for id in self.tabs.iter().filter(needed).map(|t| t.id).collect::<Vec<_>>() {
            self.load(id)?;
        }
        let (now, half_life) = (Instant::now(), self.half_life());
        let unload_after = self.unload_after();
        for tab in &mut self.tabs {
            let pane = panes.iter().position(|id| *id == tab.id);
            let on_screen = pane.filter(|_| !self.solo || tab.id == self.active);
            if let Some(pane) = on_screen {
                homes[pane] = tab.home;
                (tab.sleep_at, tab.busy) = (None, false);
                tab.usage.show(now);
            } else {
                tab.usage.leave(now, half_life);
            }
            let Some(view) = &tab.view else { continue };
            if let Some(pane) = on_screen {
                view.place(areas[pane])?;
            } else if tab.keep_awake && !tab.home {
                // The engine slows down hidden pages, so this one stays visible, just outside the window.
                let page = Area { x: areas[0].x - 2 * self.window.size().0 - 100, ..areas[0] };
                view.place(page)?;
                tab.sleep_at = None;
            } else if !self.settings.data.memory_saver
                || self.settings.data.stay_sites.iter().any(|s| s == site(&tab.url))
            {
                (tab.sleep_at, tab.busy) = (None, false);
            } else if tab.sleep_at.is_none() {
                tab.sleep_at = Some(now + unload_after.max(tab.usage.stay(now, half_life)));
            }
        }
        let limit = if self.memory_full { 1 } else { usize::from(self.settings.data.loaded_tabs) };
        let mut waiting: Vec<_> =
            self.tabs.iter_mut().filter(|t| t.view.is_some() && !t.busy && t.sleep_at.is_some()).collect();
        if limit > 0 && waiting.len() > limit {
            let extra = waiting.len() - limit;
            waiting.sort_by_key(|t| t.usage.left);
            waiting.pop(); // You may want to go straight back to the last one.
            waiting.sort_by(|a, b| a.usage.score(now, half_life).total_cmp(&b.usage.score(now, half_life)));
            waiting.into_iter().take(extra).for_each(|t| t.sleep_at = Some(now));
        }
        self.homes_until =
            (homes == [false; 2] && !self.homes.is_empty()).then(|| self.homes_until.unwrap_or(now + unload_after));
        while homes[self.homes.len()..].contains(&true) {
            self.add_home()?;
        }
        for (pane, id) in panes.iter().enumerate().filter(|(pane, _)| homes[*pane]) {
            let Some(tab) = self.tabs.iter().find(|t| t.id == *id) else { continue };
            let name = screen(&tab.url).unwrap_or_default().to_string();
            if self.homes[pane].screen != name {
                self.run_script(Ui::Home(pane), &format!("show({})", json!(name)))?;
                self.homes[pane].screen = name;
            }
        }
        self.show_pages(false)
    }

    /// Shows and hides the views. A minimized window only keeps Always in Focus pages running.
    fn show_pages(&mut self, minimized: bool) -> AnyResult {
        let (panes, areas) = (self.panes(), self.pane_areas());
        let mut homes = [false; 2];
        for tab in self.tabs.iter().filter(|t| t.home && (!self.solo || t.id == self.active)) {
            if let Some(pane) = panes.iter().position(|id| *id == tab.id) {
                homes[pane] = true;
            }
        }
        // Showing comes first, so there's never an empty moment.
        for turn in [true, false] {
            for tab in &mut self.tabs {
                let visible = !tab.home
                    && (!minimized || tab.keep_awake)
                    && if panes.contains(&tab.id) { !self.solo || tab.id == self.active } else { tab.keep_awake };
                if let Some(view) = &tab.view
                    && visible == turn
                    && tab.visible != turn
                {
                    view.show(turn)?;
                    tab.visible = turn;
                }
            }
            for (pane, home) in self.homes.iter_mut().enumerate().filter(|(pane, _)| homes[*pane] == turn) {
                if !minimized {
                    home.view.place(areas[pane])?;
                }
                if home.visible != turn {
                    home.view.show(turn)?;
                    home.visible = turn;
                }
            }
        }
        Ok(())
    }

    /// Adds the Home Tab of the next pane.
    fn add_home(&mut self) -> AnyResult {
        let pane = self.homes.len();
        let view = engine::open_home(self, pane)?;
        let (waiting, screen) = (Vec::new(), String::new());
        self.homes.push(HomeView { view, visible: false, ready: false, waiting, screen });
        Ok(())
    }

    /// `solo` gives the whole window to the active page, for videos.
    fn set_fullscreen(&mut self, on: bool, solo: bool) -> AnyResult {
        self.fullscreen = on;
        self.solo = on && solo;
        self.window.set_fullscreen(on);
        self.layout()
    }

    /// Adds a tab. Its page loads once it's shown.
    fn add_tab(&mut self, url: &str) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab {
            id,
            shield: Shared::default(),
            view: None,
            url: url.into(),
            past: Vec::new(),
            future: Vec::new(),
            title: String::new(),
            icon: String::new(),
            loading: false,
            home: false,
            visible: false,
            keep_awake: false,
            focus_script: String::new(),
            sleep_at: None,
            usage: Usage::new(Instant::now()),
            busy: false,
            forms: Forms::default(),
            visited: String::new(),
            wiki: wiki::Mode::Off,
            wiki_used: false,
            wiki_failed: false,
            pinned: false,
            muted: false,
            audible: false,
            hung: false,
        });
        id
    }

    /// Opens what this window starts with: the tabs from before, the addresses it was started with, or the Home Tab.
    fn open_first_tabs(&mut self, restarted: Option<Session>, args: &[String]) -> AnyResult {
        let mut show = None;
        if let Some(Session { active, tabs, .. }) = restarted {
            let ids: Vec<_> = tabs.into_iter().map(|saved| self.restore(saved)).collect();
            show = ids.get(active).copied();
        } else {
            for arg in args.iter().filter(|arg| *arg != PRIVATE) {
                show = show.or(Some(self.add_tab(&start_url(arg))));
            }
        }
        let id = show.unwrap_or_else(|| self.add_tab("about:blank"));
        self.select(id)
    }

    /// Gives a tab its page.
    fn load(&mut self, id: u32) -> AnyResult {
        let area = self.pane_areas()[self.active_pane()];
        if self.tab(id).is_none() {
            return Ok(());
        }
        let shield = Shared::<shield::Page>::default();
        let view = engine::open_page(self, id, area, &shield)?;
        engine::set_focus_script(&view, id, "", &self.settings.data.focus_sites, &self.proxy)?;
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { return Ok(()) };
        view.allow_scripts(tab.wiki != wiki::Mode::Strict)?;
        view.mute(tab.muted)?;
        view.load(&tab.url)?;
        (tab.shield, tab.view, tab.visible) = (shield, Some(view), false);
        (tab.focus_script, tab.forms) = (String::new(), Forms::default());
        Ok(())
    }

    /// Closes the page of a tab, but keeps its place in the history. `step` then goes back (true) or forward (false).
    fn unload(&mut self, id: u32, step: Option<bool>) -> AnyResult {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return Ok(()) };
        let Some(view) = &tab.view else { return self.unloaded(id, Default::default(), step) };
        let (core, again, proxy) = (view.core(), view.core(), self.proxy.clone());
        let context = tab.forms.context;
        // Pages can't answer without scripts, and the answer to a form can't be loaded again without sending it twice.
        let keep = tab.wiki == wiki::Mode::Strict || tab.shield.is_posted();
        let ask_history = move |keep: bool| {
            ask(&core, "Page.getNavigationHistory", json!({}), move |answer| {
                let now = answer["currentIndex"].as_u64().unwrap_or(0) as usize;
                let urls = answer["entries"].as_array().into_iter().flatten().filter_map(|e| e["url"].as_str());
                let mut past: Vec<String> = urls.map(Into::into).collect();
                let mut future = past.split_off((now + 1).min(past.len()));
                past.pop();
                future.reverse(); // The nearest is last.
                send(&proxy, Msg::Unload(id, keep, [past, future], step));
                Ok(())
            })
        };
        match context {
            // A half-written message shouldn't disappear just because the user looked at another tab.
            Some(context) if step.is_none() && !keep => {
                forms::run(&again, context, "hasWork()", move |text| ask_history(text["result"]["value"] == true))?;
            }
            _ => ask_history(step.is_none() && keep)?,
        }
        Ok(())
    }

    fn unloaded(&mut self, id: u32, [past, future]: [Vec<String>; 2], step: Option<bool>) -> AnyResult {
        let Some(tab) = self.tab(id) else { return Ok(()) };
        tab.url = tab.url()?;
        (tab.view, tab.visible, tab.loading, tab.sleep_at) = (None, false, false, None);
        tab.forms.context = None;
        (tab.audible, tab.hung) = (false, false);
        tab.past.extend(past);
        tab.future.extend(future);
        if let Some(back) = step {
            let (from, to) = if back { (&mut tab.past, &mut tab.future) } else { (&mut tab.future, &mut tab.past) };
            if let Some(url) = from.pop() {
                to.push(std::mem::replace(&mut tab.url, url));
                (tab.title, tab.icon) = Default::default();
            }
        }
        self.arrive(id)
    }

    /// Shows what a tab without a view is at now.
    fn arrive(&mut self, id: u32) -> AnyResult {
        self.layout()?;
        self.update_toolbar()?;
        if id == self.active { self.focus() } else { Ok(()) }
    }

    /// Goes to an address in the active tab.
    fn go(&mut self, url: &str) -> AnyResult {
        let index = self.active_index();
        let tab = &mut self.tabs[index];
        if let Some(view) = &tab.view {
            view.load(url)?;
            return if tab.home { Ok(()) } else { view.focus() };
        }
        if tab.url != url {
            tab.past.push(std::mem::replace(&mut tab.url, url.into()));
            tab.future.clear();
        }
        self.arrive(self.active)
    }

    fn step(&mut self, back: bool) -> AnyResult {
        let tab = self.active_tab();
        match &tab.view {
            Some(view) if back && view.can_go_back()? => view.go_back(),
            Some(view) if !back && view.can_go_forward()? => view.go_forward(),
            _ if if back { &tab.past } else { &tab.future }.is_empty() => Ok(()),
            _ => self.unload(self.active, Some(back)),
        }
    }

    fn unload_after(&self) -> Duration {
        self.unload_after.unwrap_or(Duration::from_secs(u64::from(self.settings.data.unload_minutes) * 60))
    }

    fn half_life(&self) -> Duration {
        self.unload_after.map_or(HALF_LIFE, |short| short * 3)
    }

    /// Adds the open page to the history, once.
    fn remember(&mut self, id: u32) -> AnyResult {
        let (path, private) = (self.data_dir.join(HISTORY), self.private);
        let Some(tab) = self.tab(id) else { return Ok(()) };
        let url = tab.url()?;
        if private || !is_web(&url) || url == tab.visited {
            return Ok(());
        }
        history::add(&path, &url, if tab.title.is_empty() { &url } else { &tab.title })?;
        tab.visited = url;
        Ok(())
    }

    fn open(&mut self, url: &str) -> AnyResult {
        let id = self.add_tab(url);
        self.select(id)
    }

    /// Adds a tab without going to it. With the memory saver, it gets its page when the user does.
    fn open_behind(&mut self, url: &str, title: String) -> AnyResult {
        let id = self.add_tab(url);
        if let Some(tab) = self.tab(id) {
            tab.title = title;
        }
        if !self.settings.data.memory_saver {
            self.load(id)?;
        }
        self.layout()?; // Always in Focus sites load right away.
        self.update_toolbar()
    }

    /// Shows a tab in the active pane, or goes to the pane that already shows it.
    fn select(&mut self, id: u32) -> AnyResult {
        if self.tab(id).is_none() {
            return Ok(());
        }
        if self.solo {
            self.set_fullscreen(false, false)?;
        }
        let pane = self.active_pane();
        if let Some(split) = &mut self.split
            && !split.tabs.contains(&id)
        {
            split.tabs[pane] = id;
        }
        self.active = id;
        let (now, tab) = (Instant::now(), self.active_tab());
        let unloaded = tab.view.is_none() && screen(&tab.url).is_none();
        let passing = self.switched.replace(now).is_some_and(|before| now - before < PASSING);
        self.load_at = (unloaded && passing).then(|| now + STOP);
        if self.menu_open {
            self.run_script(Ui::Toolbar, "closeMenu()")?; // It may belong to the page that is hidden now.
        }
        self.layout()?;
        self.update_toolbar()?;
        self.focus()
    }

    /// Closes the window, unless that would lose a download.
    fn quit(&mut self) -> AnyResult {
        if self.unfinished_downloads() == 0 {
            self.tabs.clear();
            return Ok(());
        }
        self.run_script(Ui::Toolbar, "askQuit()")
    }

    fn close(&mut self, id: u32) -> AnyResult {
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else { return Ok(()) };
        if self.tabs.len() == 1 && self.unfinished_downloads() > 0 {
            return self.quit();
        }
        let tab = self.tabs.remove(index);
        // shortcut: a page's own back list isn't kept, because the engine only tells it later. Ask for it before closing.
        if !tab.home || !tab.past.is_empty() {
            self.closed.push((index, tab.save()));
            let extra = self.closed.len().saturating_sub(MAX_CLOSED);
            self.closed.drain(..extra);
        }
        if self.is_downloading(id)
            && let Some(view) = tab.view
        {
            view.show(false)?;
            view.load("about:blank")?; // The page itself has to stop.
            self.leaving.push((id, view));
        }
        // Closing one side of a split leaves the other.
        let other = self.split.as_ref().filter(|s| s.tabs.contains(&id)).map(|s| s.tabs[usize::from(s.tabs[0] == id)]);
        if other.is_some() {
            self.end_split();
        }
        let neighbour = other.or_else(|| self.tabs.get(index.min(self.tabs.len().saturating_sub(1))).map(|t| t.id));
        match neighbour {
            Some(neighbour) if id == self.active => self.select(neighbour),
            Some(_) => {
                self.layout()?;
                self.update_toolbar()
            }
            None => Ok(()), // The event loop exits when no tabs are left.
        }
    }

    /// Adds a tab from what was saved of it. Its page loads when it's shown.
    fn restore(&mut self, saved: SavedTab) -> u32 {
        let icon = history::icon(&self.data_dir.join(ICONS), history::name(&saved.url));
        let id = self.add_tab(&saved.url);
        if let Some(tab) = self.tab(id) {
            (tab.title, tab.icon, tab.pinned, tab.muted) = (saved.title, icon, saved.pinned, saved.muted);
            (tab.past, tab.future) = (saved.past, saved.future);
        }
        id
    }

    fn reopen(&mut self) -> AnyResult {
        let Some((index, saved)) = self.closed.pop() else { return Ok(()) };
        let id = self.restore(saved);
        self.move_tab(id, index);
        self.select(id)
    }

    /// Puts a tab at a place among the others. Pinned ones stay in front.
    fn move_tab(&mut self, id: u32, place: usize) {
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else { return };
        let tab = self.tabs.remove(index);
        let pins = self.tabs.iter().filter(|t| t.pinned).count();
        let place = if tab.pinned { place.min(pins) } else { place.clamp(pins, self.tabs.len()) };
        self.tabs.insert(place, tab);
    }

    fn tabs_now(&self) -> Session {
        Session {
            active: self.active_index(),
            tabs: self.tabs.iter().map(Tab::save).collect(),
            behind: !self.window.is_focused(),
            minimized: self.window.is_minimized(),
        }
    }

    /// Asks every page if a restart would lose something. The answer is `Msg::Work`.
    fn ask_work(&mut self, by_itself: bool) -> AnyResult {
        self.asked += 1;
        let (number, mut busy, mut pages) = (self.asked, self.unfinished_downloads() > 0, Vec::new());
        for tab in self.tabs.iter().filter(|t| !t.home) {
            let Some(view) = &tab.view else { continue };
            // Pages without scripts can't answer.
            busy |= tab.shield.is_posted() || tab.wiki == wiki::Mode::Strict;
            // Nobody is there to answer a question, so anything unclear means no.
            busy |= by_itself && (tab.keep_awake || tab.forms.context.is_none() || view.is_playing()?);
            pages.extend(tab.forms.context.map(|context| (view.core(), context)));
        }
        if busy || pages.is_empty() {
            send(&self.proxy, Msg::Work(number, by_itself, busy));
            return Ok(());
        }
        let left = Rc::new(Cell::new(pages.len()));
        for (core, context) in pages {
            let (left, proxy) = (left.clone(), self.proxy.clone());
            forms::run(&core, context, "hasWork()", move |answer| {
                left.set(left.get() - 1);
                // Only a clear no counts. The first yes settles it.
                let busy = answer["result"]["value"] != false;
                if busy || left.get() == 0 {
                    send(&proxy, Msg::Work(number, by_itself, busy));
                }
                Ok(())
            })?;
        }
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            thread::sleep(WORK_WAIT);
            send(&proxy, Msg::Work(number, by_itself, true));
        });
        Ok(())
    }

    /// Applies the waiting update if nobody would notice.
    fn update_if_unused(&mut self) -> AnyResult {
        // shortcut: with several windows, the update waits for a click or for all of them to close, because they share the
        // engine. Let them agree on a moment if people keep many windows open.
        if self.settings.data.auto_update && !self.fullscreen && native::is_away(self.idle) && self.is_only_window()? {
            self.ask_work(true)?;
        }
        Ok(())
    }

    fn is_only_window(&self) -> AnyResult<bool> {
        self.lock.is_only_window()
    }

    fn start_split(&mut self, tabs: [u32; 2]) {
        self.split = Some(Split { tabs, ratio: 0.5 });
        self.window.set_min_width(self.px(2.0 * panes::MIN_WIDTH + 40.0));
    }

    fn end_split(&mut self) {
        self.split = None;
        self.homes.truncate(1);
        self.window.set_min_width(0);
    }

    /// Opens a page in the pane that isn't active, splitting the window if needed.
    fn open_beside(&mut self, url: &str) -> AnyResult {
        let (id, pane) = (self.add_tab(url), self.active_pane());
        match &mut self.split {
            Some(split) => split.tabs[1 - pane] = id,
            None => self.start_split([self.active, id]),
        }
        self.select(id)
    }

    /// Moves a tab to the left (0) or right (1) pane, splitting the window if needed.
    fn send_to_pane(&mut self, id: u32, pane: usize) -> AnyResult {
        if self.tab(id).is_none() {
            return Ok(());
        }
        match &mut self.split {
            Some(split) if split.tabs[1 - pane] == id => split.tabs.swap(0, 1),
            Some(split) => split.tabs[pane] = id,
            None => {
                let other = if self.active != id {
                    self.active
                } else {
                    let index = self.active_index();
                    match self.tabs.get(index + 1).or_else(|| self.tabs.get(index.checked_sub(1)?)) {
                        Some(tab) => tab.id,
                        None => self.add_tab("about:blank"),
                    }
                };
                self.start_split(if pane == 0 { [id, other] } else { [other, id] });
            }
        }
        self.select(id)
    }

    /// Follows the keyboard: whichever pane has it is the active one.
    fn activate(&mut self, id: u32) -> AnyResult {
        if id == self.active || !self.panes().contains(&id) {
            return Ok(());
        }
        self.active = id;
        self.layout()?;
        self.update_toolbar()
    }

    /// Is this point on the divider between the panes?
    fn on_divider(&self, x: f64, y: f64) -> bool {
        let ([left, right], line) = (self.pane_areas(), panes::line(self.window.scale()));
        self.split.is_some()
            && !self.solo
            && y as i32 >= left.y
            && (left.x + left.width - line..right.x + line).contains(&(x as i32))
    }

    fn mouse_moved(&mut self, x: f64, y: f64) -> AnyResult {
        let area = self.page_area();
        self.mouse = (x, y);
        if self.dragging {
            if let Some(split) = &mut self.split {
                split.ratio = (x / f64::from(area.width.max(1))).clamp(0.0, 1.0);
            }
            return self.layout();
        }
        self.window.show_divider_cursor(self.on_divider(x, y));
        Ok(())
    }

    /// Turns Always in Focus on or off for the active tab's site.
    fn wiki_allowed(&self, url: &str) -> bool {
        is_web(url) && !self.settings.data.wiki_never.iter().any(|s| s == site(url))
    }

    /// Brings the page in line with the mode of its tab.
    fn apply_wiki(&mut self, id: u32) -> AnyResult {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id && t.wiki_used) else { return Ok(()) };
        let Some(view) = &tab.view else { return Ok(()) };
        if tab.wiki == wiki::Mode::Strict && !self.wiki_allowed(&view.url()?) && !tab.home {
            return self.set_wiki(id, wiki::Mode::Off); // It needs its scripts back.
        }
        let mode = if self.wiki_allowed(&view.url()?) { tab.wiki } else { wiki::Mode::Off };
        let proxy = self.proxy.clone();
        let done = move |worked| send(&proxy, Msg::Wiki(id, worked));
        wiki::apply(&view.core(), mode, &self.settings.data, done)
    }

    fn set_wiki(&mut self, id: u32, mode: wiki::Mode) -> AnyResult {
        let Some(tab) = self.tab(id) else { return Ok(()) };
        let old = std::mem::replace(&mut tab.wiki, mode);
        (tab.wiki_used, tab.wiki_failed) = (true, false);
        if (old == wiki::Mode::Strict) == (mode == wiki::Mode::Strict) {
            self.apply_wiki(id)?;
        } else if let Some(view) = &tab.view {
            // Scripts can only be turned on or off for a page that is about to load.
            view.allow_scripts(mode != wiki::Mode::Strict)?;
            self.reload(id)?;
        }
        self.update_toolbar()
    }

    /// Changes a Wiki Mode setting, and every page it applies to.
    fn edit_wiki(&mut self, change: impl FnOnce(&mut Home)) -> AnyResult {
        let result = self.settings.edit(change);
        if result.is_ok() {
            self.apply_wiki_everywhere()?;
        }
        self.saved(result)
    }

    fn apply_wiki_everywhere(&mut self) -> AnyResult {
        let ids: Vec<_> = self.tabs.iter().map(|t| t.id).collect();
        ids.into_iter().try_for_each(|id| self.apply_wiki(id))
    }

    /// Gives every open page the current list of Always in Focus sites.
    fn update_focus_scripts(&mut self) -> AnyResult {
        for tab in &mut self.tabs {
            if let Some(view) = &tab.view {
                engine::set_focus_script(
                    view,
                    tab.id,
                    &tab.focus_script,
                    &self.settings.data.focus_sites,
                    &self.proxy,
                )?;
            }
            tab.focus_script.clear();
        }
        self.layout()
    }

    fn toggle_focus_mode(&mut self) -> AnyResult {
        let url = self.active_tab().url()?;
        if !is_web(&url) {
            return Ok(());
        }
        let host = site(&url).to_string();
        let on = !self.settings.data.focus_sites.contains(&host);
        let result = self.settings.edit(|s| {
            s.focus_sites.retain(|s| *s != host);
            if on {
                s.focus_sites.push(host.clone());
            }
        });
        if result.is_ok() {
            self.update_focus_scripts()?;
            if on {
                // Applies to the open pages too, without losing what's typed in them.
                for tab in self.tabs.iter().filter(|t| site(&t.url) == host) {
                    let Some(view) = &tab.view else { continue };
                    view.run(&focus_script(&self.settings.data.focus_sites))?;
                }
            } else {
                self.reload(self.active)?; // The only way to undo it.
            }
        }
        self.saved(result)
    }

    /// Puts the keyboard in the address bar on the Home Tab, otherwise in the page.
    fn focus(&self) -> AnyResult {
        let tab = self.active_tab();
        if let Some(view) = tab.view.as_ref().filter(|_| !tab.home) {
            view.focus()
        } else if self.load_at.is_some() {
            self.toolbar.focus() // Until the page is there.
        } else if let Some(home) =
            self.homes.get(self.active_pane()).filter(|h| self.fullscreen || !h.screen.is_empty())
        {
            home.view.focus()
        } else {
            self.focus_address()
        }
    }

    /// Loads a page again. If it's the answer to a form, that would send the form again, so the user decides.
    fn reload(&mut self, id: u32) -> AnyResult {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return Ok(()) };
        let Some(view) = &tab.view else { return Ok(()) };
        if cfg!(not(windows)) && tab.hung {
            return self.unloaded(id, Default::default(), None); // The engine can't load it again in the same place.
        }
        if !tab.shield.is_posted() {
            return view.reload();
        }
        if id != self.active {
            return Ok(());
        }
        if self.fullscreen {
            // The question needs the toolbar. Resizing closes menus, so it's asked after that.
            self.set_fullscreen(false, false)?;
            send(&self.proxy, Msg::Reload);
            return Ok(());
        }
        self.run_script(Ui::Toolbar, "menuAt($('reload'), 'reloadMenu')")
    }

    fn focus_address(&self) -> AnyResult {
        self.toolbar.focus()?;
        self.toolbar.run("focusUrl()")
    }

    fn update_toolbar(&self) -> AnyResult {
        let Some(active) = self.tabs.get(self.active_index()) else { return Ok(()) };
        let url = active.url()?;
        let security = match url.split_once("://") {
            Some(("https", _)) if !self.bad_certificates.contains(site(&url)) => "secure",
            Some(("https" | "http", _)) => "insecure",
            _ => "",
        };
        self.window.set_title(&format!(
            "{}{} - Charlotte",
            active.name(),
            if self.private { " - Private" } else { "" }
        ));
        let split = self.split.as_ref().map(|s| s.tabs);
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|t| json!({ "pane": split.is_some_and(|s| s.contains(&t.id)), "id": t.id, "title": t.name(), "icon": t.picture(), "loading": t.loading, "pinned": t.pinned, "muted": t.muted, "audible": t.audible, "asleep": t.view.is_none() && !t.home }))
            .collect();
        let state = json!({
            "tabs": tabs,
            "active": active.id,
            "split": split.is_some(),
            "shield": is_web(&url).then(|| self.shield.is_on(&url)),
            "blocked": active.shield.count(),
            "wiki": self.wiki_allowed(&url).then_some(active.wiki.name()),
            "wikiFailed": active.wiki_failed,
            "hung": active.hung,
            "private": self.private,
            "url": screen(&url).filter(|s| !s.is_empty()).map_or_else(|| url.clone(), |s| format!("charlotte://{}", if s.starts_with("danger") { "danger" } else { s })),
            "key": active.forms.login || active.forms.typed.is_some(),
            "security": security,
            "bookmarked": self.bookmarks.data.find_url(&url).is_some(),
            "maximized": self.window.is_maximized(),
            "back": !active.past.is_empty() || active.view.as_ref().map_or(Ok(false), |view| view.can_go_back())?,
            "forward": !active.future.is_empty() || active.view.as_ref().map_or(Ok(false), |view| view.can_go_forward())?,
        });
        self.toolbar.run(&format!("render({state})"))
    }

    /// Closes the pages and Home views that weren't used for a while.
    fn unload_unused(&mut self) -> AnyResult {
        let now = Instant::now();
        self.lock_if_unused()?;
        if self.homes_until.is_some_and(|at| at <= now) {
            self.homes_until = None;
            self.homes.clear();
        }
        if self.load_at.is_some_and(|at| at <= now) {
            self.load_at = None;
            self.arrive(self.active)?;
        }
        if self.update_at.is_some_and(|at| at <= now) {
            self.update_at = Some(now + UPDATE_CHECK.min(self.idle.max(Duration::from_secs(1)))); // Tests don't wait.
            self.update_if_unused()?;
        }
        if self.expire_at.is_some_and(|at| at <= now) {
            self.expire_at = Some(now + EXPIRE_CHECK);
            if let Some(limit) = history::limit(&self.settings.data.history_keep) {
                self.forget_before(limit)?;
            }
        }
        let mut due = Vec::new();
        let downloading: Vec<_> = self.tabs.iter().map(|t| t.id).filter(|id| self.is_downloading(*id)).collect();
        for tab in self.tabs.iter_mut().filter(|t| t.sleep_at.is_some_and(|at| at <= now)) {
            // Nobody knows yet if there is typed text.
            if tab.loading && tab.forms.context.is_none() {
                tab.sleep_at = Some(now + LOADING_RETRY);
                continue;
            }
            (tab.sleep_at, tab.busy) = (Some(now + SLEEP_RETRY), true);
            if let Some(view) = &tab.view
                && !downloading.contains(&tab.id)
                && !view.is_playing()?
            {
                due.push(tab.id);
            }
        }
        due.into_iter().try_for_each(|id| self.unload(id, None))
    }

    /// When `unload_unused` has something to do.
    fn next_unload(&self) -> Option<Instant> {
        self.tabs
            .iter()
            .filter_map(|t| t.sleep_at)
            .chain(self.homes_until)
            .chain(self.load_at)
            .chain(self.vault.lock_at)
            .chain(self.update_at)
            .chain(self.expire_at)
            .min()
    }

    fn handle(&mut self, msg: Msg) -> AnyResult {
        match msg {
            Msg::Command(ui, text) => return self.command(ui, &text),
            Msg::Script(ui, script) => return self.run_script(ui, &script),
            Msg::Sites(ui, mut list) => {
                // Not any earlier, because the user may just have removed one.
                list.retain(|site| !self.settings.data.hidden_sites.contains(&site.host));
                return self.run_script(ui, &format!("setSites({})", json!(list)));
            }
            Msg::NewTab(url) => return self.open(&url),
            Msg::Link(id, url) => {
                let behind = self.tab(id).and_then(|tab| tab.forms.behind.take());
                return match behind.filter(|(at, _)| at.elapsed() < Duration::from_secs(1)) {
                    Some((_, text)) => self.open_behind(&url, text),
                    None => self.open(&url),
                };
            }
            Msg::Memory(full) => {
                self.memory_full = full;
                return self.layout();
            }
            Msg::CloseTab(id) => return self.close(id),
            Msg::CloseActive => return self.close(self.active),
            Msg::Changed(id) => {
                let on_screen = self.panes().contains(&id);
                let sites = &self.settings.data.focus_sites;
                let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { return Ok(()) };
                let Some(view) = &tab.view else { return Ok(()) };
                let url = view.url()?;
                if view.can_go_back()? {
                    tab.future.clear(); // The page went somewhere else since it was loaded again.
                }
                let keep_awake = sites.iter().any(|s| s == site(&url));
                let moved = on_screen && screen(&tab.url) != screen(&url);
                tab.url = url;
                if moved || tab.keep_awake != keep_awake {
                    self.layout()?;
                }
                if id != self.active {
                    return Ok(());
                }
                if moved {
                    self.focus()?;
                }
            }
            Msg::Focused(id) => return self.activate(id),
            Msg::HomeFocused(pane) => {
                return self.panes().get(pane).map_or(Ok(()), |id| self.activate(*id));
            }
            Msg::FocusScript(id, script) => {
                if let Some(tab) = self.tab(id) {
                    tab.focus_script = script;
                }
                return Ok(());
            }
            Msg::Title(id, title) => {
                if let Some(tab) = self.tab(id) {
                    tab.title = title;
                    if !tab.loading {
                        self.remember(id)?; // Pages that change their address by themselves.
                    }
                }
            }
            Msg::Icon(id, icon) => {
                let (folder, private) = (self.data_dir.join(ICONS), self.private);
                if let Some(tab) = self.tab(id) {
                    // Without it, the suggestion only shows a globe.
                    if !private {
                        let _ = history::save_icon(&folder, &tab.url, &icon);
                    }
                    tab.icon = icon;
                }
            }
            Msg::BadCertificate(url) => {
                self.bad_certificates.insert(site(&url).into());
            }
            Msg::Loading(id, loading) => {
                if let Some(tab) = self.tab(id) {
                    (tab.loading, tab.hung) = (loading, false);
                }
                if !loading {
                    self.remember(id)?;
                    self.apply_wiki(id)?; // Pages from the history skip `DomReady`.
                }
            }
            Msg::DomReady(id) => {
                let Some(tab) = self.tab(id) else { return Ok(()) };
                tab.wiki_failed = false;
                self.apply_wiki(id)?;
            }
            Msg::Wiki(id, worked) => {
                let Some(tab) = self.tab(id) else { return Ok(()) };
                tab.wiki_failed = !worked && tab.wiki != wiki::Mode::Off;
            }
            Msg::Unload(id, keep, history, step) => {
                if step.is_some() {
                    return self.unloaded(id, history, step);
                }
                // The user may have come back to the tab in the meantime.
                if self.panes().contains(&id) {
                    return Ok(());
                }
                if !keep {
                    return self.unloaded(id, history, None);
                }
                let Some(tab) = self.tab(id) else { return Ok(()) };
                tab.sleep_at = None;
                if let Some(view) = &tab.view {
                    view.suspend()?; // Saves less, but keeps the text.
                }
                return Ok(());
            }
            Msg::Form(id, context, url, note) => return self.note(id, context, &url, note),
            Msg::Fullscreen(id, on) => {
                self.activate(id)?;
                return if id == self.active { self.set_fullscreen(on, on) } else { Ok(()) };
            }
            Msg::FocusAddress => return self.focus_address(),
            Msg::Cycle(step) => {
                self.switched = Some(Instant::now()); // One press rarely comes alone.
                let next = (self.active_index() as isize + step).rem_euclid(self.tabs.len() as isize);
                return self.select(self.tabs[next as usize].id);
            }
            Msg::Nth(n) => {
                let id = if n == 9 { self.tabs.last() } else { self.tabs.get(n - 1) }.map(|t| t.id);
                return id.map_or(Ok(()), |id| self.select(id));
            }
            Msg::Filters(engine) => {
                self.shield.load(&engine);
                return Ok(());
            }
            Msg::DownloadStarting => return self.start_downloads(),
            Msg::Download(id, event) => return self.download_event(id, event),
            Msg::Dangers(list) => {
                *self.shield.dangers.write().unwrap() = list;
                return Ok(());
            }
            Msg::Danger(id, url) => {
                let warning = format!("about:blank#danger/{}", percent_encode(&url));
                let Some(tab) = self.tab(id) else { return Ok(()) };
                if let Some(view) = &tab.view {
                    view.load(&warning)?;
                }
            }
            Msg::Blocked(id) => {
                let active = id == self.active;
                let Some(tab) = self.tab(id) else { return Ok(()) };
                let count = tab.shield.news();
                return if active { self.run_script(Ui::Toolbar, &format!("setBlocked({count})")) } else { Ok(()) };
            }
            Msg::Failed(ui) => return self.revive(ui),
            // The tabs of a private window can't come back, so it's left alone.
            Msg::UpdateReady if self.private => return Ok(()),
            Msg::UpdateReady => {
                if !self.restarted || self.started.elapsed() > UPDATE_PAUSE {
                    self.update_at = Some(Instant::now());
                }
                self.update = true;
                return self.toolbar.run("showUpdate()");
            }
            Msg::EngineGone => {
                if self.tabs.is_empty() {
                    return Ok(()); // Every view of ours tells, and the first one was enough.
                }
                // Restarting with the page that crashed it could go on forever.
                if self.started.elapsed() < EARLY {
                    if self.active_tab().home {
                        self.tabs.clear();
                        native::show_error(engine::STOPS);
                        return Ok(());
                    }
                    self.active = self.add_tab("about:blank");
                }
                return self.restart();
            }
            Msg::Hung(id, hung) => {
                let proxy = self.proxy.clone();
                let Some(tab) = self.tab(id) else { return Ok(()) };
                tab.hung = hung;
                if let Some(view) = tab.view.as_ref().filter(|_| hung) {
                    // It answers once the page moves again.
                    ask(&view.core(), "Runtime.evaluate", json!({ "expression": "0" }), move |_| {
                        send(&proxy, Msg::Hung(id, false));
                        Ok(())
                    })?;
                }
            }
            Msg::Audio(id, audible) => {
                if let Some(tab) = self.tab(id) {
                    tab.audible = audible;
                }
            }
            Msg::Work(number, by_itself, busy) => {
                if number != self.asked {
                    return Ok(()); // Settled already.
                }
                self.asked += 1;
                if !busy {
                    return self.restart();
                }
                if by_itself {
                    return Ok(()); // It tries again later.
                }
                return self.run_script(Ui::Toolbar, "menuAt($('update'), 'updateMenu')");
            }
            Msg::Reload => return self.reload(self.active),
        }
        self.update_toolbar()
    }

    /// Builds one of our own pages again. The engine does this by itself for websites, with an error page.
    fn revive(&mut self, ui: Ui) -> AnyResult {
        match ui {
            Ui::Toolbar => {
                self.toolbar = engine::open_toolbar(self)?;
                (self.menu_open, self.panel) = (false, 0.0);
                self.overlay.clear();
            }
            Ui::Home(_) => self.homes.clear(),
        }
        self.layout()
    }

    fn run_script(&mut self, ui: Ui, script: &str) -> AnyResult {
        let view = match ui {
            Ui::Toolbar => &self.toolbar,
            Ui::Home(pane) => match self.homes.get_mut(pane) {
                Some(home) if home.ready => &home.view,
                Some(home) => {
                    home.waiting.push(script.into());
                    return Ok(());
                }
                None => return Ok(()), // Its pane closed in the meantime.
            },
        };
        view.run(script)
    }

    fn run_in_homes(&mut self, script: &str) -> AnyResult {
        (0..self.homes.len()).try_for_each(|pane| self.run_script(Ui::Home(pane), script))
    }

    /// Sends the saved bookmarks and settings to everything that shows them.
    fn show_saved(&mut self, undo: bool) -> AnyResult {
        *self.shield.paused.write().unwrap() = self.settings.data.unblocked_sites.clone();
        let state = json!({
            "home": { "revision": self.settings.revision, "data": self.settings.data },
            "bookmarks": { "revision": self.bookmarks.revision, "data": self.bookmarks.data },
        });
        self.run_in_homes(&format!("setState({state}, {undo})"))?;
        let bar: Option<Vec<_>> = self.settings.data.bookmarks_bar.then(|| {
            let item = |n: &Node| json!({ "id": n.id, "title": n.title, "icon": n.icon, "folder": n.url.is_none() });
            self.bookmarks.data.items.iter().map(item).collect()
        });
        self.run_script(Ui::Toolbar, &format!("renderBar({})", json!(bar)))?;
        self.layout()?;
        self.update_toolbar()
    }

    /// Shows what was saved. If saving failed, says why and goes back to the last good state.
    fn saved(&mut self, result: AnyResult) -> AnyResult {
        self.show_saved(result.is_err())?;
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                self.run_script(Ui::Home(self.active_pane()), &format!("notice({})", json!(error.to_string())))
            }
        }
    }

    /// Starts Charlotte again with the same tabs, once this engine is gone.
    fn restart(&mut self) -> AnyResult {
        let (engine, number) = (engine::process(self), std::process::id());
        let mut next = std::process::Command::new(std::env::current_exe()?);
        if self.private {
            next.arg(PRIVATE); // Nothing about its tabs goes on the disk.
        } else {
            std::fs::write(restart_file(&self.data_dir, number), serde_json::to_string(&self.tabs_now())?)?;
            next.args([RESTORED, &engine.to_string(), &number.to_string()]);
        }
        next.spawn()?;
        self.restarting = true;
        self.tabs.clear();
        Ok(())
    }

    /// Opens a part of the Home Tab, in a new tab unless one is already showing.
    fn open_home(&mut self, script: &str) -> AnyResult {
        if !self.active_tab().home {
            self.open("about:blank")?;
        }
        let pane = self.active_pane();
        self.homes[pane].view.focus()?;
        self.run_script(Ui::Home(pane), script)
    }

    /// Opens a screen such as `settings/privacy`, in a new tab unless a Home Tab is showing.
    fn open_screen(&mut self, name: &str) -> AnyResult {
        let url = format!("about:blank#{name}");
        if self.active_tab().home { self.go(&url) } else { self.open(&url) }
    }

    fn show_menu(&mut self, items: &[Item]) -> AnyResult {
        self.run_script(Ui::Toolbar, &format!("openMenu({}, {})", json!(items), self.menu_height()))
    }

    fn menu_height(&self) -> f64 {
        f64::from(self.window.size().1) / self.window.scale()
    }

    /// Handles a command from the toolbar, the Home Tab or a menu.
    fn command(&mut self, ui: Ui, text: &str) -> AnyResult {
        let (command, arg) = text.split_once(' ').unwrap_or((text, ""));
        // A Home Tab's commands are for its own pane.
        if let Ui::Home(pane) = ui
            && command != "ready"
            && let Some(id) = self.panes().get(pane)
        {
            self.activate(*id)?;
        }
        let tab = self.active_tab();
        let page = tab.view.as_ref();
        match command {
            "isDefault" | "makeDefault" => {
                let (proxy, make) = (self.proxy.clone(), command == "makeDefault");
                thread::spawn(move || {
                    let done = if make { native::make_default() } else { Ok(()) };
                    let trouble = done.err().map(|error| error.to_string());
                    send(&proxy, Msg::Script(ui, format!("setDefault({}, {})", native::is_default(), json!(trouble))));
                });
                return Ok(());
            }
            "ready" => {
                if let Ui::Home(pane) = ui
                    && let Some(home) = self.homes.get_mut(pane)
                {
                    home.ready = true;
                    let waiting = std::mem::take(&mut home.waiting);
                    if let Ok(image) = std::fs::read(self.data_dir.join(WALLPAPER)) {
                        let image = format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(image));
                        self.run_script(ui, &format!("setWallpaper({})", json!(image)))?;
                    }
                    let about = json!({ "version": env!("CARGO_PKG_VERSION"), "engine": engine::version()? });
                    self.run_script(ui, &format!("setAbout({about})"))?;
                    self.show_saved(false)?;
                    self.show_vault()?;
                    return waiting.iter().try_for_each(|script| self.run_script(ui, script));
                }
                if self.update {
                    self.toolbar.run("showUpdate()")?;
                }
                self.show_saved(false)?;
                return self.focus();
            }
            "refresh" => return self.update_toolbar(),
            "panel" => {
                self.panel = arg.parse::<f64>()?.clamp(0.0, 600.0);
                self.layout()?;
                self.window.raise(&self.toolbar)?;
            }

            // Pages and tabs
            "go" => return self.go(&to_url(arg)),
            "open" if is_web(arg) => return self.go(arg),
            "show" => return self.open_screen(arg),
            "openBookmark" => {
                let id: u64 = arg.parse()?;
                if let Some(url) = self.bookmarks.data.find(|n| n.id == id).and_then(|n| n.url.clone()) {
                    return self.go(&url);
                }
            }
            "openTab" if is_web(arg) => return self.open(arg),
            "openBehind" if is_web(arg) => return self.open_behind(arg, String::new()),
            "back" => return self.step(true),
            "forward" => return self.step(false),
            "reload" => return self.reload(self.active),
            "resubmit" => {
                // Unlike `Reload`, this doesn't ask again.
                if let Some(page) = page {
                    ask(&page.core(), "Page.reload", json!({}), |_| Ok(()))?;
                }
            }
            "home" => return self.go("about:blank"),
            // From the warning about a dangerous site.
            "leave" => {
                let back = page.map_or(Ok(false), |page| page.can_go_back())? || !tab.past.is_empty();
                return if back { self.step(true) } else { self.go("about:blank") };
            }
            "page" => return self.focus(),
            "new" => return self.open("about:blank"),
            "select" => return self.select(arg.parse()?),
            "close" => return self.close(arg.parse()?),
            "move" => {
                let (id, place) = arg.split_once(' ').ok_or("missing place")?;
                self.move_tab(id.parse()?, place.parse()?);
                return self.update_toolbar();
            }
            "pinTab" => {
                let id = arg.parse()?;
                let Some(tab) = self.tab(id) else { return Ok(()) };
                tab.pinned = !tab.pinned;
                let place = if tab.pinned { usize::MAX } else { 0 }; // Next to the other kind.
                self.move_tab(id, place);
                return self.update_toolbar();
            }
            "mute" => {
                let id = if arg.is_empty() { self.active } else { arg.parse()? };
                let Some(tab) = self.tab(id) else { return Ok(()) };
                tab.muted = !tab.muted;
                if let Some(view) = &tab.view {
                    view.mute(tab.muted)?;
                }
                return self.update_toolbar();
            }
            "duplicate" => {
                let id = if arg.is_empty() { self.active } else { arg.parse()? };
                let Some(index) = self.tabs.iter().position(|t| t.id == id) else { return Ok(()) };
                let saved = SavedTab { pinned: false, ..self.tabs[index].save() };
                let copy = self.restore(saved);
                self.move_tab(copy, index + 1);
                return self.select(copy);
            }
            "closeOthers" | "closeRight" => {
                let id: u32 = arg.parse()?;
                let Some(index) = self.tabs.iter().position(|t| t.id == id) else { return Ok(()) };
                let from = if command == "closeRight" { index } else { 0 };
                let gone = |t: &&Tab| t.id != id && !t.pinned;
                let ids: Vec<_> = self.tabs[from..].iter().filter(gone).map(|t| t.id).collect();
                if ids.contains(&self.active) {
                    self.select(id)?;
                }
                return ids.into_iter().try_for_each(|id| self.close(id));
            }
            "reopen" => return self.reopen(),
            "unloadNow" => {
                let id = arg.parse()?;
                if !self.panes().contains(&id) {
                    self.unload(id, None)?;
                }
            }
            "neverUnload" => {
                let id = arg.parse()?;
                let Some(tab) = self.tab(id) else { return Ok(()) };
                let host = site(&tab.url()?).to_string();
                let result = self.settings.edit(|s| {
                    let before = s.stay_sites.len();
                    s.stay_sites.retain(|s| *s != host);
                    if s.stay_sites.len() == before {
                        s.stay_sites.push(host);
                    }
                });
                return self.saved(result);
            }
            // The page's process may never answer again, so it gets a new one.
            "recover" => return self.unloaded(self.active, Default::default(), None),
            "splitOpen" if is_web(arg) => return self.open_beside(arg),
            "sendTo" => {
                let (id, pane) = arg.split_once(' ').ok_or("missing pane")?;
                return self.send_to_pane(id.parse()?, usize::from(pane == "1"));
            }
            "split" => {
                if self.split.is_none() {
                    return self.open_beside("about:blank");
                }
                self.end_split();
                self.layout()?;
                self.update_toolbar()?;
                return self.focus();
            }
            "blocking" => {
                let url = tab.url()?;
                if !is_web(&url) {
                    return Ok(());
                }
                let (host, on) = (site(&url).to_string(), self.shield.is_on(&url));
                let result = self.settings.edit(|s| {
                    s.unblocked_sites.retain(|s| *s != host);
                    if on {
                        s.unblocked_sites.push(host.clone());
                    }
                });
                let done = result.is_ok();
                self.saved(result)?; // First, because the page asks right away if it's blocked.
                if done {
                    self.forget_scripts()?;
                    self.reload(self.active)?;
                }
                return Ok(());
            }
            "updateLists" => self.update_lists.send(())?,
            "restart" => return self.ask_work(false),
            "restartNow" => return self.restart(),
            "focusMode" => return self.toggle_focus_mode(),
            "wiki" => {
                let tab = self.active_tab();
                if !self.wiki_allowed(&tab.url()?) {
                    return Ok(());
                }
                let usual = wiki::Mode::named(&self.settings.data.wiki_mode).unwrap_or(wiki::Mode::Interactive);
                let toggled = if tab.wiki == wiki::Mode::Off { usual } else { wiki::Mode::Off };
                return self.set_wiki(self.active, wiki::Mode::named(arg).unwrap_or(toggled));
            }
            "wikiLook" => return self.edit_wiki(|s| s.wiki_look = arg.into()),
            "wikiImages" => return self.edit_wiki(|s| s.wiki_images = !s.wiki_images),
            "wikiNever" => {
                let url = self.active_tab().url()?;
                let (host, never) = (site(&url).to_string(), self.wiki_allowed(&url));
                return self.edit_wiki(|s| {
                    s.wiki_never.retain(|s| *s != host);
                    if never {
                        s.wiki_never.push(host);
                    }
                });
            }
            "zoom" => {
                let now = self.zoom()?;
                let next = match arg {
                    "in" => ZOOM_STEPS.into_iter().find(|step| *step > now + 0.005),
                    _ => ZOOM_STEPS.into_iter().rev().find(|step| *step < now - 0.005),
                };
                if let (Some(next), Some(page)) = (next, page) {
                    page.set_zoom(next)?;
                    let percent = (next * 100.0).round();
                    self.run_script(Ui::Toolbar, &format!("$('percent')?.replaceChildren('{percent}%')"))?;
                }
            }
            #[cfg(windows)]
            "find" if !tab.home => page.map_or(Ok(()), View::find)?,
            // The engine only has a search bar of its own on Windows.
            #[cfg(not(windows))]
            "find" if !tab.home => {
                self.toolbar.focus()?;
                self.toolbar.run("openFinder()")?;
            }
            // Answers to what a site asked: "<number> <0 or 1>", and "<number> [<name>, <password>]".
            #[cfg(not(windows))]
            "permit" => {
                let (number, yes) = arg.split_once(' ').ok_or("missing answer")?;
                engine::answer(number.parse()?, if yes == "1" { engine::Reply::Yes } else { engine::Reply::No });
            }
            #[cfg(not(windows))]
            "signIn" => {
                let (number, what) = arg.split_once(' ').ok_or("missing answer")?;
                let (name, password) = serde_json::from_str(what)?;
                engine::answer(number.parse()?, engine::Reply::SignIn(name, password));
            }
            // "<forward> <again> <text>", with 0 or 1 for the first two.
            #[cfg(not(windows))]
            "findText" => {
                if let (Some(page), [forward, again, text]) = (page, &arg.splitn(3, ' ').collect::<Vec<_>>()[..]) {
                    page.find(text, *forward == "1", *again == "1")?;
                }
            }
            "showDownloads" => {
                self.show_downloads()?;
                return self.run_script(Ui::Toolbar, "openDownloads(true)");
            }
            "download" => return self.download_command(arg),
            // The user insists on a dangerous site.
            "trust" if is_web(arg) => {
                self.shield.trusted.write().unwrap().insert(site(arg).into());
                return self.go(arg);
            }
            "print" if !tab.home => page.map_or(Ok(()), View::print)?,

            "inspect" if !tab.home => page.map_or(Ok(()), |page| page.inspect(&self.proxy))?,

            "tasks" => engine::open_tasks(self)?,

            // Window
            "min" => self.window.minimize(),
            "max" => self.window.maximize(!self.window.is_maximized()),
            "resize" => self.window.resize_from_top()?,
            "quit" => return self.quit(),
            "quitNow" => self.tabs.clear(),
            "newWindow" | "newPrivate" => {
                if !self.fullscreen {
                    self.window.save_place(&self.data_dir, 30)?; // So it doesn't cover this one exactly.
                }
                engine::open_window(command == "newPrivate")?;
            }
            "fullscreen" => {
                self.set_fullscreen(!self.fullscreen, false)?;
                return self.focus();
            }

            // Bookmarks and favorites
            "star" => {
                let url = tab.url()?;
                if let Some(saved) = self.bookmarks.data.find_url(&url) {
                    // Ctrl+D only saves.
                    let id = saved.id;
                    return if arg == "menu" { self.open_menu("star", id) } else { Ok(()) };
                }
                if is_web(&url) {
                    let title = if tab.title.is_empty() { url.clone() } else { tab.title.clone() };
                    let icon = tab.icon.clone();
                    let result = self.bookmarks.edit(|b| b.add(&title, &url, &icon));
                    let play = result.is_ok() && !self.fullscreen; // The toolbar, which plays it, is hidden then.
                    self.saved(result)?;
                    if play {
                        let clip = BASE64_STANDARD.encode(include_bytes!("crawl.webp"));
                        self.run_script(Ui::Toolbar, &format!("crawl('data:image/webp;base64,{clip}')"))?;
                    }
                    return Ok(());
                }
            }
            "removeBookmark" => {
                let id = arg.parse()?;
                let result = self.bookmarks.edit(|b| b.remove(id));
                return self.saved(result);
            }
            "toggleBar" => {
                let result = self.settings.edit(|s| s.bookmarks_bar = !s.bookmarks_bar);
                return self.saved(result);
            }
            "saveBookmarks" => {
                let (revision, data) = arg.split_once(' ').ok_or("missing data")?;
                let result = self.bookmarks.replace(revision.parse()?, serde_json::from_str(data)?);
                return self.saved(result);
            }
            "saveHome" => {
                let (revision, data) = arg.split_once(' ').ok_or("missing data")?;
                let old = self.settings.data.clone();
                let result = self.settings.replace(revision.parse()?, serde_json::from_str(data)?);
                let new = &self.settings.data;
                let new_keep = new.history_keep.clone();
                let looks = |s: &Home| (s.wiki_look.clone(), s.wiki_images, s.wiki_never.clone());
                let (focus, wiki) = (old.focus_sites != new.focus_sites, looks(&old) != looks(new));
                if old.unblocked_sites != new.unblocked_sites {
                    self.forget_scripts()?;
                }
                if focus {
                    self.update_focus_scripts()?;
                }
                if wiki {
                    self.apply_wiki_everywhere()?;
                }
                if old.history_keep != new_keep {
                    self.expire_at = Some(Instant::now());
                }
                return self.saved(result);
            }
            "wallpaper" => {
                let result = save_wallpaper(&self.data_dir.join(WALLPAPER), arg);
                self.run_in_homes(&format!("setWallpaper({})", json!(arg)))?;
                return self.saved(result);
            }
            "manage" => return self.open_home("openBookmarks()"),

            // History
            "visits" => {
                let mut visits = history::read(&self.data_dir.join(HISTORY));
                visits.reverse();
                return self.run_script(ui, &format!("setVisits({})", json!(visits)));
            }
            "forget" => {
                let gone: Vec<history::Visit> = serde_json::from_str(arg)?;
                history::keep(&self.data_dir.join(HISTORY), |visit| !gone.contains(visit))?;
                self.forget_sites()?;
            }
            "clear" => return self.clear_data(ui, arg),

            // Passwords and personal info
            "vault" => return self.vault_order(ui, arg),
            "unlock" => {
                // A wrong one shows in the menu.
                let _ = self.vault.unlock(arg);
                self.show_vault()?;
                return self.run_script(Ui::Toolbar, "menuAgain()");
            }
            "fillLogin" => return self.fill(true, arg.parse()?),
            "fillPerson" => return self.fill(false, arg.parse()?),
            "saveTyped" => return self.answer_offer(true, false),
            "dropTyped" => return self.answer_offer(false, false),
            "neverSave" => return self.answer_offer(false, true),
            "key" | "login" | "person" => {
                let items = self.key_items(command)?;
                return if items.is_empty() { Ok(()) } else { self.show_menu(&items) };
            }

            "pin" => {
                let (url, title) = (tab.url()?, tab.title.clone());
                if is_web(&url) {
                    return self.open_home(&format!("openTile({})", json!({ "url": url, "title": title })));
                }
            }

            // Menus: "<name>" or "<name> <id>"
            "list" | "downloads" | "quitMenu" | "reloadMenu" | "updateMenu" | "shield" | "bookmarks" | "more"
            | "folder" | "barMenu" | "tabMenu" => {
                let id = if arg.is_empty() { 0 } else { arg.parse()? };
                return self.open_menu(command, id);
            }
            // Makes room for a menu, without showing anything yet.
            "room" => {
                self.menu_open = true;
                self.place_toolbar()?;
                self.window.raise(&self.toolbar)?;
            }
            // The parts of the window that open menus cover: "<x> <y> <width> <height>;..." in CSS pixels.
            "overlay" => {
                self.overlay = arg
                    .split(';')
                    .filter(|part| !part.is_empty())
                    .map(|part| {
                        let numbers = part.split(' ').map(str::parse).collect::<std::result::Result<Vec<f64>, _>>()?;
                        Ok(<[f64; 4]>::try_from(numbers).map_err(|_| "overlay needs four numbers")?)
                    })
                    .collect::<AnyResult<_>>()?;
                self.menu_open = !self.overlay.is_empty();
                self.place_toolbar()?;
            }

            // Background requests
            "sites" => self.send_sites(ui),
            "hideSite" => {
                let result = self.settings.edit(|s| {
                    s.hidden_sites.retain(|s| s != arg);
                    s.hidden_sites.push(arg.into());
                });
                return self.saved(result);
            }
            "suggest" => {
                let (query, proxy, search) = (arg.to_string(), self.proxy.clone(), as_address(arg).is_none());
                // Addresses aren't sent to the search engine.
                let ask = search && self.settings.data.suggestions && !arg.starts_with('?');
                thread::spawn(move || {
                    // Without a connection there are simply no suggestions.
                    let list = if ask { net::suggestions(&query).unwrap_or_default() } else { Vec::new() };
                    let reply = json!({ "query": query, "search": search, "list": list });
                    send(&proxy, Msg::Script(ui, format!("suggestions({reply})")));
                });
            }
            "fetch" => {
                let (id, url) = arg.split_once(' ').ok_or("fetch without a URL")?;
                let (id, url, proxy) = (id.parse::<u64>()?, url.to_string(), self.proxy.clone());
                thread::spawn(move || {
                    let reply = match net::get(&url) {
                        Ok(r) => {
                            json!({ "url": r.url, "type": r.content_type, "data": BASE64_STANDARD.encode(r.bytes) })
                        }
                        Err(error) => json!({ "error": error.to_string() }),
                    };
                    send(&proxy, Msg::Script(ui, format!("fetched({id}, {reply})")));
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Gives a page the visited sites for its suggestions. The page does the matching, so typing never waits.
    fn send_sites(&self, ui: Ui) {
        let (dir, proxy) = (self.data_dir.clone(), self.proxy.clone());
        thread::spawn(move || {
            let sites = history::sites(&history::read(&dir.join(HISTORY)), history::now());
            let mut icons = 0;
            let with_icon = |(host, url): (String, String)| {
                let icon = if icons < MAX_SITE_ICONS { history::icon(&dir.join(ICONS), &host) } else { String::new() };
                icons += usize::from(!icon.is_empty());
                Suggestion { host, url, icon }
            };
            let list = sites.into_iter().take(MAX_SITES).map(with_icon).collect();
            send(&proxy, Msg::Sites(ui, list));
        });
    }

    /// After history was deleted, the suggestions forget it too.
    fn forget_sites(&self) -> AnyResult {
        self.send_sites(Ui::Toolbar);
        (0..self.homes.len()).for_each(|pane| self.send_sites(Ui::Home(pane)));
        history::drop_icons(&self.data_dir.join(ICONS), &history::read(&self.data_dir.join(HISTORY)))
    }

    /// Deletes the visits before a moment, here and in the engine, which keeps its own list for visited links.
    fn forget_before(&mut self, limit: u64) -> AnyResult {
        self.forget_downloads(|record| record.id < limit)?;
        history::keep(&self.data_dir.join(HISTORY), |visit| visit.0 >= limit)?;
        self.forget_sites()?;
        let kinds = Kinds { history: true, downloads: true, ..Kinds::default() };
        engine::clear(self, kinds, 0, limit, |_| ())
    }

    /// With "when Charlotte closes", the last window to close takes the history with it.
    fn forget_on_close(&mut self) -> AnyResult {
        if self.private || self.restarting || self.settings.data.history_keep != "close" || !self.is_only_window()? {
            return Ok(());
        }
        self.forget_downloads(|_| true)?;
        history::keep(&self.data_dir.join(HISTORY), |_| false)?;
        history::drop_icons(&self.data_dir.join(ICONS), &[])
    }

    fn zoom(&self) -> AnyResult<f64> {
        self.active_tab().view.as_ref().map_or(Ok(1.0), View::zoom)
    }

    fn open_menu(&mut self, name: &str, id: u64) -> AnyResult {
        let items = self.menu_items(name, id)?;
        self.show_menu(&items)
    }

    /// Makes every page get its ad blocking scripts anew.
    fn forget_scripts(&self) -> AnyResult {
        for tab in &self.tabs {
            if let Some(view) = &tab.view {
                tab.shield.forget(&view.core(), None)?;
            }
        }
        Ok(())
    }

    /// Deletes browsing data: "<seconds back, or 0 for everything> <what>,<what>".
    fn clear_data(&mut self, ui: Ui, arg: &str) -> AnyResult {
        if self.private {
            // The engine would only delete what belongs to the private windows.
            return self
                .run_script(ui, "cleared('Use a normal window for this. Private windows forget by themselves.')");
        }
        let (seconds, what) = arg.split_once(' ').ok_or("missing data")?;
        let (seconds, now) = (seconds.parse::<u64>()?, history::now());
        let start = if seconds == 0 { 0 } else { now.saturating_sub(seconds * 1000) };
        let mut kinds = Kinds::default();
        for name in what.split(',') {
            match name {
                "history" => {
                    history::keep(&self.data_dir.join(HISTORY), |visit| visit.0 < start)?;
                    self.tabs.iter_mut().for_each(|tab| tab.visited.clear());
                    self.closed.clear();
                    self.forget_sites()?;
                    kinds.history = true;
                }
                "downloads" => {
                    self.forget_downloads(|record| record.id >= start)?;
                    self.show_downloads()?;
                    kinds.downloads = true;
                }
                "cookies" => kinds.cookies = true,
                "cache" => kinds.cache = true,
                _ => {}
            }
        }
        let proxy = self.proxy.clone();
        engine::clear(self, kinds, start, now, move |worked| {
            let text = if worked { "Browsing data deleted." } else { "Some data couldn't be deleted." };
            send(&proxy, Msg::Script(ui, format!("cleared({})", json!(text))));
        })
    }

    fn wiki_items(&self, tab: &Tab, url: &str) -> Vec<Item> {
        let (allowed, settings) = (self.wiki_allowed(url), &self.settings.data);
        let mode = |label, mode: wiki::Mode| {
            Item::new("", label, format!("wiki {}", mode.name())).checked(allowed && tab.wiki == mode).enabled(allowed)
        };
        let look = |label, name| Item::new("", label, format!("wikiLook {name}")).checked(settings.wiki_look == name);
        vec![
            mode("Off", wiki::Mode::Off).keys("F9"),
            mode("Simple", wiki::Mode::Interactive),
            mode("Advanced, keeps the layout", wiki::Mode::Advanced),
            mode("Rebuilt, for web apps", wiki::Mode::Rebuilt),
            mode("Strict, without scripts", wiki::Mode::Strict),
            Item::line(),
            look("Light", "light"),
            look("Paper", "paper"),
            look("High contrast", "print"),
            Item::line(),
            Item::new("", "Show images", "wikiImages").checked(settings.wiki_images),
            Item::new("", "Never on this site", "wikiNever").checked(!allowed),
        ]
    }

    fn menu_items(&self, name: &str, id: u64) -> AnyResult<Vec<Item>> {
        let bookmark = self.bookmarks.data.find(|node| node.id == id);
        let active = self.active_tab();
        let url = active.url()?;
        let web = is_web(&url);
        Ok(match name {
            "list" => {
                let spider = spider();
                let item = |t: &Tab| {
                    let icon = if t.picture() == "spider" { &spider } else { t.picture() };
                    Item::new(icon, t.name(), format!("select {}", t.id)).checked(t.id == self.active)
                };
                self.tabs.iter().map(item).collect()
            }
            "shield" => {
                let count = active.shield.count();
                let updated = match lists::oldest(&self.data_dir.join(FILTERS)).map(|age| age.as_secs() / 3600) {
                    None => "not downloaded yet".into(),
                    Some(0) => "updated just now".into(),
                    Some(hours) => format!("updated {hours} h ago"),
                };
                vec![
                    Item::new("", &format!("{count} ads and trackers blocked on this page"), "").enabled(false),
                    Item::line(),
                    Item::new("shield", "Block ads and trackers on this site", "blocking")
                        .checked(self.shield.is_on(&url)),
                    Item::new("reload", &format!("Update filter lists ({updated})"), "updateLists"),
                ]
            }
            "reloadMenu" => vec![
                Item::new("", "This page came from a form you sent", "").enabled(false),
                Item::new("reload", "Resubmit form data", "resubmit"),
            ],
            "updateMenu" => vec![
                Item::new("", "A page holds something that a restart would lose", "").enabled(false),
                Item::new("reload", "Restart anyway", "restartNow"),
            ],
            "wikiMenu" => self.wiki_items(active, &url),
            "downloads" => vec![Item::downloads()],
            "quitMenu" => vec![
                Item::new("", "Files are still being downloaded", "").enabled(false),
                Item::new("x", "Stop them and close", "quitNow"),
            ],
            "tabMenu" => {
                let on = |pane: usize| self.split.as_ref().is_some_and(|s| u64::from(s.tabs[pane]) == id);
                let Some(tab) = self.tabs.iter().find(|t| u64::from(t.id) == id) else { return Ok(Vec::new()) };
                let (page, shown) = (!tab.home, self.panes().contains(&tab.id));
                let index = self.tabs.iter().position(|t| t.id == tab.id).unwrap_or(0);
                let others = |t: &Tab| t.id != tab.id && !t.pinned;
                let stays = self.settings.data.stay_sites.iter().any(|s| s == site(&tab.url));
                vec![
                    Item::new("tab", "New tab", "new").keys("Ctrl+T"),
                    Item::new("history", "Reopen closed tab", "reopen")
                        .keys("Ctrl+Shift+T")
                        .enabled(!self.closed.is_empty()),
                    Item::line(),
                    Item::new("copy", "Duplicate tab", format!("duplicate {id}")).keys("Ctrl+Shift+K"),
                    Item::new("pin", if tab.pinned { "Unpin tab" } else { "Pin tab" }, format!("pinTab {id}")),
                    if tab.muted {
                        Item::new("sound", "Unmute tab", format!("mute {id}"))
                    } else {
                        Item::new("muted", "Mute tab", format!("mute {id}"))
                    },
                    Item::line(),
                    Item::new("tasks", "Unload now", format!("unloadNow {id}")).enabled(!shown && tab.view.is_some()),
                    Item::new("eye", "Never unload this site", format!("neverUnload {id}"))
                        .checked(stays)
                        .enabled(page),
                    Item::line(),
                    Item::new("left", "Send to left pane", format!("sendTo {id} 0")).enabled(!on(0)),
                    Item::new("right", "Send to right pane", format!("sendTo {id} 1")).enabled(!on(1)),
                    Item::line(),
                    Item::new("x", "Close tab", format!("close {id}")).keys("Ctrl+W"),
                    Item::new("", "Close other tabs", format!("closeOthers {id}"))
                        .enabled(self.tabs.iter().any(others)),
                    Item::new("", "Close tabs to the right", format!("closeRight {id}"))
                        .enabled(self.tabs[index..].iter().any(others)),
                ]
            }
            "star" => vec![
                Item::new("trash", "Remove bookmark", format!("removeBookmark {id}")),
                Item::new("edit", "Edit in bookmark manager", "manage"),
            ],
            "folder" => menus::tree(bookmark.map_or(&[], |node| &node.children)),
            "barMenu" => {
                let mut items = Vec::new();
                if let Some(url) = bookmark.and_then(|node| node.url.as_ref()) {
                    items.extend([
                        Item::new("tab", "Open in new tab", format!("openTab {url}")),
                        Item::new("split", "Open in split view", format!("splitOpen {url}")),
                        Item::new("trash", "Remove bookmark", format!("removeBookmark {id}")),
                    ]);
                }
                items.push(Item::new("favorites", "Bookmark manager", "manage"));
                items
            }
            "bookmarks" => {
                let mut items = vec![
                    Item::new("window", "Show bookmarks bar", "toggleBar")
                        .keys("Ctrl+Shift+B")
                        .checked(self.settings.data.bookmarks_bar),
                    Item::new("favorites", "Bookmark manager", "manage").keys("Ctrl+Shift+O"),
                    Item::line(),
                ];
                items.extend(menus::tree(&self.bookmarks.data.items));
                items
            }
            _ => vec![
                Item::new("tab", "New tab", "new").keys("Ctrl+T"),
                Item::new("window", "New window", "newWindow").keys("Ctrl+N"),
                Item::new("private", "New private window", "newPrivate").keys("Ctrl+Shift+N"),
                Item::line(),
                Item::zoom((self.zoom()? * 100.0).round() as u32),
                Item::line(),
                Item::new("favorites", "Bookmarks", "manage").keys("Ctrl+Shift+O"),
                Item::new("history", "History", "show history").keys("Ctrl+H"),
                Item::new("download", "Downloads", "showDownloads").keys("Ctrl+J"),
                Item::new("pin", "Pin this page to the Home Tab", "pin").enabled(web),
                Item::line(),
                Item::new("print", "Print", "print").keys("Ctrl+P").enabled(web),
                Item::new("split", "Split screen", "split").checked(self.split.is_some()),
                Item::new("search", "Find on page", "find").keys("Ctrl+F").enabled(web),
                Item::new("wiki", "Wiki Mode", "").children(self.wiki_items(active, &url)).enabled(web),
                Item::new("eye", "Always in Focus on this site", "focusMode")
                    .checked(self.settings.data.focus_sites.iter().any(|s| s == site(&url)))
                    .enabled(web),
                Item::line(),
                Item::new("tasks", "Browser task manager", "tasks").keys("Shift+Esc"),
                Item::new("code", "Inspect page", "inspect").keys("F12").enabled(web),
                Item::new("gear", "Settings", "show settings"),
            ],
        })
    }
}

/// Where the tabs are while Charlotte restarts. `number` is the process that wrote them.
fn restart_file(data_dir: &Path, number: u32) -> PathBuf {
    data_dir.join(format!("restart-{number}.json"))
}

/// Saves a JPEG sent by the Home Tab, or removes the wallpaper if there is none.
fn save_wallpaper(path: &Path, image: &str) -> AnyResult {
    if image.is_empty() {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    let data = image.strip_prefix("data:image/jpeg;base64,").ok_or("The wallpaper isn't a JPEG image.")?;
    if data.len() > MAX_WALLPAPER_CHARS {
        return Err("The wallpaper is too large.".into());
    }
    Ok(std::fs::write(path, BASE64_STANDARD.decode(data)?)?)
}

/// The address for what the program was started with.
fn start_url(arg: &str) -> String {
    let path = Path::new(arg);
    if path.is_absolute() { native::file_url(path) } else { to_url(arg) }
}

fn focus_script(sites: &[String]) -> String {
    include_str!("focus.js").replace("/* sites */", &json!(sites).to_string())
}

/// Charlotte's own icon, for tabs that show the Home Tab.
fn spider() -> String {
    format!("data:image/png;base64,{}", BASE64_STANDARD.encode(include_bytes!("icon.png")))
}

/// One of the browser's own pages, with everything it includes. `bridge` is a script that comes first.
fn trusted_html(html: &str, bridge: &str) -> String {
    html.replace("/* shared.js */", &format!("{bridge}{}", include_str!("shared.js")))
        .replace("<!-- screens.html -->", include_str!("screens.html"))
        .replace("<!-- icons.svg -->", include_str!("icons.svg"))
        .replace("/* icon.png */", &spider())
}

/// What a key does everywhere in the browser. The numbers are those of Windows, which Chromium uses on every system.
fn shortcut(ctrl: bool, shift: bool, alt: bool, key: u32) -> Option<Msg> {
    const TAB: u32 = 0x09;
    const ESCAPE: u32 = 0x1B;
    const PAGE_UP: u32 = 0x21;
    const PAGE_DOWN: u32 = 0x22;
    const HOME: u32 = 0x24;
    const LEFT: u32 = 0x25;
    const RIGHT: u32 = 0x27;
    const DELETE: u32 = 0x2E;
    const F4: u32 = 0x73;
    const F5: u32 = 0x74;
    const F6: u32 = 0x75;
    const F9: u32 = 0x78;
    const F11: u32 = 0x7A;
    const F12: u32 = 0x7B;
    let run = |command: &str| Msg::Command(Ui::Toolbar, command.into());
    Some(match (ctrl, shift, alt, key) {
        (true, false, false, 0x54) => Msg::NewTab("about:blank".into()), // T
        (true, false, false, 0x57) => Msg::CloseActive,                  // W
        (true, false, false, 0x4C) => Msg::FocusAddress,                 // L
        (true, false, false, 0x44) => run("star"),                       // D
        (true, false, false, 0x46) => run("find"),                       // F
        (true, false, false, 0x48) => run("show history"),               // H
        (true, false, false, 0x4A) => run("showDownloads"),              // J
        (true, true, false, 0x4E) => run("newPrivate"),
        (true, false, false, 0x4E) => run("newWindow"), // N
        (true, false, false, 0x50) => run("print"),     // P
        (false, true, false, ESCAPE) => run("tasks"),
        (false, false, false, F9) => run("wiki"),
        (false, false, false, F11) => run("fullscreen"),
        (false, false, false, F12) | (true, true, false, 0x49) => run("inspect"), // I
        (true, true, false, 0x42) => run("toggleBar"),                            // B
        (true, true, false, 0x4F) => run("manage"),                               // O
        (true, false, false, 0x52) | (false, false, false, F5) => Msg::Reload,    // R
        (true, true, false, 0x54) => run("reopen"),                               // T
        (true, true, false, 0x4B) => run("duplicate"),                            // K
        (true, true, false, 0x57) => run("quit"),                                 // W
        (true, true, false, DELETE) => run("show settings/privacy"),
        (true, false, false, F4) => Msg::CloseActive,
        (false, false, false, F6) | (false, false, true, 0x44) => Msg::FocusAddress, // D
        (false, false, true, LEFT) => run("back"),
        (false, false, true, RIGHT) => run("forward"),
        (false, false, true, HOME) => run("home"),
        (true, false, false, TAB | PAGE_DOWN) => Msg::Cycle(1),
        (true, true, false, TAB) | (true, false, false, PAGE_UP) => Msg::Cycle(-1),
        (true, false, false, 0x31..=0x39) => Msg::Nth((key - 0x30) as usize),
        _ => return None,
    })
}

/// The tabs from before a restart, if this is one. It first waits for the old engine to end, because a new window would
/// keep using it.
fn read_restarted(data_dir: &Path, args: &[String]) -> AnyResult<Option<Session>> {
    let [first, engine, number] = args else { return Ok(None) };
    if first != RESTORED {
        return Ok(None);
    }
    native::wait_for_exit(engine.parse()?);
    let file = restart_file(data_dir, number.parse()?);
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    let _ = std::fs::remove_file(file);
    Ok(Some(serde_json::from_str(&text).unwrap_or_default()))
}

/// What a browser starts with.
struct Start {
    window: Window,
    toolbar: View,
    lock: Lock,
    proxy: Proxy,
    data_dir: PathBuf,
    private: bool,
    restarted: Option<Session>,
    /// The addresses to open.
    args: Vec<String>,
}

#[cfg(windows)]
fn main() {
    if let Err(error) = setup::run().and_then(|done| if done { Ok(()) } else { engine::run() }) {
        native::show_error(&error.to_string());
    }
}

#[cfg(not(windows))]
fn main() {
    if let Err(error) = engine::run() {
        native::show_error(&error.to_string());
        std::process::exit(1);
    }
}
