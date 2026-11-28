//! In-memory drivers for unit tests and headless client tests.

use std::{cell::RefCell, rc::Rc};

use crate::{Endpoint, Saved, Store, Transport};

pub enum Sent {
    Tcp { agent: String, pin: Option<String> },
    Ws { url: String },
    Frame(Vec<u8>),
    Close,
    Redeem { hook: String, pin: Option<String> },
}

#[derive(Clone, Default)]
pub struct FakeTransport(Rc<RefCell<Vec<Sent>>>);

impl FakeTransport {
    pub fn drain(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

impl Transport for FakeTransport {
    fn open(&mut self, to: Endpoint<'_>) {
        self.0.borrow_mut().push(match to {
            Endpoint::Tcp { agent, pin } => Sent::Tcp {
                agent: agent.into(),
                pin: pin.map(str::to_owned),
            },
            Endpoint::Ws { url } => Sent::Ws { url: url.into() },
        });
    }
    fn send(&mut self, frame: Vec<u8>) {
        self.0.borrow_mut().push(Sent::Frame(frame));
    }
    fn close(&mut self) {
        self.0.borrow_mut().push(Sent::Close);
    }
    fn redeem(&mut self, hook: &str, pin: Option<&str>, _code: &str, _name: &str) {
        self.0.borrow_mut().push(Sent::Redeem {
            hook: hook.into(),
            pin: pin.map(str::to_owned),
        });
    }
}

#[derive(Clone, Default)]
pub struct MemStore {
    saved: Rc<RefCell<Option<Saved>>>,
    pub refuse_save: bool,
}

impl MemStore {
    pub fn with_saved(saved: Saved) -> Self {
        Self {
            saved: Rc::new(RefCell::new(Some(saved))),
            refuse_save: false,
        }
    }
}

impl Store for MemStore {
    fn load(&self) -> Option<Saved> {
        self.saved.borrow().clone()
    }
    fn save(&mut self, saved: &Saved) -> bool {
        if self.refuse_save {
            return false;
        }
        self.saved.replace(Some(saved.clone()));
        true
    }
    fn forget(&mut self) {
        self.saved.replace(None);
    }
}
