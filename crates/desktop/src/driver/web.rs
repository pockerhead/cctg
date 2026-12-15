use super::{AppHandle, Down, Endpoint, LinkEvent, Saved, State, Store, Transport};
use cctg_client_core::{Target, check_ws, proto::MAX_DOWN};
use rune::prefs::Prefs;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{Event, MessageEvent, Storage, WebSocket};

struct Socket {
    ws: WebSocket,
    current: Arc<AtomicBool>,
    ended: Rc<Cell<bool>>,
    _open: Closure<dyn FnMut(Event)>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _error: Closure<dyn FnMut(Event)>,
    _close: Closure<dyn FnMut(Event)>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.current.store(false, Ordering::Relaxed);
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onerror(None);
        self.ws.set_onclose(None);
        let _ = self.ws.close();
    }
}

pub struct WsTransport {
    handle: AppHandle<State>,
    socket: Option<Socket>,
}

impl WsTransport {
    pub fn new(handle: AppHandle<State>) -> Self {
        Self {
            handle,
            socket: None,
        }
    }
}

impl Transport for WsTransport {
    fn open(&mut self, to: Endpoint<'_>) {
        self.close();
        let Endpoint::Ws { url } = to else { return };
        let socket = check_ws(url).ok().and_then(|()| WebSocket::new(url).ok());
        let Some(ws) = socket else {
            super::deliver(&self.handle, LinkEvent::Down { why: Down::Io });
            return;
        };
        let handle = self.handle.clone();
        let current = Arc::new(AtomicBool::new(true));
        let gate = current.clone();
        let emit = move |event| {
            let gate = gate.clone();
            handle.update(move |s, tx| {
                if gate.load(Ordering::Relaxed) {
                    s.on_link(event, tx);
                }
            });
        };
        let ended = Rc::new(Cell::new(false));
        let finish = {
            let emit = emit.clone();
            let ws = ws.clone();
            let ended = ended.clone();
            move |why| {
                if !ended.replace(true) {
                    let _ = ws.close();
                    emit(LinkEvent::Down { why });
                }
            }
        };
        let open: Closure<dyn FnMut(Event)> = Closure::new({
            let emit = emit.clone();
            let ended = ended.clone();
            move |_| {
                if !ended.get() {
                    emit(LinkEvent::Up);
                }
            }
        });
        let message = Closure::<dyn FnMut(MessageEvent)>::new({
            let ended = ended.clone();
            let finish = finish.clone();
            move |ev: MessageEvent| {
                if ended.get() {
                    return;
                }
                let Some(text) = ev.data().as_string() else {
                    finish(Down::Io);
                    return;
                };
                if text.len() > MAX_DOWN {
                    finish(Down::TooLong);
                } else {
                    emit(LinkEvent::Frame(text.into_bytes()));
                }
            }
        });
        let error: Closure<dyn FnMut(Event)> = Closure::new({
            let finish = finish.clone();
            move |_| finish(Down::Io)
        });
        let close: Closure<dyn FnMut(Event)> = Closure::new(move |_| finish(Down::Closed));
        ws.set_onopen(Some(open.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(message.as_ref().unchecked_ref()));
        ws.set_onerror(Some(error.as_ref().unchecked_ref()));
        ws.set_onclose(Some(close.as_ref().unchecked_ref()));
        self.socket = Some(Socket {
            ws,
            current,
            ended,
            _open: open,
            _message: message,
            _error: error,
            _close: close,
        });
    }

    fn send(&mut self, frame: Vec<u8>) {
        if let Some(socket) = &self.socket
            && !socket.ended.get()
            && !std::str::from_utf8(&frame)
                .is_ok_and(|frame| socket.ws.send_with_str(frame).is_ok())
        {
            self.close();
            super::deliver(&self.handle, LinkEvent::Down { why: Down::Io });
        }
    }

    fn close(&mut self) {
        self.socket = None;
    }
    fn redeem(&mut self, _: &str, _: Option<&str>, _: &str, _: &str) {}
}

const STORAGE_KEY: &str = "cctg-client";

struct WebStore;
fn storage() -> Option<Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

impl Store for WebStore {
    fn load(&self) -> Option<Saved> {
        let text = storage()?.get_item(STORAGE_KEY).ok()??;
        let saved: Saved = serde_json::from_str(&text).ok()?;
        matches!(&saved.target, Target::Ws { url } if check_ws(url).is_ok()).then_some(saved)
    }

    fn save(&mut self, saved: &Saved) -> bool {
        storage().is_some_and(|storage| {
            serde_json::to_string(saved)
                .is_ok_and(|text| storage.set_item(STORAGE_KEY, &text).is_ok())
        })
    }

    fn forget(&mut self) {
        if let Some(storage) = storage() {
            let _ = storage.remove_item(STORAGE_KEY);
        }
    }
}

pub fn store() -> Box<dyn Store> {
    Box::new(WebStore)
}
pub fn prefs() -> Prefs {
    Prefs::memory()
}
pub fn default_name() -> String {
    "Браузер".into()
}
pub fn page_ws() -> Option<String> {
    let location = web_sys::window()?.location();
    (location.protocol().ok()? == "https:")
        .then(|| format!("wss://{}/v1/front", location.host().unwrap_or_default()))
}

thread_local! {
    /// Temporary object URLs whose Blob data is still held: one at a time,
    /// revoked on a timer and cleared on a root change or page hide.
    static PENDING_URLS: std::cell::RefCell<Vec<(i32, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static PAGEHIDE: std::cell::RefCell<Option<Closure<dyn FnMut(Event)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Revokes every pending download URL and cancels its timer.
pub(super) fn clear_downloads() {
    let pending = PENDING_URLS.with(|pending| std::mem::take(&mut *pending.borrow_mut()));
    if let Some(window) = web_sys::window() {
        for (id, url) in pending {
            let _ = window.clear_timeout_with_handle(id);
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    } else {
        for (_, url) in pending {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    }
}

fn ensure_pagehide() {
    PAGEHIDE.with(|guard| {
        if guard.borrow().is_some() {
            return;
        }
        let Some(window) = web_sys::window() else {
            return;
        };
        let handler = Closure::<dyn FnMut(Event)>::new(|_| clear_downloads());
        if window
            .add_event_listener_with_callback("pagehide", handler.as_ref().unchecked_ref())
            .is_ok()
        {
            *guard.borrow_mut() = Some(handler);
        }
    });
}

/// Hands bytes to the browser as a temporary Blob download (TASK-128):
/// no navigation, no markup execution, node removed at once and the URL
/// revoked after a short delay, on a root change or page hide; the
/// download count is local and never claims "saved".
pub(super) fn download_attachment(name: &str, bytes: &[u8]) -> Result<(), ()> {
    use wasm_bindgen::closure::Closure;
    ensure_pagehide();
    clear_downloads();
    let window = web_sys::window().ok_or(())?;
    let document = window.document().ok_or(())?;
    let array = js_sys::Uint8Array::from(bytes);
    let parts = js_sys::Array::new();
    parts.push(&array);
    let options = web_sys::BlobPropertyBag::new();
    options.set_type("application/octet-stream");
    let blob =
        web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options).map_err(|_| ())?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|_| ())?;
    let anchor = document
        .create_element("a")
        .map_err(|_| ())?
        .dyn_into::<web_sys::HtmlAnchorElement>()
        .map_err(|_| ())?;
    anchor.set_href(&url);
    anchor.set_download(name);
    if let Some(body) = document.body() {
        let _ = body.append_child(&anchor);
    }
    anchor.click();
    if let Some(parent) = anchor.parent_node() {
        let _ = parent.remove_child(&anchor);
    }
    let pending_url = url.clone();
    let callback: js_sys::Function = Closure::once_into_js(move || {
        PENDING_URLS.with(|pending| {
            let mut pending = pending.borrow_mut();
            if let Some(at) = pending.iter().position(|(_, old)| old == &pending_url) {
                pending.remove(at);
            }
        });
        let _ = web_sys::Url::revoke_object_url(&pending_url);
    })
    .unchecked_into();
    match window.set_timeout_with_callback_and_timeout_and_arguments_0(&callback, 2_000) {
        Ok(timeout) => PENDING_URLS.with(|pending| pending.borrow_mut().push((timeout, url))),
        Err(_) => {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    }
    Ok(())
}
