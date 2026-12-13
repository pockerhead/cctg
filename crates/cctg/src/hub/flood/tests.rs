use super::*;
use crate::hub::api::{BotApi, http_answer, recording_server, test_api};
use crate::hub::chat::PrivateChat;
use crate::hub::testdir::TempDir;
use std::sync::atomic::{AtomicU64, Ordering};

fn ok() -> Vec<u8> {
    http_answer("200 OK", "", br#"{"ok":true,"result":{}}"#)
}

fn flood() -> Vec<u8> {
    http_answer("429 Busy", "Retry-After: 33264\r\n", b"busy")
}

async fn open(url: &str, dir: &TempDir, clock: &Arc<AtomicU64>) -> BotApi {
    let api = test_api(url);
    let clock = clock.clone();
    api.gate
        .restore(
            dir.path(),
            Arc::new(move || Some(Duration::from_secs(clock.load(Ordering::SeqCst)))),
        )
        .await;
    api
}

#[tokio::test]
async fn durable_two_restarts_preserve_expiry_and_pace_real_http() {
    let dir = TempDir::new("durable-restarts");
    let clock = Arc::new(AtomicU64::new(100));
    let private = Chat::Private(PrivateChat::of_user(7));
    let (url, seen) = recording_server(vec![flood(), ok(), ok(), ok()], Default::default()).await;
    let api = open(&url, &dir, &clock).await;
    assert!(matches!(
        api.get_chat(private).await,
        Err(ApiError::RetryAfter(_))
    ));
    drop(api);
    clock.store(17_104, Ordering::SeqCst);
    for _ in 0..2 {
        let api = open(&url, &dir, &clock).await;
        let now = Instant::now();
        let left = api.gate.ready(Some(private), now).at - now;
        assert!((16_259..=16_260).contains(&left.as_secs()));
        assert!(matches!(
            api.get_chat(private).await,
            Err(ApiError::Deferred(_))
        ));
    }
    let api = open(&url, &dir, &clock).await;
    api.get_chat(Chat::GROUP).await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    drop(api);
    clock.store(33_364, Ordering::SeqCst);
    let api = open(&url, &dir, &clock).await;
    api.get_chat(private).await.unwrap();
    assert!(matches!(
        api.get_chat(private).await,
        Err(ApiError::Deferred(_))
    ));
    drop(api);
    let api = open(&url, &dir, &clock).await;
    assert!(matches!(
        api.get_chat(private).await,
        Err(ApiError::Deferred(_))
    ));
    assert_eq!(seen.lock().unwrap().len(), 3);
    drop(api);
    clock.fetch_add(10, Ordering::SeqCst);
    open(&url, &dir, &clock)
        .await
        .get_chat(private)
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn durable_concurrent_scopes_shorter_wait_and_clock_rollback() {
    let dir = TempDir::new("durable-concurrent");
    let clock = Arc::new(AtomicU64::new(100));
    let a = Chat::Private(PrivateChat::of_user(7));
    let b = Chat::Private(PrivateChat::of_user(8));
    let (url, seen) = recording_server(vec![ok(), ok(), ok()], Default::default()).await;
    let api = open(&url, &dir, &clock).await;
    let (x, y) = tokio::join!(api.get_chat(a), api.get_chat(b));
    x.unwrap();
    y.unwrap();
    let attempt = api
        .gate
        .start(Method::GetMe, None, Queue::default())
        .unwrap();
    api.gate.pause(attempt, Duration::from_secs(1));
    api.gate.flush().await;
    drop(api);
    clock.store(90, Ordering::SeqCst);
    let api = open(&url, &dir, &clock).await;
    assert!(api.get_me().await.is_err());
    drop(api);
    clock.store(102, Ordering::SeqCst);
    let api = open(&url, &dir, &clock).await;
    for chat in [a, b] {
        assert!(matches!(
            api.get_chat(chat).await,
            Err(ApiError::Deferred(_))
        ));
    }
    api.get_me().await.unwrap();
    clock.store(90_000, Ordering::SeqCst);
    assert!(api.get_chat(a).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn durable_bad_state_and_interrupted_replace_never_probe_telegram() {
    let (url, seen) = recording_server(vec![ok()], Default::default()).await;
    for file in ["flood.json", "flood.pending"] {
        let dir = TempDir::new("durable-corrupt");
        std::fs::write(dir.path().join(file), b"{}").unwrap();
        let api = open(&url, &dir, &Arc::new(AtomicU64::new(100))).await;
        assert!(api.gate.failed());
        assert!(matches!(api.get_me().await, Err(ApiError::Deferred(_))));
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn durable_failed_replace_blocks_before_http_and_keeps_marker() {
    let dir = TempDir::new("durable-write");
    let (url, seen) = recording_server(vec![ok()], Default::default()).await;
    let api = open(&url, &dir, &Arc::new(AtomicU64::new(100))).await;
    // Only the synthetic snapshot created by this test is displaced.
    let path = dir.path().join("flood.json");
    assert!(path.is_file());
    std::fs::rename(&path, dir.path().join("saved")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(
        api.get_chat(Chat::GROUP).await,
        Err(ApiError::Deferred(_))
    ));
    assert!(api.gate.failed());
    assert!(dir.path().join("flood.pending").exists());
    assert!(api.get_me().await.is_err());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn durable_overlapping_pushes_keep_maximum_and_corrupt_crc_fails_closed() {
    let dir = TempDir::new("durable-overlap");
    let clock = Arc::new(AtomicU64::new(100));
    let api = open("http://127.0.0.1:9", &dir, &clock).await;
    let q = Queue::default();
    let a = api.gate.start(Method::GetMe, None, q).unwrap();
    let b = api.gate.start(Method::GetUpdates, None, q).unwrap();
    let c = api
        .gate
        .start(Method::GetChat, Some(Chat::GROUP), q)
        .unwrap();
    api.gate.pause(a, Duration::from_secs(50));
    api.gate.pause(b, Duration::from_secs(20));
    api.gate.pause(c, Duration::from_secs(100));
    api.gate.flush().await;
    drop(api);
    clock.store(130, Ordering::SeqCst);
    let api = open("http://127.0.0.1:9", &dir, &clock).await;
    let now = Instant::now();
    assert!((19..=20).contains(&(api.gate.ready(None, now).at - now).as_secs()));
    assert!((69..=70).contains(&(api.gate.ready(Some(Chat::GROUP), now).at - now).as_secs()));
    drop(api);
    let file = dir.path().join("flood.json");
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    snapshot["entries"] = serde_json::json!([]);
    std::fs::write(&file, snapshot.to_string()).unwrap();
    let api = open("http://127.0.0.1:9", &dir, &clock).await;
    assert!(api.gate.failed());
}

#[tokio::test(start_paused = true)]
async fn durable_timer_cleans_idle_deadlines_without_new_traffic() {
    let dir = TempDir::new("durable-expiry");
    let api = test_api("http://127.0.0.1:9");
    let anchor = Instant::now();
    api.gate
        .restore(
            dir.path(),
            Arc::new(move || Some(Duration::from_secs(100) + anchor.elapsed())),
        )
        .await;
    let a = api
        .gate
        .start(Method::GetMe, None, Queue::default())
        .unwrap();
    api.gate.pause(a, Duration::from_secs(50));
    api.gate.flush().await;
    tokio::time::advance(Duration::from_secs(51)).await;
    tokio::task::yield_now().await;
    api.gate.flush().await;
    let data = std::fs::read(dir.path().join("flood.json")).unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(snapshot["entries"], serde_json::json!([]));
}
