//! The client side of the cctg frontend link (TASK-103): state, no IO.
//! Time and randomness come in as arguments; the link and the saved
//! credentials sit behind [`Transport`] and [`Store`]. Builds for
//! wasm32-unknown-unknown.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod attachments;
mod client;
mod delivery;
mod feeds;
mod fleet;
mod join;
mod link;
mod tree;
mod unread;

pub use attachments::{
    AttachmentFailureKind, AttachmentOutcome, AttachmentProgress, AttachmentView,
};
pub use unread::{ReadWindow, Unread};

pub use cctg_front::{fleet as protocol_fleet, item, proto};
pub use client::{
    Client, ClientConfig, Command, Echo, EchoState, LinkFailure, OpKind, OpState, OpView, Phase,
    Status,
};
pub use feeds::{Feed, FeedKey, Feeds, Preview, ProjectedRows};
pub use fleet::Fleet;
pub use join::{
    JoinError, JoinLink, LinkError, Saved, Target, TcpTarget, check_ws, host_of, is_loopback_addr,
    parse_link,
};
pub use link::{Down, Endpoint, LinkEvent, Store, Transport};
pub use transcript::{ChildBody, Detail, Row, RowId, child_body};
pub use tree::{Folder, Host, SlotNode};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests;
