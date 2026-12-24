//! Talks to the engine about the page in a tab, over the protocol of its developer tools. This way pages never get a channel
//! to call Charlotte. Only for CEF's UI thread.
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::atomic::{AtomicI32, Ordering},
};

use cef::*;
use serde_json::{Value, json};

type Answer = Box<dyn FnOnce(Value)>;
/// Gets the name of an event, and what comes with it.
type Listener = Rc<dyn Fn(&Browser, &str, &Value)>;

/// A script that runs before the page's own ones, and what the engine calls it in each session.
struct Script {
    code: String,
    ids: Vec<(String, String)>,
}

struct Link {
    /// The engine only reports while this exists.
    _observer: Option<Registration>,
    waiting: HashMap<i32, Answer>,
    /// Frames from other sites have a process of their own, and with it a session of their own. The page's own is "".
    sessions: Vec<String>,
    scripts: HashMap<String, Script>,
    /// Hears what happens in the page itself, without the frames that have a session of their own.
    listener: Option<Listener>,
}

thread_local! {
    /// By the number of the engine's browser.
    static LINKS: RefCell<HashMap<i32, Link>> = RefCell::default();
}
static NEXT: AtomicI32 = AtomicI32::new(1);

fn with<T>(browser: &Browser, work: impl FnOnce(&mut Link) -> T) -> Option<T> {
    LINKS.with_borrow_mut(|links| links.get_mut(&browser.identifier()).map(work))
}

pub fn connect(browser: &Browser) {
    let _observer = browser.host().and_then(|host| host.add_dev_tools_message_observer(Some(&mut Observer::new())));
    let link =
        Link { _observer, waiting: HashMap::new(), sessions: Vec::new(), scripts: HashMap::new(), listener: None };
    LINKS.with_borrow_mut(|links| links.insert(browser.identifier(), link));
    enter(browser, "");
}

pub fn disconnect(browser: &Browser) {
    // Dropping it calls the engine, so it happens after the borrow.
    drop(LINKS.with_borrow_mut(|links| links.remove(&browser.identifier())));
}

pub fn listen(browser: &Browser, listener: impl Fn(&Browser, &str, &Value) + 'static) {
    with(browser, |link| link.listener = Some(Rc::new(listener)));
}

/// Asks about the page. The answer comes when the page gives it, or never once the page is gone.
pub fn ask(browser: &Browser, method: &str, params: Value, answer: impl FnOnce(Value) + 'static) {
    ask_in(browser, "", method, params, answer);
}

fn ask_in(browser: &Browser, session: &str, method: &str, params: Value, answer: impl FnOnce(Value) + 'static) {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    if with(browser, |link| link.waiting.insert(id, Box::new(answer))).is_none() {
        return;
    }
    let mut message = json!({ "id": id, "method": method, "params": params });
    if !session.is_empty() {
        message["sessionId"] = session.into();
    }
    if let Some(host) = browser.host() {
        host.send_dev_tools_message(Some(message.to_string().as_bytes()));
    }
}

/// Prepares a session: the scripts so far, and a session for every frame in it that needs one.
fn enter(browser: &Browser, session: &str) {
    ask_in(browser, session, "Page.enable", json!({}), |_| ());
    let frames = json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
        "filter": [{ "type": "iframe" }] });
    ask_in(browser, session, "Target.setAutoAttach", frames, |_| ());
    let names = with(browser, |link| {
        link.sessions.push(session.into());
        link.scripts.keys().cloned().collect::<Vec<_>>()
    });
    names.unwrap_or_default().iter().for_each(|name| add(browser, session, name));
}

fn add(browser: &Browser, session: &str, name: &str) {
    let Some(code) = with(browser, |link| link.scripts.get(name).map(|script| script.code.clone())).flatten() else {
        return;
    };
    let (again, place, name, added) = (browser.clone(), session.to_string(), name.to_string(), code.clone());
    ask_in(browser, session, "Page.addScriptToEvaluateOnNewDocument", json!({ "source": code }), move |answer| {
        let Some(id) = answer["identifier"].as_str().map(String::from) else { return };
        let kept = with(&again, |link| match link.scripts.get_mut(&name) {
            Some(script) if script.code == added => {
                script.ids.push((place.clone(), id.clone()));
                true
            }
            _ => false, // Replaced in the meantime.
        });
        if kept == Some(false) {
            remove(&again, vec![(place, id)]);
        }
    });
}

fn remove(browser: &Browser, ids: Vec<(String, String)>) {
    for (session, id) in ids {
        ask_in(browser, &session, "Page.removeScriptToEvaluateOnNewDocument", json!({ "identifier": id }), |_| ());
    }
}

/// Runs a script before the page's own ones, in every frame and from the next page on. Replaces the one with the same name.
pub fn set_script(browser: &Browser, name: &str, code: &str) {
    if with(browser, |link| link.scripts.get(name).is_some_and(|script| script.code == code)) == Some(true) {
        return; // It would run twice.
    }
    let script = Script { code: code.into(), ids: Vec::new() };
    let Some((old, sessions)) = with(browser, |link| (link.scripts.insert(name.into(), script), link.sessions.clone()))
    else {
        return;
    };
    remove(browser, old.map(|script| script.ids).unwrap_or_default());
    sessions.iter().for_each(|session| add(browser, session, name));
}

/// Removes the scripts with other names.
pub fn keep_scripts(browser: &Browser, keep: impl Fn(&str) -> bool) {
    let old = with(browser, |link| link.scripts.extract_if(|name, _| !keep(name)).flat_map(|(_, s)| s.ids).collect());
    remove(browser, old.unwrap_or_default());
}

wrap_dev_tools_message_observer! {
    struct Observer;

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(&self, browser: Option<&mut Browser>, message: Option<&[u8]>) -> std::os::raw::c_int {
            // CEF's own way of reading these doesn't know about sessions.
            let message = message.and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
            let (Some(browser), Some(mut message)) = (browser, message) else { return 1 };
            if let Some(id) = message["id"].as_i64() {
                let answer = with(browser, |link| link.waiting.remove(&(id as i32))).flatten();
                if let (Some(answer), Some(result)) = (answer, message.get_mut("result")) {
                    answer(result.take());
                }
                return 1;
            }
            // The engine only notes that a frame waits after it has told us, so an answer from in here would be lost.
            post_task(ThreadId::UI, Some(&mut Event::new(browser.clone(), message)));
            1
        }
    }
}

wrap_task! {
    struct Event {
        browser: Browser,
        message: Value,
    }

    impl Task {
        fn execute(&self) {
            let session = self.message["params"]["sessionId"].as_str().unwrap_or_default();
            match self.message["method"].as_str() {
                Some("Target.attachedToTarget") => {
                    enter(&self.browser, session);
                    // The frame has waited for its scripts until now.
                    ask_in(&self.browser, session, "Runtime.runIfWaitingForDebugger", json!({}), |_| ());
                }
                Some("Target.detachedFromTarget") => {
                    with(&self.browser, |link| {
                        link.sessions.retain(|s| s != session);
                        link.scripts.values_mut().for_each(|script| script.ids.retain(|(s, _)| s != session));
                    });
                }
                Some(name) if self.message["sessionId"].is_null() => {
                    if let Some(listener) = with(&self.browser, |link| link.listener.clone()).flatten() {
                        listener(&self.browser, name, &self.message["params"]);
                    }
                }
                _ => {}
            }
        }
    }
}
