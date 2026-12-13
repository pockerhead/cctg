mod limits;

use super::pool::{Admission, SHARED_BYTES};
use super::*;
use crate::hub::chat::{Chat, GroupChat, PrivateChat};
use crate::hub::testdir::TempDir;
use std::time::Duration;

fn owner() -> Binding {
    Binding::new(SlotId(3), "session-a", 4, None)
}

fn dm() -> Target {
    Target {
        place: Place::topic(Chat::Private(PrivateChat::of_user(7)), 5),
        generation: 9,
        parts: 2,
        rich: false,
        reply_to: Some(11),
    }
}

fn forum() -> Target {
    Target {
        place: Place::topic(Chat::Group(GroupChat::of(-2)), 5),
        parts: 1,
        rich: true,
        reply_to: None,
        ..dm()
    }
}

fn stop() -> Key {
    Key::stop(&EventId::new())
}

fn open(dir: &TempDir) -> Store {
    Store::open(dir.path(), BotKey(1)).unwrap()
}

fn request(pool: &Pool, key: Key, binding: Binding, bytes: usize) -> Result<Admission, Error> {
    pool.begin(key, binding, bytes, Instant::now() + Duration::from_secs(5))
}

fn first(pool: &Pool, key: Key, binding: Binding, bytes: usize) -> Permit {
    let Admission::First(permit) = request(pool, key, binding, bytes).unwrap() else {
        panic!("expected a new reservation");
    };
    permit
}

fn submit(store: &mut Store, key: Key, text: &str, targets: &[Target]) -> Result<Ack, Error> {
    let permit = first(&store.pool(), key, owner(), text.len());
    store.admit(
        permit,
        owner(),
        text.to_owned(),
        Retention::Reviewed,
        targets,
    )
}

#[test]
fn equal_text_is_not_dedup_and_disk_backlog_does_not_consume_body_leases() {
    let dir = TempDir::new("answer-order");
    let mut store = open(&dir);
    let a = stop();
    let b = Key::reply();
    let binding = Binding::new(SlotId(3), "session-a", 4, Some(1));
    let pool = store.pool();
    assert!(matches!(
        request(&pool, b, binding, crate::channel::MAX_REPLY + 1),
        Err(Error::Invalid)
    ));
    submit(&mut store, a, "repeat", &[dm()]).unwrap();
    let permit = first(&pool, b, binding, 6);
    store
        .admit(
            permit,
            binding,
            "repeat".into(),
            Retention::Reviewed,
            &[forum()],
        )
        .unwrap();
    assert_eq!(pool.usage(), (0, 0));
    drop(store);
    let mut store = open(&dir);
    assert_eq!(store.pending().map(|p| p.key).collect::<Vec<_>>(), [a, b]);
    let pool = store.pool();
    assert_eq!(pool.usage(), (0, 0));
    let wrong = Binding { run: 5, ..binding };
    let permit = first(&pool, b, wrong, 6);
    assert_eq!(
        store.admit(permit, wrong, "repeat".into(), Retention::Reviewed, &[dm()]),
        Err(Error::Stale)
    );
    let held = pool
        .charge(Lane::Interactive(dm().place.chat), SHARED_BYTES - 1024)
        .unwrap();
    assert!(matches!(store.start(b, forum()), Err(Error::Full)));
    assert_eq!(
        store.pending().last().unwrap().copies[0].state,
        State::Ready
    );
    assert!(matches!(
        request(&pool, stop(), owner(), 6),
        Err(Error::Full)
    ));
    drop(held);
    let send = store.start(b, forum()).unwrap();
    assert_eq!(send.text(), "repeat");
    store.finish(send.part, Outcome::Confirmed).unwrap();
    drop(send);
    assert_eq!(pool.usage(), (0, 0));
    assert_eq!(store.pending().count(), 1);
}

#[test]
fn one_body_with_independent_ordered_prefixes_and_no_replay_after_restart() {
    let dir = TempDir::new("answer-prefix");
    let mut store = open(&dir);
    let key = stop();
    let text = "первая строка\nвторая строка";
    assert_eq!(
        submit(&mut store, key, text, &[dm(), forum()]),
        Ok(Ack::Stored)
    );
    let held = store.start(key, dm()).unwrap();
    assert_eq!(held.text(), text);
    assert_eq!(held.part.index, 0);
    assert!(matches!(store.start(key, dm()), Err(Error::Stale)));
    let other = store.start(key, forum()).unwrap();
    assert_eq!(other.text(), text);
    assert_eq!(other.text().as_ptr(), held.text().as_ptr());
    store.finish(other.part, Outcome::Confirmed).unwrap();
    store.finish(held.part, Outcome::NotSent).unwrap();
    let retry = store.start(key, dm()).unwrap();
    assert_ne!(retry.part, held.part);
    assert_eq!(
        store.finish(held.part, Outcome::Confirmed),
        Err(Error::Stale)
    );
    store.finish(retry.part, Outcome::Confirmed).unwrap();
    drop((store, other, held, retry));
    let mut store = open(&dir);
    assert_eq!(submit(&mut store, key, text, &[dm()]), Ok(Ack::Duplicate));
    assert!(matches!(store.start(key, forum()), Err(Error::Stale)));
    let last = store.start(key, dm()).unwrap();
    assert_eq!(last.part.index, 1);
    assert_eq!(last.text(), text);
    store.finish(last.part, Outcome::Confirmed).unwrap();
    assert_eq!(store.pending().count(), 0);
    assert!(!on_disk(&dir, text));
    drop(store);
    let mut store = open(&dir);
    assert_eq!(submit(&mut store, key, text, &[dm()]), Ok(Ack::Duplicate));
    assert_eq!(store.pending().count(), 0);
}

fn on_disk(dir: &TempDir, needle: &str) -> bool {
    std::fs::read_dir(dir.path().join("answers"))
        .unwrap()
        .any(|entry| {
            let path = entry.unwrap().path();
            path.extension().is_some_and(|ext| ext == "answer")
                && std::fs::read(path)
                    .unwrap()
                    .windows(needle.len())
                    .any(|w| w == needle.as_bytes())
        })
}

#[test]
fn crash_and_ambiguous_result_hold_only_the_affected_place() {
    for explicit in [false, true] {
        let dir = TempDir::new("answer-unknown");
        let mut store = open(&dir);
        let key = stop();
        submit(&mut store, key, "pending text", &[dm(), forum()]).unwrap();
        let sent = store.start(key, dm()).unwrap();
        if explicit {
            store.finish(sent.part, Outcome::Unknown).unwrap();
        }
        drop(store);
        for _ in 0..2 {
            let mut store = open(&dir);
            let pending = store.pending().next().unwrap();
            assert_eq!(pending.key, key);
            assert_eq!(pending.binding, owner());
            assert_eq!(pending.copies[0].state, State::Unknown);
            assert_eq!(pending.copies[1].state, State::Ready);
            assert!(matches!(store.start(key, dm()), Err(Error::Stale)));
            assert_eq!(store.cancel(key, dm()), Err(Error::Stale));
            assert_eq!(store.finish(sent.part, Outcome::NotSent), Err(Error::Stale));
        }
        let mut store = open(&dir);
        let copy = store.start(key, forum()).unwrap();
        store.finish(copy.part, Outcome::Confirmed).unwrap();
        assert!(on_disk(&dir, "pending text"));
        assert_eq!(store.pending().count(), 1);
    }
}

#[test]
fn frozen_destinations_and_generations_cannot_be_extended_or_retargeted() {
    let dir = TempDir::new("answer-routes");
    let mut store = open(&dir);
    let key = stop();
    for invalid in [vec![], vec![dm(), dm()], vec![Target { parts: 0, ..dm() }]] {
        assert_eq!(
            submit(&mut store, key, "answer", &invalid),
            Err(Error::Invalid)
        );
    }
    submit(&mut store, key, "answer", &[dm()]).unwrap();
    assert_eq!(
        submit(&mut store, key, "answer", &[forum()]),
        Ok(Ack::Duplicate)
    );
    for wrong in [
        forum(),
        Target {
            generation: 10,
            ..dm()
        },
        Target {
            reply_to: None,
            ..dm()
        },
    ] {
        assert!(matches!(store.start(key, wrong), Err(Error::Stale)));
        assert_eq!(store.cancel(key, wrong), Err(Error::Stale));
    }
    store.cancel(key, dm()).unwrap();
    assert_eq!(store.pending().count(), 0);
    assert!(!on_disk(&dir, "answer"));
}

#[tokio::test(start_paused = true)]
async fn bounded_joiners_share_commit_failure_and_retry_without_spending_an_id() {
    let dir = TempDir::new("answer-join");
    let mut store = open(&dir);
    let key = stop();
    let pool = store.pool();
    let permit = first(&pool, key, owner(), 6);
    let Admission::Following(wait) = request(&pool, key, owner(), 6).unwrap() else {
        panic!()
    };
    assert_eq!(
        store.admit(permit, owner(), "answer".into(), Retention::Reviewed, &[]),
        Err(Error::Invalid)
    );
    assert_eq!(wait.result().await, Err(Error::Invalid));
    let permit = first(&pool, key, owner(), 6);
    let Admission::Following(wait) = request(&pool, key, owner(), 6).unwrap() else {
        panic!()
    };
    assert_eq!(pool.usage().0, 2);
    assert_eq!(
        store.admit(
            permit,
            owner(),
            "answer".into(),
            Retention::Reviewed,
            &[forum()]
        ),
        Ok(Ack::Stored)
    );
    assert_eq!(wait.result().await, Ok(Ack::Duplicate));
    assert_eq!(store.pending().count(), 1);
    assert_eq!(pool.usage(), (0, 0));
    tokio::time::advance(Duration::from_secs(90_000)).await;
    assert_eq!(store.start(key, forum()).unwrap().text(), "answer");
}

#[tokio::test(start_paused = true)]
async fn one_shot_reply_is_bound_to_connection_run_session_size_and_expiry() {
    let dir = TempDir::new("answer-reply");
    let mut store = open(&dir);
    let pool = store.pool();
    let reply = Binding::new(SlotId(3), "session-a", 4, Some(1));
    let key = Key::reply();
    let permit = first(&pool, key, reply, 5);
    drop(permit);
    assert_eq!(pool.usage(), (0, 0));
    for wrong in [
        Binding {
            conn: Some(2),
            ..reply
        },
        Binding { run: 5, ..reply },
        Binding::new(SlotId(3), "session-b", 4, Some(1)),
    ] {
        let permit = first(&pool, key, reply, 5);
        assert_eq!(
            store.admit(permit, wrong, "hello".into(), Retention::Memory, &[forum()]),
            Err(Error::Stale)
        );
    }
    let permit = first(&pool, key, reply, 4);
    assert_eq!(
        store.admit(permit, reply, "hello".into(), Retention::Memory, &[forum()]),
        Err(Error::Invalid)
    );
    let permit = first(&pool, key, reply, 5);
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(
        store.admit(permit, reply, "hello".into(), Retention::Memory, &[forum()]),
        Err(Error::Stale)
    );
    assert_eq!(pool.usage(), (0, 0));
    let permit = first(&pool, key, reply, 5);
    store
        .admit(permit, reply, "hello".into(), Retention::Memory, &[forum()])
        .unwrap();
    let send = store.start(key, forum()).unwrap();
    assert_eq!(send.text(), "hello");
    assert!(!on_disk(&dir, "hello"));
    store.finish(send.part, Outcome::Confirmed).unwrap();
    assert!(pool.usage().1 >= 5);
    drop(send);
    assert_eq!(pool.usage(), (0, 0));
}
