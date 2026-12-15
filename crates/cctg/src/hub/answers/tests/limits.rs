use super::*;

#[test]
fn stall_recovered_volatile_metadata_yields_to_fresh_delivery_without_replay() {
    let dir = TempDir::new("stall-journal");
    let mut store = open(&dir);
    let lost = stop();
    let unknown = stop();
    for key in [lost, unknown] {
        submit(&mut store, key, "token=opaque", &[dm()]).unwrap();
    }
    let sent = store.start(unknown, dm()).unwrap();
    drop((sent, store));
    let mut store = open(&dir);
    assert_eq!(store.pending().count(), 2);
    store.limit = store.used;
    for _ in 0..2 {
        let fresh = stop();
        submit(&mut store, fresh, "current", &[forum()]).unwrap();
        let send = store.start(fresh, forum()).unwrap();
        store.finish(send.part, Outcome::Confirmed).unwrap();
    }
    drop(store);
    let mut store = open(&dir);
    for key in [lost, unknown] {
        assert_eq!(
            submit(&mut store, key, "token=opaque", &[dm()]),
            Ok(Ack::Duplicate)
        );
        assert!(store.start(key, dm()).is_err());
    }
    assert!(!on_disk(&dir, "token=opaque"));
}

#[test]
fn volatile_pressure_leaves_staging_room_and_rejected_id_can_retry() {
    let dir = TempDir::new("answer-staging");
    let mut store = open(&dir);
    let pool = store.pool();
    let first_key = stop();
    let retry = stop();
    let volatile = |store: &mut Store, key| {
        let permit = first(&pool, key, owner(), MAX_HOOK_BODY);
        let mut text = String::with_capacity(MAX_HOOK_BODY);
        text.push_str("unclassified");
        store.admit(permit, owner(), text, Retention::Memory, &[dm()])
    };
    assert_eq!(volatile(&mut store, first_key), Ok(Ack::Stored));
    assert_eq!(volatile(&mut store, retry), Err(Error::Full));
    assert!(!store.contains(retry));
    let healthy = stop();
    let permit = first(&pool, healthy, owner(), MAX_HOOK_BODY);
    assert_eq!(
        store.admit(
            permit,
            owner(),
            "cleared".into(),
            Retention::Reviewed,
            &[forum()]
        ),
        Ok(Ack::Stored)
    );
    let send = store.start(healthy, forum()).unwrap();
    store.finish(send.part, Outcome::Confirmed).unwrap();
    drop(send);
    store.cancel(first_key, dm()).unwrap();
    assert_eq!(pool.usage(), (0, 0));
    assert_eq!(volatile(&mut store, retry), Ok(Ack::Stored));
    drop(store);
    let mut store = open(&dir);
    assert_eq!(
        store.pending().next().unwrap().copies[0].state,
        State::Missing
    );
    assert!(matches!(store.start(retry, dm()), Err(Error::Stale)));
}

#[tokio::test]
async fn cancelled_permit_releases_all_joiners_and_foreign_pool_is_refused() {
    let pool = Pool::default();
    let key = stop();
    let permit = first(&pool, key, owner(), 6);
    let mut followers = Vec::new();
    for _ in 0..8 {
        let Admission::Following(wait) = request(&pool, key, owner(), 6).unwrap() else {
            panic!()
        };
        followers.push(wait);
    }
    assert!(matches!(request(&pool, key, owner(), 6), Err(Error::Full)));
    assert!(matches!(request(&pool, key, owner(), 5), Err(Error::Stale)));
    drop(permit);
    for wait in followers {
        assert_eq!(wait.result().await, Err(Error::Stale));
    }
    assert_eq!(pool.usage(), (0, 0));
    let dir = TempDir::new("answer-foreign");
    let mut store = open(&dir);
    let permit = first(&pool, key, owner(), 6);
    assert_eq!(
        store.admit(permit, owner(), "answer".into(), Retention::Memory, &[dm()]),
        Err(Error::Stale)
    );
    assert_eq!(pool.usage(), (0, 0));
}

#[test]
fn fixed_metadata_and_serialization_fit_outside_shared_pool() {
    // Upper bounds: preallocated index, boxed slices, completed ids,
    // recovery paths and three working headers plus allocation slack.
    let index = MAX_RECORDS * (size_of::<Entry>() + 64)
        + MAX_COPIES * size_of::<CopyState>()
        + (DEDUP_MAX + 1) * size_of::<(u64, Key)>()
        + (MAX_RECORDS + DEDUP_MAX + 1).next_power_of_two() * size_of::<u64>()
        + 6 * HEADER;
    assert!(index <= 1 << 20);
    assert_eq!(
        SHARED_BYTES + MAX_HOOK_BODY + (1 << 20) + (2 << 20),
        8 << 20
    );
    assert_eq!(
        RECORD_LIMIT + HEADER + MAX_HOOK_BODY + (DEDUP_MAX + 1) * 256,
        64 << 20
    );
    println!("bounded index + working metadata: {index} bytes");
}

#[test]
fn failed_confirmation_write_never_replays_even_after_restart() {
    let dir = TempDir::new("answer-failed-confirm");
    let mut store = open(&dir);
    let key = stop();
    submit(&mut store, key, "not known", &[forum()]).unwrap();
    let send = store.start(key, forum()).unwrap();
    let blocked = dir.path().join("answers").join("writing");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(
        store.finish(send.part, Outcome::Confirmed),
        Err(Error::Storage)
    );
    assert!(matches!(store.start(key, forum()), Err(Error::Stale)));
    drop(store);
    std::fs::remove_dir(&blocked).unwrap();
    std::fs::File::create_new(&blocked).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut store = open(&dir);
    assert!(!blocked.exists());
    assert_eq!(
        store.pending().next().unwrap().copies[0].state,
        State::Unknown
    );
    assert!(matches!(store.start(key, forum()), Err(Error::Stale)));
}

#[test]
fn shared_high_water_includes_waiters_other_chats_and_reserved_lanes() {
    let pool = Pool::default();
    let mut held = Vec::new();
    let mut count = 0;
    while let Ok(lease) = pool.charge(Lane::Background(dm().place.chat), 1) {
        held.push(lease);
        count += 1;
    }
    assert!(count > 0);
    held.push(
        pool.charge(Lane::Background(forum().place.chat), 1)
            .unwrap(),
    );
    while let Ok(lease) = pool.charge(Lane::Background(forum().place.chat), 1) {
        held.push(lease);
    }
    let permit = first(&pool, stop(), owner(), 6);
    let send = pool
        .charge(Lane::Delivery(forum().place.chat), MAX_HOOK_BODY)
        .unwrap();
    let prompt = pool
        .charge(Lane::Interactive(dm().place.chat), 4096)
        .unwrap();
    while let Ok(lease) = pool.charge(Lane::Interactive(forum().place.chat), 1) {
        held.push(lease);
    }
    assert!(pool.usage().0 <= MAX_QUEUED_MESSAGES);
    assert!(pool.usage().1 <= SHARED_BYTES);
    drop((held, permit, send, prompt));
    assert_eq!(pool.usage(), (0, 0));
    assert!(
        pool.charge(Lane::Background(dm().place.chat), usize::MAX)
            .is_err()
    );
    let mut bodies = Vec::new();
    while let Ok(lease) = pool.charge(Lane::Background(dm().place.chat), 64 << 10) {
        bodies.push(lease);
    }
    assert!(!bodies.is_empty());
    assert!(
        pool.charge(Lane::Background(forum().place.chat), 64 << 10)
            .is_ok()
    );
    assert!(pool.usage().1 <= SHARED_BYTES);
    drop(bodies);
    assert_eq!(pool.usage(), (0, 0));
}

#[test]
fn disk_limit_counts_routes_and_rewrite_space_and_never_evicts_accepted() {
    let dir = TempDir::new("answer-full");
    let mut store = open(&dir);
    let a = stop();
    let b = stop();
    submit(&mut store, a, "first answer", &[forum()]).unwrap();
    store.limit = store.used;
    assert_eq!(
        submit(&mut store, b, "next answer", &[forum()]),
        Err(Error::Full)
    );
    assert_eq!(store.pending().count(), 1);
    let send = store.start(a, forum()).unwrap();
    assert_eq!(send.text(), "first answer");
    store.finish(send.part, Outcome::Confirmed).unwrap();
    assert_eq!(
        submit(&mut store, b, "next answer", &[forum()]),
        Ok(Ack::Stored)
    );
    drop(store);
    let mut store = open(&dir);
    assert_eq!(store.start(b, forum()).unwrap().text(), "next answer");
}

#[test]
fn opaque_or_sensitive_text_never_enters_the_journal_even_if_misclassified() {
    for value in [
        "https://example.invalid/path",
        "TOKEN=example",
        "cctgd_example",
        "123:example",
        "secret phrase",
        "test\0test",
    ] {
        let dir = TempDir::new("answer-safe");
        let key = stop();
        let mut store = open(&dir);
        submit(&mut store, key, value, &[forum()]).unwrap();
        assert!(!on_disk(&dir, value));
        let send = store.start(key, forum()).unwrap();
        assert_eq!(send.text(), value);
        assert!(!on_disk(&dir, value));
        drop((send, store));
        let mut store = open(&dir);
        assert_eq!(
            store.pending().next().unwrap().copies[0].state,
            State::Unknown
        );
        assert!(store.start(key, forum()).is_err());
    }
}

#[test]
fn corrupted_or_foreign_state_and_second_writer_are_never_treated_as_empty() {
    let dir = TempDir::new("answer-corrupt");
    let mut store = open(&dir);
    let key = stop();
    submit(&mut store, key, "pending text", &[forum()]).unwrap();
    assert!(Store::open(dir.path(), BotKey(1)).is_err());
    drop(store);
    assert!(Store::open(dir.path(), BotKey(2)).is_err());
    let path = std::fs::read_dir(dir.path().join("answers"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "answer"))
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let mut data = std::fs::read(&path).unwrap();
    *data.last_mut().unwrap() ^= 1;
    std::fs::write(&path, data).unwrap();
    assert!(matches!(
        Store::open(dir.path(), BotKey(1)),
        Err(Error::Storage)
    ));
}

#[test]
fn failed_writer_is_not_acknowledged_and_recovers_previous_atomic_version() {
    let dir = TempDir::new("answer-io");
    let mut store = open(&dir);
    let key = stop();
    submit(&mut store, key, "already accepted", &[forum()]).unwrap();
    let blocked = dir.path().join("answers").join("writing");
    std::fs::create_dir(&blocked).unwrap();
    let next = stop();
    assert_eq!(
        submit(&mut store, next, "not accepted", &[dm()]),
        Err(Error::Storage)
    );
    assert!(matches!(store.start(key, forum()), Err(Error::Storage)));
    drop(store);
    std::fs::remove_dir(blocked).unwrap();
    let mut store = open(&dir);
    assert_eq!(
        store.start(key, forum()).unwrap().text(),
        "already accepted"
    );
    assert_eq!(
        submit(&mut store, next, "not accepted", &[dm()]),
        Ok(Ack::Stored)
    );
}
