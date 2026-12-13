use super::*;
use crate::hub::PrivateChat;
use crate::hub::api::{http_answer, recording_server, test_api};
use crate::hub::testdir::TempDir;

fn ok(body: &[u8]) -> Vec<u8> {
    http_answer("200 OK", "", body)
}
fn me() -> Vec<u8> {
    ok(br#"{"ok":true,"result":{"id":777,"is_bot":true,"has_topics_enabled":true}}"#)
}
fn icons() -> Vec<u8> {
    ok(br#"{"ok":true,"result":[{"custom_emoji_id":"1"},{"custom_emoji_id":"2"},{"custom_emoji_id":"3"},{"custom_emoji_id":"4"}]}"#)
}
fn wait() -> Vec<u8> {
    http_answer("429 Busy", "Retry-After: 33264\r\n", b"")
}

#[tokio::test]
async fn durable_group_pause_does_not_hold_identity_or_private_http() {
    let dir = TempDir::new("boot-group");
    let (url, seen) = recording_server(
        vec![wait(), me(), icons(), ok(br#"{"ok":true,"result":{}}"#)],
        Default::default(),
    )
    .await;
    let group = GroupChat::of(-1001);
    let api = test_api(&url);
    api.gate.load(dir.path()).await;
    assert!(matches!(
        api.get_chat(Chat::Group(group)).await,
        Err(ApiError::RetryAfter(_))
    ));
    drop(api);
    let api = test_api(&url);
    api.gate.load(dir.path()).await;
    api.gate.begin_bootstrap(group);
    let identity = identify(&api).await.unwrap().unwrap();
    assert!(identity.me.has_topics_enabled);
    assert!(rights(&api, group, identity.me.id).await.unwrap().is_none());
    let dm = Chat::Private(PrivateChat::of_user(7));
    assert!(api.get_chat(dm).await.is_err());
    api.gate.verified(None);
    api.get_chat(dm).await.unwrap();
    assert!(api.get_chat(Chat::Group(group)).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn durable_bot_pause_prevents_even_get_me_on_boot() {
    let dir = TempDir::new("boot-bot");
    let (url, seen) = recording_server(vec![wait(), me()], Default::default()).await;
    let api = test_api(&url);
    api.gate.load(dir.path()).await;
    assert!(identify(&api).await.unwrap().is_none());
    drop(api);
    let api = test_api(&url);
    api.gate.load(dir.path()).await;
    assert!(identify(&api).await.unwrap().is_none());
    assert!(matches!(
        api.get_updates(None, Duration::ZERO).await,
        Err(ApiError::Deferred(_))
    ));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn durable_mismatched_identity_or_missing_rights_is_a_start_error() {
    let (url, _) = recording_server(
        vec![
            ok(br#"{"ok":true,"result":{"id":8,"is_bot":true}}"#),
            ok(br#"{"ok":true,"result":{"status":"member"}}"#),
        ],
        Default::default(),
    )
    .await;
    let api = test_api(&url);
    assert!(identify(&api).await.is_err());
    assert!(rights(&api, GroupChat::of(-1001), 777).await.is_err());
}
