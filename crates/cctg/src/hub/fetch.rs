//! Files of topic messages to the session (TASK-032): one task downloads
//! the Telegram file of a kept message and hands it to the session's agent
//! as `file_start` and `file_chunk`s, one file at a time for the hub.
//!
//! The slots actor sends a [`Job`] with the agent's link queue and gets one
//! [`Fetched`] back per job; the task never touches the registry. Downloads
//! do not go through the scheduler: `getFile` and the file URL are reads,
//! like `getUpdates`, not messages in the chat, so the group's message
//! budget is not theirs; a flood wait parks the job, while network errors
//! and 5xx are retried up to [`TRIES`]. Logs never carry names or bytes.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::api::{ApiError, BotApi, FILE_TOO_BIG};
use super::buffer::Attachment;
use super::flood::{Pending, Queue, retry_at};
use super::registry::SlotId;
use crate::files;
use crate::wire::HubMsg;

/// Downloads of one file after network errors and Telegram 5xx. Floods
/// park the whole job separately and do not exhaust these retries.
const TRIES: u32 = 3;
/// Wait before trying again after a network error or a 5xx.
const RETRY_WAIT: Duration = Duration::from_secs(2);

/// A downloaded file and its Telegram path (for a default name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub bytes: Vec<u8>,
    pub path: Option<String>,
}

/// Where files come from: `BotApi` in production, a fake in tests.
pub trait Fetch: Send + Sync + 'static {
    fn with_depth(&self, _depth: usize) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    /// The file `file_id`, at most `limit` bytes; a bigger one fails with
    /// an error for which [`ApiError::is_too_big`] holds.
    fn fetch(
        &self,
        file_id: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Download, ApiError>> + Send;
}

impl Fetch for BotApi {
    fn with_depth(&self, depth: usize) -> Option<Self> {
        Some(self.queued(Queue {
            depth,
            ..Default::default()
        }))
    }

    async fn fetch(&self, file_id: &str, limit: u64) -> Result<Download, ApiError> {
        let file = self.get_file(file_id).await?;
        if file.file_size.is_some_and(|size| size > limit) {
            return Err(ApiError::Telegram {
                code: 400,
                description: FILE_TOO_BIG.to_owned(),
            });
        }
        let Some(path) = file.file_path else {
            return Err(ApiError::Telegram {
                code: 400,
                description: "getFile gave no file_path".to_owned(),
            });
        };
        let bytes = self.download(&path, limit).await?;
        Ok(Download {
            bytes,
            path: Some(path),
        })
    }
}

/// The file of the message at the front of `slot`, for the agent behind
/// `to_agent`: `content` and `meta` as its `inbound` would carry them.
#[derive(Debug)]
pub struct Job {
    pub slot: SlotId,
    pub transfer_id: u64,
    pub source: Source,
    pub content: String,
    pub meta: BTreeMap<String, String>,
    pub to_agent: mpsc::Sender<HubMsg>,
    /// Set by the slots actor when the job must not go out anymore: its
    /// session generation ended while it waited (a frontend file and a
    /// `/clear`, TASK-112). Checked before the first frame and again before
    /// every next one (TASK-112 QA): a job caught mid-send stops, and the
    /// frames already queued are dropped unsent by the link's writer.
    pub cancel: Arc<AtomicBool>,
}

impl Job {
    /// A job nobody cancels (the topic's files: their session binding is
    /// re-checked at the hand-over by the slots actor itself).
    pub fn uncancellable(
        slot: SlotId,
        transfer_id: u64,
        source: Source,
        content: String,
        meta: BTreeMap<String, String>,
        to_agent: mpsc::Sender<HubMsg>,
    ) -> Self {
        Self {
            slot,
            transfer_id,
            source,
            content,
            meta,
            to_agent,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Where a job's bytes come from (TASK-112).
#[derive(Debug)]
pub enum Source {
    /// Telegram: downloaded here, at most [`files::MAX_DOWNLOAD`].
    Telegram { file: Attachment },
    /// A frontend's upload, already whole; `front` rides the `file_start`
    /// so the agent answers with a `front_file_done` receipt. The permit
    /// is the hub's upload budget, freed when the job is done.
    Bytes {
        name: String,
        bytes: Vec<u8>,
        front: bool,
        _permit: super::front::UploadPermit,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetched {
    /// Every chunk is in the agent's link queue.
    Handed { size: u64 },
    /// Larger than a bot may download.
    TooBig,
    /// Telegram did not give the file.
    Failed,
    /// The agent's link closed first; the message waits for the next agent.
    LinkClosed,
    /// The job's session generation ended mid-send (TASK-112): the frames
    /// not yet queued are never sent, so the agent cannot complete the file.
    Cancelled,
}

/// Runs the jobs one at a time until the actor drops the sender; `done`
/// gets each job's slot, transfer and outcome.
pub async fn serve<F: Fetch>(
    fetch: Arc<F>,
    jobs: mpsc::Receiver<Job>,
    done: impl Fn(SlotId, u64, Fetched) + Send + 'static,
) {
    let mut pending = Pending::new(jobs);
    while let Some(job) = pending.next().await {
        let (slot, transfer_id) = (job.slot, job.transfer_id);
        let view = fetch.with_depth(1 + pending.depth());
        match try_hand(view.as_ref().unwrap_or(&fetch), job).await {
            Ok(outcome) => done(slot, transfer_id, outcome),
            Err((job, at)) => pending.defer(at, job),
        }
    }
}

async fn try_hand<F: Fetch>(fetch: &F, job: Job) -> Result<Fetched, (Job, tokio::time::Instant)> {
    if job.to_agent.is_closed() {
        return Ok(Fetched::LinkClosed);
    }
    if job.cancel.load(Ordering::Relaxed) {
        return Ok(Fetched::Cancelled);
    }
    // Keep ownership intact until a Telegram download can proceed. In
    // particular, no completion reaches Slots for a deferred transfer.
    if let Source::Telegram { file } = &job.source {
        let kind = file.kind;
        let download = match download(fetch, &file.file_id, files::MAX_DOWNLOAD).await {
            Ok(download) => download,
            Err(error) => {
                if let Some(at) = retry_at(&error) {
                    return Err((job, at));
                }
                if error.is_too_big() {
                    info!(
                        kind = kind.as_str(),
                        "file from the topic too big for a bot to download"
                    );
                    return Ok(Fetched::TooBig);
                }
                warn!(kind = kind.as_str(), "file from the topic not downloaded");
                return Ok(Fetched::Failed);
            }
        };
        let name = file
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| files::default_name(kind, download.path.as_deref()));
        return Ok(send_file(
            &job.to_agent,
            job.transfer_id,
            &job.content,
            &job.meta,
            name,
            kind,
            false,
            download.bytes,
            &job.cancel,
        )
        .await);
    }
    // The upload permit stays reserved through the last frame.
    let Source::Bytes {
        name,
        bytes,
        front,
        _permit,
    } = job.source
    else {
        unreachable!()
    };
    let kind = if files::is_photo(&bytes) {
        crate::wire::FileKind::Photo
    } else {
        crate::wire::FileKind::Document
    };
    Ok(send_file(
        &job.to_agent,
        job.transfer_id,
        &job.content,
        &job.meta,
        name,
        kind,
        front,
        bytes,
        &job.cancel,
    )
    .await)
}

/// `FileStart` and the ordered chunks of one file into the agent's queue,
/// paced by [`files::room`] (TASK-112: the shared send half of both
/// sources; the one sequential [`serve`] loop is what keeps two transfers
/// from ever interleaving on one agent link). The cancel flag is checked
/// before every frame (TASK-112 QA): a job whose session generation ended
/// mid-send stops here, so the frames that would complete the file are
/// never queued behind the full link queue.
#[allow(clippy::too_many_arguments)]
async fn send_file(
    to_agent: &mpsc::Sender<HubMsg>,
    transfer_id: u64,
    content: &str,
    meta: &BTreeMap<String, String>,
    name: String,
    kind: crate::wire::FileKind,
    front: bool,
    bytes: Vec<u8>,
    cancel: &AtomicBool,
) -> Fetched {
    let size = bytes.len() as u64;
    let start = HubMsg::FileStart {
        transfer_id,
        name,
        size,
        kind,
        content: content.to_owned(),
        meta: meta.clone(),
        front,
    };
    let chunks = files::chunks(transfer_id, &bytes).map(HubMsg::FileChunk);
    for message in std::iter::once(start).chain(chunks) {
        if cancel.load(Ordering::Relaxed) {
            debug!("file of a cancelled transfer not sent on");
            return Fetched::Cancelled;
        }
        if !files::room(to_agent).await || to_agent.send(message).await.is_err() {
            return Fetched::LinkClosed;
        }
    }
    Fetched::Handed { size }
}

/// [`Fetch::fetch`] of at most `limit` bytes with the tries of [`TRIES`].
pub(super) async fn download<F: Fetch>(
    fetch: &F,
    file_id: &str,
    limit: u64,
) -> Result<Download, ApiError> {
    let mut tried = 1;
    loop {
        let error = match fetch.fetch(file_id, limit).await {
            Ok(download) => return Ok(download),
            Err(error) => error,
        };
        let wait = match &error {
            ApiError::Http(_) => RETRY_WAIT,
            ApiError::Telegram { code, .. } if *code >= 500 => RETRY_WAIT,
            _ => return Err(error),
        };
        if tried == TRIES {
            return Err(error);
        }
        debug!(%error, tried, "file download failed; trying again");
        tried += 1;
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::wire::FileKind;

    async fn hand<F: Fetch>(fetch: &F, mut job: Job) -> Fetched {
        loop {
            match try_hand(fetch, job).await {
                Ok(done) => return done,
                Err((original, at)) => {
                    job = original;
                    tokio::time::sleep_until(at).await;
                }
            }
        }
    }

    /// Serves one file by id, counts downloads.
    struct OneFile {
        bytes: Vec<u8>,
        calls: Mutex<usize>,
    }

    impl Fetch for OneFile {
        async fn fetch(&self, file_id: &str, limit: u64) -> Result<Download, ApiError> {
            *self.calls.lock().unwrap() += 1;
            match file_id {
                "big" => Err(ApiError::Telegram {
                    code: 400,
                    description: FILE_TOO_BIG.to_owned(),
                }),
                "gone" => Err(ApiError::Telegram {
                    code: 400,
                    description: "Bad Request: wrong file_id".to_owned(),
                }),
                _ if self.bytes.len() as u64 > limit => panic!("limit ignored"),
                _ => Ok(Download {
                    bytes: self.bytes.clone(),
                    path: Some("voice/file_9.oga".into()),
                }),
            }
        }
    }

    fn job(file_id: &str, to_agent: mpsc::Sender<HubMsg>) -> Job {
        Job::uncancellable(
            SlotId(2),
            7,
            Source::Telegram {
                file: Attachment {
                    kind: FileKind::Voice,
                    file_id: file_id.into(),
                    name: None,
                    size: None,
                },
            },
            "words".into(),
            [("message_id".to_owned(), "5".to_owned())].into(),
            to_agent,
        )
    }

    #[tokio::test]
    async fn a_file_goes_to_the_agent_as_a_start_and_its_chunks() {
        let bytes: Vec<u8> = (0..files::CHUNK * 2 + 3).map(|n| (n % 7) as u8).collect();
        let fetch = OneFile {
            bytes: bytes.clone(),
            calls: Mutex::new(0),
        };
        let (to_agent, mut from_hub) = mpsc::channel(64);
        let reading = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Some(msg) = from_hub.recv().await {
                got.push(msg);
            }
            got
        });
        let outcome = hand(&fetch, job("f", to_agent)).await;
        assert_eq!(
            outcome,
            Fetched::Handed {
                size: bytes.len() as u64
            }
        );
        let got = reading.await.unwrap();
        assert_eq!(got.len(), 4);
        assert_eq!(
            got[0],
            HubMsg::FileStart {
                transfer_id: 7,
                name: "voice.oga".into(),
                size: bytes.len() as u64,
                kind: FileKind::Voice,
                content: "words".into(),
                meta: [("message_id".to_owned(), "5".to_owned())].into(),
                front: false,
            }
        );
        let mut assembly = files::Assembly::new(bytes.len() as u64);
        for msg in &got[1..] {
            let HubMsg::FileChunk(chunk) = msg else {
                panic!("{msg:?}");
            };
            assembly.push(chunk).unwrap();
        }
        assert_eq!(assembly.into_bytes(), bytes);
    }

    #[tokio::test]
    async fn too_big_failed_and_closed_links_are_told_apart() {
        let fetch = OneFile {
            bytes: b"x".to_vec(),
            calls: Mutex::new(0),
        };
        let (to_agent, from_hub) = mpsc::channel(8);
        assert_eq!(
            hand(&fetch, job("big", to_agent.clone())).await,
            Fetched::TooBig
        );
        assert_eq!(
            hand(&fetch, job("gone", to_agent.clone())).await,
            Fetched::Failed
        );
        drop(from_hub);
        // A closed link is not downloaded for.
        let calls = *fetch.calls.lock().unwrap();
        assert_eq!(hand(&fetch, job("f", to_agent)).await, Fetched::LinkClosed);
        assert_eq!(*fetch.calls.lock().unwrap(), calls);
    }

    /// A job cancelled while it waited (its session generation ended,
    /// TASK-112) sends no frame at all.
    #[tokio::test]
    async fn a_cancelled_job_sends_nothing() {
        let fetch = OneFile {
            bytes: b"x".to_vec(),
            calls: Mutex::new(0),
        };
        let (to_agent, mut from_hub) = mpsc::channel(8);
        let cancelled = job("f", to_agent);
        cancelled
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(hand(&fetch, cancelled).await, Fetched::Cancelled);
        assert!(from_hub.try_recv().is_err(), "no frame went out");
    }

    /// A job cancelled mid-send (TASK-112 QA: the rebind came while its
    /// frames filled the link queue) stops at the next frame: the chunks
    /// that would complete the file are never queued.
    #[tokio::test]
    async fn a_job_cancelled_mid_send_sends_no_more_frames() {
        let bytes = vec![7u8; files::CHUNK * 4];
        let fetch = OneFile {
            bytes,
            calls: Mutex::new(0),
        };
        // Room for one frame: the worker is paced by the reading test.
        let (to_agent, mut from_hub) = mpsc::channel(1);
        let cancelled = job("f", to_agent);
        let flag = cancelled.cancel.clone();
        let handing = tokio::spawn(async move { hand(&fetch, cancelled).await });
        assert!(matches!(
            from_hub.recv().await,
            Some(HubMsg::FileStart { .. })
        ));
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        // A frame already past its check may still go out; the worker then
        // stops, and the file can never complete on the agent. The channel
        // is drained while the worker finishes: its last send may be
        // blocked on the full one-frame queue.
        let mut handing = handing;
        let mut chunks = 0;
        let outcome = loop {
            tokio::select! {
                outcome = &mut handing => break outcome.unwrap(),
                msg = from_hub.recv() => {
                    if msg.is_some() {
                        chunks += 1;
                    }
                }
            }
        };
        assert_eq!(outcome, Fetched::Cancelled);
        assert!(chunks < 4, "the file was not completed ({chunks} chunks)");
    }

    #[tokio::test]
    async fn a_named_file_keeps_its_name_and_a_slow_agent_holds_only_a_few_lines() {
        let bytes = vec![1u8; files::CHUNK * 10];
        let fetch = OneFile {
            bytes,
            calls: Mutex::new(0),
        };
        let (to_agent, mut from_hub) = mpsc::channel(64);
        let mut named = job("f", to_agent.clone());
        let Source::Telegram { file } = &mut named.source else {
            panic!("a telegram source");
        };
        file.name = Some("отчёт.pdf".into());
        let handing = tokio::spawn(async move { hand(&fetch, named).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // Nobody reads: at most AHEAD lines wait in the link queue.
        assert!(to_agent.max_capacity() - to_agent.capacity() <= files::AHEAD);
        let mut got = Vec::new();
        while got.len() < 11 {
            got.push(from_hub.recv().await.unwrap());
        }
        assert!(matches!(&got[0], HubMsg::FileStart { name, .. } if name == "отчёт.pdf"));
        assert!(matches!(handing.await.unwrap(), Fetched::Handed { .. }));
    }

    /// Fails the first `failures` downloads with `error`, then serves.
    struct Flaky {
        failures: Mutex<u32>,
        error: fn() -> ApiError,
    }

    impl Fetch for Flaky {
        async fn fetch(&self, _file_id: &str, _limit: u64) -> Result<Download, ApiError> {
            let mut failures = self.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err((self.error)());
            }
            Ok(Download {
                bytes: b"ok".to_vec(),
                path: None,
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_wait_or_a_telegram_outage_is_tried_again() {
        // Each case its own link: nobody reads it, so a case never waits
        // for room behind the lines of another.
        let mut links = Vec::new();
        let mut link = || {
            let (to_agent, from_hub) = mpsc::channel(64);
            links.push(from_hub);
            to_agent
        };
        let flood = Flaky {
            failures: Mutex::new(1),
            error: || ApiError::RetryAfter(std::time::Duration::from_secs(3)),
        };
        assert_eq!(
            hand(&flood, job("f", link())).await,
            Fetched::Handed { size: 2 }
        );
        let outage = Flaky {
            failures: Mutex::new(2),
            error: || ApiError::Telegram {
                code: 502,
                description: "Bad Gateway".into(),
            },
        };
        assert_eq!(
            hand(&outage, job("f", link())).await,
            Fetched::Handed { size: 2 }
        );
        // A refusal is final; so is an outage that does not end.
        let refusal = Flaky {
            failures: Mutex::new(1),
            error: || ApiError::Telegram {
                code: 400,
                description: "Bad Request: wrong file_id".into(),
            },
        };
        assert_eq!(hand(&refusal, job("f", link())).await, Fetched::Failed);
        let down = Flaky {
            failures: Mutex::new(u32::MAX),
            error: || ApiError::Telegram {
                code: 500,
                description: "Internal Server Error".into(),
            },
        };
        assert_eq!(hand(&down, job("f", link())).await, Fetched::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn physical_pause_defers_the_original_job_without_stalling_another() {
        struct Once(Mutex<Vec<(String, tokio::time::Instant)>>);
        impl Fetch for Once {
            async fn fetch(&self, id: &str, _: u64) -> Result<Download, ApiError> {
                let mut calls = self.0.lock().unwrap();
                calls.push((id.into(), tokio::time::Instant::now()));
                if calls.len() == 1 {
                    return Err(ApiError::RetryAfter(Duration::from_secs(33_264)));
                }
                Ok(Download {
                    bytes: vec![1],
                    path: None,
                })
            }
        }
        let fetch = Arc::new(Once(Mutex::new(Vec::new())));
        let (tx, rx) = mpsc::channel(4);
        let (link, _live) = mpsc::channel(64);
        let (done, mut completed) = mpsc::unbounded_channel();
        for (i, id) in ["slow", "ready"].into_iter().enumerate() {
            let mut j = job(id, link.clone());
            j.transfer_id = i as u64;
            tx.send(j).await.unwrap();
        }
        drop(tx);
        serve(fetch.clone(), rx, move |_, id, outcome| {
            done.send((id, outcome)).unwrap()
        })
        .await;
        let calls = fetch.0.lock().unwrap();
        assert_eq!(
            calls.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["slow", "ready", "slow"]
        );
        assert_eq!(calls[1].1, calls[0].1);
        assert!(calls[2].1 - calls[0].1 >= Duration::from_secs(33_264));
        for id in [1, 0] {
            assert_eq!(
                completed.try_recv().unwrap(),
                (id, Fetched::Handed { size: 1 })
            );
        }
    }
}
