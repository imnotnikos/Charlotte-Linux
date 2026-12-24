//! Web requests made by the browser itself, using the engine's web client.
//! They carry no cookies, and they block, so call them from their own thread.
use std::sync::{
    Arc, Mutex,
    mpsc::{Sender, channel},
};

use cef::*;

use crate::{
    AnyResult,
    address::{is_web, percent_encode},
};

const MAX_BYTES: usize = 2 * 1024 * 1024;

pub struct Reply {
    /// Where redirects ended up.
    pub url: String,
    pub content_type: String,
    /// Cut off at the limit. The interesting part of a page is at the top.
    pub bytes: Vec<u8>,
}

/// The address, type and status of an answer, or the engine's error.
type End = Result<(String, String, i32), String>;

pub fn get(url: &str) -> AnyResult<Reply> {
    get_up_to(url, MAX_BYTES)
}

pub fn get_up_to(url: &str, limit: usize) -> AnyResult<Reply> {
    if !is_web(url) {
        return Err("Only http and https addresses work here.".into());
    }
    let (done, end) = channel();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    // The engine only takes requests on threads of its own.
    if post_task(ThreadId::UI, Some(&mut Start::new(url.into(), limit, bytes.clone(), done))) != 1 {
        return Err("The engine isn't running.".into());
    }
    let (url, content_type, status) = end.recv().map_err(|_| "The engine dropped the request.")??;
    if !(200..300).contains(&status) {
        return Err(format!("The site answered with error {status}.").into());
    }
    let mut bytes = std::mem::take(&mut *bytes.lock().unwrap());
    bytes.truncate(limit);
    Ok(Reply { url, content_type, bytes })
}

pub fn suggestions(query: &str) -> AnyResult<Vec<String>> {
    let reply = get(&format!("https://duckduckgo.com/ac/?q={}&type=list", percent_encode(query)))?;
    let (_, list): (String, Vec<String>) = serde_json::from_slice(&reply.bytes)?;
    Ok(list)
}

wrap_task! {
    struct Start {
        url: String,
        limit: usize,
        bytes: Arc<Mutex<Vec<u8>>>,
        done: Sender<End>,
    }

    impl Task {
        fn execute(&self) {
            let Some(mut request) = request_create() else { return };
            request.set_url(Some(&self.url.as_str().into()));
            request.set_flags(sys::cef_urlrequest_flags_t::UR_FLAG_DISABLE_CACHE.0 as i32); // Leaves nothing on the disk.
            request.set_header_by_name(Some(&"User-Agent".into()), Some(&"Mozilla/5.0 (compatible; Charlotte)".into()), 1);
            let kept = Arc::default();
            let mut answer = Answer::new(self.limit, self.bytes.clone(), self.done.clone(), Arc::clone(&kept));
            // Without a request, nobody has `done` any more, which ends the waiting.
            *kept.lock().unwrap() = urlrequest_create(Some(&mut request), Some(&mut answer), None);
        }
    }
}

wrap_urlrequest_client! {
    struct Answer {
        limit: usize,
        bytes: Arc<Mutex<Vec<u8>>>,
        done: Sender<End>,
        // The request itself. The engine drops it when nobody has it any more.
        kept: Arc<Mutex<Option<Urlrequest>>>,
    }

    impl UrlrequestClient {
        fn on_download_data(&self, request: Option<&mut Urlrequest>, data: *const u8, data_length: usize) {
            let mut bytes = self.bytes.lock().unwrap();
            // The engine says how much there is.
            bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(data, data_length) });
            if bytes.len() >= self.limit && let Some(request) = request {
                drop(bytes);
                request.cancel();
            }
        }
        fn on_request_complete(&self, request: Option<&mut Urlrequest>) {
            let response = request.as_ref().and_then(|r| r.response());
            let full = self.bytes.lock().unwrap().len() >= self.limit;
            let end = match (request, response) {
                (Some(request), Some(response)) if full || request.request_status() == UrlrequestStatus::SUCCESS => Ok((
                    CefString::from(&response.url()).to_string(),
                    CefString::from(&response.mime_type()).to_string(),
                    response.status(),
                )),
                (request, _) => {
                    Err(format!("The site didn't answer ({}).", request.map_or(0, |r| r.request_error().get_raw())))
                }
            };
            let _ = self.done.send(end); // Nobody may be waiting any more.
            drop(self.kept.lock().unwrap().take());
        }
    }
}
