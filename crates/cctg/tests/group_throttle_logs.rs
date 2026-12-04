//! Group pacing episodes: isolated process for a single tracing subscriber.
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cctg::hub::api::ApiError;
use cctg::hub::chat::{Chat, GroupChat, PrivateChat};
use cctg::hub::scheduler::{Delivery, GroupRate, Limits, Op, Outcome, Scheduler, Transport};

#[derive(Default, Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);
impl io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Fake(AtomicBool);
impl Transport for Fake {
    async fn execute(&self, _: &Op) -> Delivery {
        if self.0.swap(false, Ordering::Relaxed) {
            return Err(ApiError::RetryAfter(Duration::from_secs(1724)));
        }
        Ok(Outcome::Done)
    }
}
const GROUP: Chat = Chat::Group(GroupChat::of(-1001));
fn send(chat: Chat) -> Op {
    Op::Send {
        origin: None,
        chat,
        thread_id: Some(19),
        text: "private-payload".into(),
        html: None,
        rich: None,
        reply_markup: None,
        permission: false,
        reply_to: None,
        notify: false,
    }
}
async fn drain(limits: Limits, flood: bool, ops: Vec<Op>) {
    let (scheduler, queue) = Scheduler::new(Arc::new(Fake(AtomicBool::new(flood))), limits);
    let mut replies = Vec::new();
    for op in ops {
        replies.push(queue.submit(op).await);
    }
    drop(queue);
    scheduler.run().await;
    for reply in replies {
        reply.await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn only_group_waits_start_an_episode_and_drain_rearms_it() {
    let capture = Capture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .init();
    let lines = || String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    const EVENT: &str = "telegram group budget delaying requests";

    let limits = Limits::for_group(GroupRate::new(12).unwrap());
    // The class or the debounce alone blocks the second write until after
    // the group is ready. A 429 pause and an idle queue are not episodes.
    let mut class = limits;
    class.messages.min_gap = Duration::from_secs(10);
    drain(class, false, vec![send(GROUP); 2]).await;
    let mut quiet = limits;
    quiet.debounce = Duration::from_secs(10);
    quiet.debounce_max = quiet.debounce;
    drain(
        quiet,
        false,
        vec![
            send(GROUP),
            Op::Stream {
                origin: None,
                chat: GROUP,
                thread_id: 2,
                text: "line".into(),
                html: None,
                rich: None,
                merge: true,
                restart: false,
                notify: false,
                into: None,
            },
        ],
    )
    .await;
    drain(limits, true, vec![send(GROUP)]).await;
    drain(limits, false, vec![]).await;
    drain(
        Limits::private(),
        false,
        vec![send(Chat::Private(PrivateChat::of_user(1))); 20],
    )
    .await;
    assert!(!lines().contains(EVENT), "{}", lines());

    let (scheduler, queue) = Scheduler::new(Arc::new(Fake(AtomicBool::new(false))), limits);
    let worker = tokio::spawn(scheduler.run());
    for episode in 1..=2 {
        let mut replies = Vec::new();
        for _ in 0..5 {
            replies.push(queue.submit(send(GROUP)).await);
        }
        for reply in replies {
            reply.await.unwrap().unwrap();
        }
        assert_eq!(lines().matches(EVENT).count(), episode);
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    drop(queue);
    worker.await.unwrap();
    for line in lines().lines().filter(|l| l.contains(EVENT)) {
        for field in ["INFO", "limit_per_min=12", "refill_per_min=15", "wait_ms="] {
            assert!(line.contains(field), "{line}");
        }
        for secret in ["private-payload", "-1001", "thread", "chat_id"] {
            assert!(!line.contains(secret), "{line}");
        }
    }
}
