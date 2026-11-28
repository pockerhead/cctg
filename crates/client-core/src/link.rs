use crate::{JoinError, Saved};

pub enum Endpoint<'a> {
    Tcp {
        agent: &'a str,
        pin: Option<&'a str>,
    },
    Ws {
        url: &'a str,
    },
}

pub trait Transport {
    /// The driver answers with `LinkEvent::Up` or `LinkEvent::Down`.
    fn open(&mut self, to: Endpoint<'_>);
    /// One frame, no newline; TCP appends it.
    fn send(&mut self, frame: Vec<u8>);
    /// No event of the closed link arrives afterwards.
    fn close(&mut self);
    /// TCP only: POST /v1/join, answered with `LinkEvent::Redeemed`.
    fn redeem(&mut self, hook: &str, pin: Option<&str>, code: &str, name: &str);
}

pub trait Store {
    fn load(&self) -> Option<Saved>;
    fn save(&mut self, saved: &Saved) -> bool;
    fn forget(&mut self);
}

impl<T: Transport + ?Sized> Transport for Box<T> {
    fn open(&mut self, to: Endpoint<'_>) {
        (**self).open(to);
    }
    fn send(&mut self, frame: Vec<u8>) {
        (**self).send(frame);
    }
    fn close(&mut self) {
        (**self).close();
    }
    fn redeem(&mut self, hook: &str, pin: Option<&str>, code: &str, name: &str) {
        (**self).redeem(hook, pin, code, name);
    }
}

impl<S: Store + ?Sized> Store for Box<S> {
    fn load(&self) -> Option<Saved> {
        (**self).load()
    }
    fn save(&mut self, saved: &Saved) -> bool {
        (**self).save(saved)
    }
    fn forget(&mut self) {
        (**self).forget();
    }
}

pub enum LinkEvent {
    Up,
    Frame(Vec<u8>),
    Down { why: Down },
    Redeemed(Result<Vec<u8>, JoinError>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Down {
    Refused,
    Timeout,
    Closed,
    TooLong,
    PinMismatch,
    PlainRefused,
    Io,
}
