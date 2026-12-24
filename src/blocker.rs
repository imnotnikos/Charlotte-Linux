//! What to block: requests, leftover boxes, and the scripts that lists use against stubborn ads. `shield` applies it to the
//! pages of the engine.
use std::{collections::HashSet, sync::RwLock};

use adblock::{Engine, cosmetic_filter_cache::ProceduralOrActionFilter, request::Request};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde_json::json;

use crate::{
    address::{is_web, site},
    lists,
};

/// Shared by all tabs.
#[derive(Default)]
pub struct Shield {
    /// Empty until the first lists have been downloaded.
    engine: RwLock<Option<Engine>>,
    /// Sites (host and port) where the user turned blocking off.
    pub paused: RwLock<Vec<String>>,
    /// Dangerous places, for `lists::is_listed`.
    pub dangers: RwLock<Vec<u64>>,
    /// Dangerous sites (host and port) that the user opened anyway. Until Charlotte closes.
    pub trusted: RwLock<HashSet<String>>,
}

impl Shield {
    pub fn load(&self, engine: &[u8]) {
        let mut new = Engine::default();
        if new.deserialize(engine).is_ok() {
            new.use_resources(lists::resources());
            *self.engine.write().unwrap() = Some(new);
        }
    }

    pub fn is_on(&self, url: &str) -> bool {
        is_web(url) && !self.paused.read().unwrap().iter().any(|s| s == site(url))
    }

    pub fn is_dangerous(&self, url: &str) -> bool {
        lists::is_listed(&self.dangers.read().unwrap(), url) && !self.trusted.read().unwrap().contains(site(url))
    }

    /// `None` lets the request through. Otherwise it's blocked, and may get a stand-in: its type and content.
    pub fn check(&self, url: &str, page: &str, kind: &str, method: &str) -> Option<Option<(String, Vec<u8>)>> {
        let engine = self.engine.read().unwrap();
        let result = engine.as_ref()?.check_network_request(&Request::new(url, page, kind, method).ok()?);
        result.should_block().then(|| {
            let (kind, data) = result.redirect.as_ref()?.strip_prefix("data:")?.split_once(";base64,")?;
            Some((kind.into(), BASE64_STANDARD.decode(data).ok()?))
        })
    }

    /// A script that prepares a page before its own scripts run, if any list has something for that site.
    pub fn prepare(&self, url: &str) -> Option<String> {
        let engine = self.engine.read().unwrap();
        let found = engine.as_ref()?.url_cosmetic_resources(url);
        let mut css = hide(found.hide_selectors);
        for action in &found.procedural_actions {
            if let Some((selector, style)) =
                serde_json::from_str::<ProceduralOrActionFilter>(action).ok().and_then(|action| action.as_css())
            {
                css += &format!("{selector}{{{style}}}\n");
            }
        }
        if css.is_empty() && found.injected_script.is_empty() {
            return None;
        }
        let (host, css, script) = (json!(site(url)), json!(css), found.injected_script);
        // The engine runs this in every frame of the tab.
        Some(format!(
            "(() => {{ if (location.host !== {host}) return;\n\
             {{ const sheet = new CSSStyleSheet(); sheet.replaceSync({css}); document.adoptedStyleSheets.push(sheet); }}\n\
             {script}\n}})()"
        ))
    }

    /// Rules for boxes with a well-known class or id, which apply on every site.
    pub fn hide_names(&self, url: &str, names: &[String]) -> String {
        let engine = self.engine.read().unwrap();
        let Some(engine) = engine.as_ref() else { return String::new() };
        let found = engine.url_cosmetic_resources(url);
        if found.generichide {
            return String::new();
        }
        let of = |mark| names.iter().filter_map(move |name| name.strip_prefix(mark));
        hide(engine.hidden_class_id_selectors(of('.'), of('#'), &found.exceptions))
    }
}

/// One rule for each selector, because a browser drops a whole rule if it doesn't understand one part.
fn hide(selectors: impl IntoIterator<Item = String>) -> String {
    selectors.into_iter().map(|selector| format!("{selector}{{display:none!important}}\n")).collect()
}

/// The address without the codes that ad networks and newsletters add to recognize people, if it has any.
pub fn without_codes(url: &str) -> Option<String> {
    const CODES: [&str; 23] = [
        "gclid",
        "gclsrc",
        "gbraid",
        "wbraid",
        "dclid",
        "fbclid",
        "msclkid",
        "twclid",
        "ttclid",
        "yclid",
        "igshid",
        "igsh",
        "li_fat_id",
        "mc_eid",
        "mkt_tok",
        "srsltid",
        "vero_id",
        "oly_enc_id",
        "oly_anon_id",
        "_hsenc",
        "_hsmi",
        "wickedid",
        "s_cid",
    ];
    let (front, hash) = url.split_once('#').map_or((url, None), |(front, hash)| (front, Some(hash)));
    let (page, query) = front.split_once('?')?;
    let is_code = |part: &&str| {
        let name = part.split('=').next().unwrap_or_default();
        name.starts_with("utm_") || CODES.contains(&name)
    };
    if !query.split('&').any(|part| is_code(&part)) {
        return None;
    }
    let kept: Vec<_> = query.split('&').filter(|part| !is_code(part)).collect();
    let query = if kept.is_empty() { String::new() } else { format!("?{}", kept.join("&")) };
    Some(format!("{page}{query}{}", hash.map(|hash| format!("#{hash}")).unwrap_or_default()))
}
