use super::*;
use crate::hub::devices::Who;
use crate::hub::flood::{Method, Queue};
use crate::wire::Role;
use cctg_front::proto::{DeliveryState as State, HubFrontMsg, TelegramDestination};

fn frontend(devices: &Devices, owner: PrivateChat) -> Who {
    let code = devices.mint_frontend_code(owner, "reader").unwrap();
    let id = devices.join_as(&code, "desk", Role::Frontend).unwrap().id;
    Who::Frontend { owner, id }
}

fn subscribe(slots: &mut Slots, who: Who) -> DeliveryFeed {
    let (reply, mut rx) = oneshot::channel();
    slots.on_unread_ask(UnreadAsk::Delivery { who, reply });
    slots.publish_fleet();
    rx.try_recv().unwrap()
}

fn rows(feed: &DeliveryFeed) -> Vec<TelegramDestination> {
    let HubFrontMsg::TelegramDelivery { destinations, .. } = feed.borrow().frame(1) else {
        panic!()
    };
    destinations
}

#[tokio::test(start_paused = true)]
async fn health_filters_broad_holds_and_withdraws_groups_on_ownership_change() {
    let dir = TempDir::new("delivery-owners");
    let devices = Devices::open(dir.path(), None).unwrap();
    let (a, b) = (PrivateChat::of_user(7), PrivateChat::of_user(8));
    let (first, second) = (frontend(&devices, a), frontend(&devices, b));
    let agent = devices
        .join(&devices.mint_code().unwrap(), "device")
        .unwrap();
    devices.set_owner(&agent.id, a).unwrap();
    let (_, mut slots) = live_slots(
        &dir,
        Options {
            devices: Some(devices.clone()),
            allowlist: [7, 8].into_iter().collect(),
            ..options()
        },
    );
    let _bus = slots.fleet_asks();
    slots.registry.private = true;
    let _reader = idle_watchable(&mut slots);
    slots.registry.slots[0].views[0].topic_id = Some(1);
    slots.registry.add_view(SlotId(0), Chat::Private(a));
    let gate = slots.dispatch.outbox.gate.clone();
    let own = gate
        .start(
            Method::SendMessage,
            Some(Chat::Private(a)),
            Queue::default(),
        )
        .unwrap();
    gate.pause(own, Duration::from_secs(33_264));
    let fa = subscribe(&mut slots, first.clone());
    let fb = subscribe(&mut slots, second);
    assert_eq!(rows(&fa).len(), 1);
    assert!(rows(&fb).is_empty());
    let poll = gate
        .start(Method::GetUpdates, None, Queue::default())
        .unwrap();
    gate.pause(poll, Duration::from_secs(300));
    slots.publish_fleet();
    assert_eq!(rows(&fa).len(), 1, "no proof from a shared connection");
    assert_eq!(rows(&fa)[0].remaining_ms, 33_264_000);
    assert_eq!(rows(&fb)[0].remaining_ms, 300_000);
    assert_ne!(rows(&fa)[0].key, rows(&fb)[0].key);
    slots.conns.get_mut(&1).unwrap().enrolled = Some(agent.id.clone());
    slots.publish_fleet();
    assert_eq!(rows(&fa).len(), 2);
    assert_eq!(rows(&fb).len(), 1);
    let group = slots.registry.default_chat();
    let removed = slots.registry.remove_view(SlotId(0), group).unwrap();
    slots.publish_fleet();
    assert_eq!(rows(&fa).len(), 1, "unshare clears the group immediately");
    slots.registry.put_back_view(SlotId(0), removed);
    slots.publish_fleet();
    assert_eq!(rows(&fa).len(), 2);
    let mut changes = devices.subscribe();
    devices.set_owner(&agent.id, b).unwrap();
    changes.changed().await.unwrap();
    slots.publish_fleet();
    assert_eq!(rows(&fa).len(), 1);
    assert_eq!(rows(&fb).len(), 1, "conflicting private view");
    let Who::Frontend { id, .. } = first else {
        panic!()
    };
    devices.revoke(&id).unwrap();
    slots.publish_fleet();
    assert!(fa.has_changed().is_err());
    assert!(fb.has_changed().is_ok());
}

#[tokio::test(start_paused = true)]
async fn expiry_wakes_without_a_send_and_only_a_new_success_confirms_recovery() {
    let dir = TempDir::new("delivery-expiry");
    let devices = Devices::open(dir.path(), None).unwrap();
    let who = frontend(&devices, PrivateChat::of_user(7));
    let (_, mut slots) = live_slots(
        &dir,
        Options {
            devices: Some(devices),
            allowlist: [7].into_iter().collect(),
            ..options()
        },
    );
    let _bus = slots.fleet_asks();
    let chat = slots.registry.default_chat();
    let gate = slots.dispatch.outbox.gate.clone();
    let feed = subscribe(&mut slots, who.clone());
    assert!(rows(&feed).is_empty());
    let pending = slots.dispatch.outbox.waiting(Some(chat));
    let queued = slots.dispatch.outbox.waiting(Some(chat));
    slots.publish_fleet();
    assert_eq!(rows(&feed)[0].state, State::Queued);
    assert_eq!(rows(&feed)[0].backlog, 2);
    drop(queued);
    gate.local(chat, true);
    slots.publish_fleet();
    assert_eq!(rows(&feed)[0].state, State::Local);
    let start = |method| gate.start(method, Some(chat), Queue::default()).unwrap();
    let late = start(Method::SendMessage);
    let attempt = start(Method::EditMessageText);
    let until = Instant::now() + Duration::from_secs(3);
    gate.pause(attempt, Duration::from_secs(3));
    slots.publish_fleet();
    assert_eq!(rows(&feed)[0].state, State::Telegram);
    assert!(slots.next_deadline() <= until);
    gate.local(chat, false);
    drop(pending);
    let (agent_tx, agents) = mpsc::channel(1);
    let (hook_tx, hooks) = mpsc::channel::<HookPost>(1);
    let (control, rx) = mpsc::unbounded_channel();
    let mut again = subscribe(&mut slots, who);
    let actor = tokio::spawn(slots.run(agents, hooks, rx));
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::time::timeout(Duration::from_secs(1), again.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rows(&again)[0].state, State::Expired);
    gate.succeeded(late);
    gate.succeeded(start(Method::GetChat));
    assert_eq!(
        gate.health(chat, Instant::now(), 0).unwrap().0,
        State::Expired
    );
    gate.succeeded(start(Method::SendMessage));
    again.changed().await.unwrap();
    assert_eq!(rows(&again)[0].state, State::Recovered);
    tokio::time::advance(Duration::from_secs(60)).await;
    again.changed().await.unwrap();
    assert!(rows(&again).is_empty());
    control.send(Control::Stop).unwrap();
    actor.await.unwrap();
    drop((agent_tx, hook_tx));
}
