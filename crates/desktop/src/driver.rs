use crate::state::State;
#[cfg(not(target_arch = "wasm32"))]
use cctg_client_core::JoinError;
use cctg_client_core::{Down, Endpoint, LinkEvent, Saved, Store, Transport};
use rune::AppHandle;

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(not(target_arch = "wasm32"))]
pub use native::*;
#[cfg(target_arch = "wasm32")]
pub use web::*;

#[cfg(target_arch = "wasm32")]
pub fn download_attachment(name: &str, bytes: &[u8]) -> Result<(), ()> {
    web::download_attachment(name, bytes)
}

#[cfg(target_arch = "wasm32")]
pub fn clear_downloads() {
    web::clear_downloads();
}

pub fn deliver(handle: &AppHandle<State>, event: LinkEvent) {
    handle.update(move |s, tx| s.on_link(event, tx));
}

// Thread creation can fail. Keep the UI reachable and let the core report the error.
#[cfg(not(target_arch = "wasm32"))]
struct Unavailable(AppHandle<State>);
#[cfg(not(target_arch = "wasm32"))]
impl Transport for Unavailable {
    fn open(&mut self, _: Endpoint<'_>) {
        deliver(&self.0, LinkEvent::Down { why: Down::Io });
    }
    fn send(&mut self, _: Vec<u8>) {}
    fn close(&mut self) {}
    fn redeem(&mut self, _: &str, _: Option<&str>, _: &str, _: &str) {
        deliver(&self.0, LinkEvent::Redeemed(Err(JoinError::Io)));
    }
}

pub fn transport(handle: AppHandle<State>) -> Box<dyn Transport> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let update = handle.clone();
        match cctg_client_net::NetTransport::new(move |event| deliver(&update, event)) {
            Ok(net) => Box::new(net),
            Err(_) => Box::new(Unavailable(handle)),
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        Box::new(WsTransport::new(handle))
    }
}
