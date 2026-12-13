use super::*;
use crate::hub::devices::Who;
use crate::wire::Role;
use cctg_front::proto::{HubFrontMsg, UnreadState, UnreadTopic};
use transcript::{Item, ItemBody, ItemPage, PageAt};

fn owner() -> PrivateChat {
    PrivateChat::of_user(7)
}

fn frontend(devices: &Devices, owner: PrivateChat) -> Who {
    let code = devices.mint_frontend_code(owner, "reader").unwrap();
    let id = devices.join_as(&code, "desk", Role::Frontend).unwrap().id;
    Who::Frontend { owner, id }
}

fn setup(dir: &TempDir) -> (Slots, Who) {
    let devices = Devices::open(dir.path(), None).unwrap();
    let who = frontend(&devices, owner());
    let (_, mut slots) = live_slots(
        dir,
        Options {
            devices: Some(devices),
            allowlist: [owner().expose(), 8].into_iter().collect(),
            ..options()
        },
    );
    let _fleet = slots.fleet_asks();
    (slots, who)
}

fn tick(slots: &mut Slots) {
    slots.pump_unread();
    slots.pump_item_reads();
    slots.publish_fleet();
}

fn subscribe(slots: &mut Slots, who: &Who) -> UnreadFeed {
    let (reply, mut rx) = oneshot::channel();
    slots.on_unread_ask(UnreadAsk::Subscribe {
        who: who.clone(),
        reply,
    });
    tick(slots);
    rx.try_recv().unwrap()
}

fn topics(feed: &UnreadFeed) -> Vec<UnreadTopic> {
    let value = feed.borrow();
    let HubFrontMsg::Unread { topics, .. } = value.as_ref() else {
        panic!()
    };
    topics.clone()
}

fn one(rx: &mut mpsc::Receiver<HubMsg>, expected: PageAt) -> u64 {
    let reads = item_reads_sent(rx);
    let [(id, ask)] = &reads[..] else {
        panic!("expected one read: {reads:?}")
    };
    let at = match ask {
        SessionAsk::Items { from: start } => from(*start),
        SessionAsk::ItemsAt { agent_id: None, at } => *at,
        _ => panic!("not a root read"),
    };
    assert_eq!(at, expected);
    *id
}

fn answer(slots: &mut Slots, id: u64, page: ItemPage) {
    slots.on_session_answer(1, id, SessionAnswer::Items(page));
    tick(slots);
}

fn text(start: u64, answer: Option<bool>) -> ItemPage {
    ItemPage {
        items: vec![Item {
            offset: start,
            index: 0,
            at: None,
            body: ItemBody::AgentText {
                text: "same".into(),
                answer,
            },
        }],
        ..items_page(start, start + 10)
    }
}

#[tokio::test(start_paused = true)]
async fn registration_and_reconnect_are_read_barriers_even_with_a_legacy_link() {
    let dir = TempDir::new("unread-barriers");
    let (mut slots, who) = setup(&dir);
    let mut reader = idle_watchable(&mut slots);
    let before = PageAt::Before { to: None };
    let (ask, _client) = items_ask(A, None, before, false);
    slots.on_items_ask(ask);
    let old = one(&mut reader, before);
    let feed = subscribe(&mut slots, &who);
    assert_eq!(topics(&feed)[0].state, UnreadState::CatchingUp);
    answer(&mut slots, old, items_page(0, 10));
    let baseline = one(&mut reader, before);
    let mut history = text(10, Some(true));
    history.more = true;
    answer(&mut slots, baseline, history);
    let check = one(&mut reader, from(20));
    answer(&mut slots, check, items_page(20, 20));
    assert_eq!(topics(&feed)[0].count, 0);
    assert_eq!(topics(&feed)[0].state, UnreadState::Fresh);

    let (ask, _client) = items_ask(A, None, from(20), false);
    slots.on_items_ask(ask);
    let old = one(&mut reader, from(20));
    let again = subscribe(&mut slots, &who);
    assert_eq!(topics(&again)[0].state, UnreadState::CatchingUp);
    answer(&mut slots, old, items_page(20, 20));
    let check = one(&mut reader, from(20));
    let _second = subscribe(&mut slots, &who);
    let _third = subscribe(&mut slots, &who);
    answer(&mut slots, check, items_page(20, 20));
    assert_eq!(topics(&feed)[0].state, UnreadState::CatchingUp);
    answer(&mut slots, one(&mut reader, from(20)), text(20, Some(true)));
    assert_eq!(topics(&feed)[0].count, 1);
    assert_eq!(topics(&feed)[0].state, UnreadState::Fresh);
    tokio::time::advance(Duration::from_secs(60)).await;
    tick(&mut slots);
    assert!(item_reads_sent(&mut reader).is_empty());
}

#[tokio::test(start_paused = true)]
async fn stop_after_disconnect_has_a_finite_post_window_check_and_shares_it() {
    let dir = TempDir::new("unread-late");
    let (mut slots, who) = setup(&dir);
    let other = frontend(
        slots.options.devices.as_ref().unwrap(),
        PrivateChat::of_user(8),
    );
    let a = subscribe(&mut slots, &who);
    let b = subscribe(&mut slots, &other);
    slots.on_hook(&start(A, 10));
    tick(&mut slots);
    assert_eq!(topics(&a)[0].state, UnreadState::Unavailable);
    let mut reader = connect_reader(&mut slots, 1, A);
    tick(&mut slots);
    let first = one(&mut reader, from(0));
    answer(
        &mut slots,
        first,
        ItemPage {
            missing: true,
            ..items_page(0, 0)
        },
    );
    assert_eq!(topics(&b)[0].state, UnreadState::Unavailable);
    assert_eq!(slots.front_links.load(Ordering::Relaxed), 0);
    slots.on_hook(&stop(A, Some("not an item")));
    tick(&mut slots);
    answer(&mut slots, one(&mut reader, from(0)), items_page(0, 0));
    assert!(slots.next_deadline() <= Instant::now() + slots.options.stream_every);
    let (ask, _client) = items_ask(A, None, from(0), false);
    slots.on_items_ask(ask);
    let old = one(&mut reader, from(0));
    tokio::time::advance(slots.options.hold_answer).await;
    tick(&mut slots);
    answer(&mut slots, old, items_page(0, 0));
    assert_eq!(topics(&a)[0].state, UnreadState::CatchingUp);
    answer(&mut slots, one(&mut reader, from(0)), text(0, None));
    for feed in [a, b] {
        assert_eq!(topics(&feed)[0].count, 1);
        assert_eq!(topics(&feed)[0].state, UnreadState::Fresh);
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    tick(&mut slots);
    assert!(item_reads_sent(&mut reader).is_empty());
}

#[tokio::test(start_paused = true)]
async fn idle_recovery_settles_pending_only_without_new_activity() {
    for active in [false, true] {
        let dir = TempDir::new("unread-idle");
        let (mut slots, who) = setup(&dir);
        slots.registry.register_reader(owner());
        slots.on_hook(&start(A, 10));
        let stamp = slots.registry.unread_stamp(owner(), A).unwrap();
        slots.registry.apply_unread(&stamp, &text(0, None), false);
        let store = RegistryStore::open(dir.path()).unwrap();
        store.save(&RegistryStore::encode(&slots.registry)).unwrap();
        slots.registry = store.load(GroupChat::UNIT).unwrap();
        let mut reader = connect_reader(&mut slots, 1, A);
        let feed = subscribe(&mut slots, &who);
        answer(&mut slots, one(&mut reader, from(10)), items_page(10, 10));
        assert_eq!(topics(&feed)[0].state, UnreadState::CatchingUp);
        if active {
            slots.on_hook(&hook(A, HookEvent::UserPromptSubmit { prompt_id: None }));
        }
        tokio::time::advance(slots.options.hold_answer).await;
        tick(&mut slots);
        let mut page = items_page(10, 10);
        if active {
            page.to = 20;
            page.items.push(Item {
                offset: 10,
                index: 0,
                at: None,
                body: ItemBody::ToolCall {
                    id: "call".into(),
                    name: "tool".into(),
                    kind: transcript::ToolKind::Other,
                    title: String::new(),
                    input: Default::default(),
                    diffs: vec![],
                    cut: false,
                },
            });
        }
        answer(&mut slots, one(&mut reader, from(10)), page);
        assert_eq!(topics(&feed)[0].count, u64::from(!active));
        assert_eq!(topics(&feed)[0].state, UnreadState::Fresh);
    }
}

#[tokio::test]
async fn reset_only_at_index_and_receipts_recheck_device_epoch_and_generation() {
    let dir = TempDir::new("unread-receipt");
    let (mut slots, who) = setup(&dir);
    let devices = slots.options.devices.clone().unwrap();
    let second = frontend(&devices, owner());
    let mut feed = subscribe(&mut slots, &who);
    slots.on_hook(&start(A, 10));
    let mut reader = connect_reader(&mut slots, 1, A);
    tick(&mut slots);
    answer(&mut slots, one(&mut reader, from(0)), text(0, Some(true)));
    let epoch = slots.fleet.as_ref().unwrap().epoch();
    let old = topics(&feed).remove(0);
    let reset = |at| ItemPage {
        reset: true,
        ..items_page(at, at)
    };
    let (ask, _client) = items_ask(A, None, from(90), false);
    slots.on_items_ask(ask);
    answer(&mut slots, one(&mut reader, from(90)), reset(90));
    assert_eq!(topics(&feed)[0].generation, old.generation);
    assert_eq!(topics(&feed)[0].count, 1);
    answer(&mut slots, one(&mut reader, from(10)), reset(10));
    answer(
        &mut slots,
        one(&mut reader, PageAt::Before { to: None }),
        items_page(0, 0),
    );
    answer(&mut slots, one(&mut reader, from(0)), text(0, Some(true)));
    let new = topics(&feed).remove(0);
    assert_ne!(new.generation, old.generation);
    assert_eq!(new.first, old.first);
    let viewed = |who, epoch, generation| UnreadAsk::Viewed {
        who,
        epoch,
        generation,
        slot: new.slot,
        session: A.into(),
        ids: vec![new.first.unwrap()],
    };
    let tx = slots.unread_asks();
    tx.try_send(viewed(who.clone(), epoch, new.generation))
        .unwrap();
    let Who::Frontend { id, .. } = who else {
        panic!()
    };
    devices.revoke(&id).unwrap();
    let queued = slots.unread_asks.as_mut().unwrap().try_recv().unwrap();
    slots.on_unread_ask(queued);
    slots.on_unread_ask(viewed(second.clone(), epoch ^ 1, new.generation));
    slots.on_unread_ask(viewed(second.clone(), epoch, old.generation));
    tick(&mut slots);
    assert_eq!(topics(&feed)[0].count, 1);
    slots.on_unread_ask(viewed(second.clone(), epoch, new.generation));
    tick(&mut slots);
    assert_eq!(topics(&feed)[0].count, 0);
    feed.mark_unchanged();
    slots.on_unread_ask(viewed(second, epoch, new.generation));
    tick(&mut slots);
    assert!(!feed.has_changed().unwrap());
    slots.registry.archive_slot(SlotId(0), &HashSet::new());
    tick(&mut slots);
    assert!(topics(&feed).is_empty());
}

#[tokio::test]
async fn ended_root_waits_for_a_sibling_and_discards_replaced_reader_answers() {
    let dir = TempDir::new("unread-ended");
    let (mut slots, who) = setup(&dir);
    let feed = subscribe(&mut slots, &who);
    slots.on_hook(&start(A, 10));
    slots.on_hook(&start(B, 20));
    let mut old = connect_reader(&mut slots, 1, A);
    tick(&mut slots);
    let stale = item_reads_sent(&mut old);
    slots.on_hook(&end(A, 10));
    tick(&mut slots);
    for (id, _) in stale {
        answer(&mut slots, id, text(0, Some(true)));
    }
    assert_eq!(topics(&feed)[0].state, UnreadState::Unavailable);
    assert_eq!(topics(&feed)[0].count, 0);
    let mut sibling = connect_reader_as(&mut slots, 2, reads_register(B, Some(20)));
    tick(&mut slots);
    let mut count = 0;
    while let Ok(msg) = sibling.try_recv() {
        if let HubMsg::SessionRead {
            session_id,
            read_id,
            ask: SessionAsk::Items { from: 0 },
        } = msg
        {
            let page = if session_id == A {
                text(0, None)
            } else {
                items_page(0, 0)
            };
            slots.on_session_answer(2, read_id, SessionAnswer::Items(page));
            count += 1;
        }
    }
    assert_eq!(count, 2);
    tick(&mut slots);
    assert_eq!(topics(&feed)[0].count, 1);
    assert_eq!(topics(&feed)[1].count, 0);
    slots.on_hook(&start("replacement", 30));
    tick(&mut slots);
    assert!(topics(&feed).iter().all(|t| t.session != A));
    assert_eq!(topics(&feed)[0].count, 0);
}

#[tokio::test(start_paused = true)]
async fn reader_return_does_not_cancel_the_stop_deadline() {
    let dir = TempDir::new("unread-reconnect-stop");
    let (mut slots, who) = setup(&dir);
    let feed = subscribe(&mut slots, &who);
    slots.on_hook(&start(A, 10));
    tick(&mut slots);
    slots.on_hook(&stop(A, None));
    tick(&mut slots);
    let mut reader = connect_reader(&mut slots, 1, A);
    tick(&mut slots);
    answer(&mut slots, one(&mut reader, from(0)), items_page(0, 0));
    assert_eq!(topics(&feed)[0].state, UnreadState::CatchingUp);
    slots.on_agent(AgentEvent::Disconnected { conn: 1 });
    tick(&mut slots);
    assert_eq!(topics(&feed)[0].state, UnreadState::Unavailable);
    let mut next = connect_reader(&mut slots, 2, A);
    tick(&mut slots);
    let id = one(&mut next, from(0));
    slots.on_session_answer(2, id, SessionAnswer::Items(items_page(0, 0)));
    tick(&mut slots);
    tokio::time::advance(slots.options.hold_answer).await;
    tick(&mut slots);
    let id = one(&mut next, from(0));
    slots.on_session_answer(2, id, SessionAnswer::Items(text(0, Some(true))));
    tick(&mut slots);
    assert_eq!(topics(&feed)[0].count, 1);
    assert_eq!(topics(&feed)[0].state, UnreadState::Fresh);
}

#[tokio::test]
async fn deferred_index_yields_to_clients_then_follows_more_and_pulse() {
    let dir = TempDir::new("unread-budget");
    let (mut slots, who) = setup(&dir);
    let feed = subscribe(&mut slots, &who);
    slots.on_hook(&start(A, 10));
    let mut reader = connect_reader(&mut slots, 1, A);
    for pos in [50, 60, 70] {
        let (ask, _rx) = items_ask(A, None, from(pos), false);
        slots.on_items_ask(ask);
    }
    tick(&mut slots);
    let sent = item_reads_sent(&mut reader);
    assert_eq!(sent.len(), MAX_AGENT_ITEM_READS);
    assert_eq!(slots.item_queue.len(), 1);
    answer(&mut slots, sent[0].0, items_page(50, 50));
    let queued = one(&mut reader, from(70));
    answer(&mut slots, sent[1].0, items_page(60, 60));
    let first = one(&mut reader, from(0));
    answer(&mut slots, queued, items_page(70, 70));
    let mut page = text(0, Some(true));
    page.more = true;
    answer(&mut slots, first, page);
    assert_eq!(topics(&feed)[0].state, UnreadState::CatchingUp);
    answer(&mut slots, one(&mut reader, from(10)), text(10, Some(true)));
    assert_eq!(topics(&feed)[0].count, 2);
    slots.on_pulse_page(A, items_page(0, 20));
    tick(&mut slots);
    assert!(item_reads_sent(&mut reader).is_empty());
    slots.on_pulse_page(A, items_page(20, 30));
    tick(&mut slots);
    answer(&mut slots, one(&mut reader, from(20)), text(20, Some(true)));
    assert_eq!(topics(&feed)[0].count, 3);
    assert!(slots.watches.sessions().is_empty());
    assert!(slots.item_queue.is_empty() && slots.item_load.is_empty());
}

#[tokio::test]
async fn moving_a_root_rebinds_once_and_rejects_an_old_slot_receipt() {
    let dir = TempDir::new("unread-move");
    let (mut slots, who) = setup(&dir);
    let feed = subscribe(&mut slots, &who);
    slots.on_hook(&start(A, 10));
    slots.on_hook(&start(B, 20));
    let mut reader = connect_reader_as(&mut slots, 1, reads_register(B, Some(20)));
    tick(&mut slots);
    while let Ok(msg) = reader.try_recv() {
        if let HubMsg::SessionRead {
            session_id,
            read_id,
            ask: SessionAsk::Items { from: 0 },
        } = msg
        {
            let page = if session_id == B {
                text(0, Some(true))
            } else {
                items_page(0, 0)
            };
            slots.on_session_answer(1, read_id, SessionAnswer::Items(page));
        }
    }
    tick(&mut slots);
    let old = topics(&feed).remove(1);
    assert_eq!(old.count, 1);
    slots.registry.slots[0].current_session = Some(B.into());
    assert_eq!(slots.registry.heal_split_sessions(), 1);
    tick(&mut slots);
    assert_eq!(topics(&feed).len(), 1);
    assert_eq!(topics(&feed)[0].slot, 0);
    assert_eq!(topics(&feed)[0].generation, old.generation);
    slots.on_unread_ask(UnreadAsk::Viewed {
        who,
        epoch: slots.fleet.as_ref().unwrap().epoch(),
        slot: old.slot,
        session: B.into(),
        generation: old.generation,
        ids: vec![old.first.unwrap()],
    });
    answer(&mut slots, one(&mut reader, from(10)), items_page(10, 10));
    assert_eq!(topics(&feed)[0].count, 1);
}

#[tokio::test]
async fn a_receipt_does_not_notify_another_owner_or_the_fleet() {
    let dir = TempDir::new("unread-private");
    let (mut slots, who) = setup(&dir);
    let other = frontend(
        slots.options.devices.as_ref().unwrap(),
        PrivateChat::of_user(8),
    );
    let first = subscribe(&mut slots, &who);
    let mut separate = subscribe(&mut slots, &other);
    slots.on_hook(&start(A, 10));
    let mut reader = connect_reader(&mut slots, 1, A);
    tick(&mut slots);
    answer(&mut slots, one(&mut reader, from(0)), text(0, Some(true)));
    separate.mark_unchanged();
    let cursor = slots.fleet.as_ref().unwrap().cursor();
    let topic = topics(&first).remove(0);
    slots.on_unread_ask(UnreadAsk::Viewed {
        who,
        epoch: cursor.epoch,
        slot: topic.slot,
        session: A.into(),
        generation: topic.generation,
        ids: vec![topic.first.unwrap()],
    });
    tick(&mut slots);
    assert_eq!(topics(&first)[0].count, 0);
    assert_eq!(topics(&separate)[0].count, 1);
    assert!(!separate.has_changed().unwrap());
    assert_eq!(slots.fleet.as_ref().unwrap().cursor(), cursor);
}
