use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use actix_ws::Session;
use common::{
    api_bindings::StreamServerMessage,
    ipc::{IpcSender, ServerIpcMessage},
    serialize_json,
};
use log::{debug, info, warn};
use tokio::{
    sync::{broadcast, RwLock},
    time::{sleep, timeout},
};

use crate::app::host::HostId;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_STREAMER_ID: AtomicU64 = AtomicU64::new(1);

/// After the last streamer of a host exits, the host session still counts as live for this long,
/// so an in-page restart (bitrate change) or a page refresh doesn't rerun session prep.
const HOST_SESSION_GRACE: Duration = Duration::from_secs(60);
const CANCEL_EVENT_CHANNEL_CAPACITY: usize = 64;
const SESSION_CANCEL_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

struct RegisteredStreamer {
    stop: IpcSender<ServerIpcMessage>,
    epoch: u64,
}

#[derive(Default)]
struct HostStreamers {
    streamers: HashMap<u64, RegisteredStreamer>,
    last_end: Option<Instant>,
    /// Bumped by CleanSession; streamers from an older epoch no longer keep the host session live.
    epoch: u64,
}

#[derive(Clone)]
pub struct StreamSessionRegistry {
    sessions: Arc<RwLock<HashMap<HostId, HashMap<u64, Session>>>>,
    /// Running streamer processes. Unlike `sessions` this outlives the WebSocket, which a proxy
    /// may close while the stream keeps running over WebRTC.
    streamers: Arc<RwLock<HashMap<HostId, HostStreamers>>>,
    /// Monotonically increasing sequence bumped on every `POST /host/cancel`.
    cancel_seq: Arc<AtomicU64>,
    /// Priority broadcast channel for immediate client redirect regardless of page/stream state.
    cancel_tx: broadcast::Sender<(u64, HostId)>,
    /// Latest cancel sequence per host so reconnecting clients never miss an event.
    host_cancel_seq: Arc<RwLock<HashMap<HostId, u64>>>,
    /// Hosts with an active `POST /host/cancel` teardown in progress.
    cancelling_hosts: Arc<RwLock<HashMap<HostId, usize>>>,
}

impl StreamSessionRegistry {
    pub fn new() -> Self {
        let (cancel_tx, _) = broadcast::channel(CANCEL_EVENT_CHANNEL_CAPACITY);
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            streamers: Arc::new(RwLock::new(HashMap::new())),
            cancel_seq: Arc::new(AtomicU64::new(0)),
            cancel_tx,
            host_cancel_seq: Arc::new(RwLock::new(HashMap::new())),
            cancelling_hosts: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn subscribe_cancellations(&self) -> broadcast::Receiver<(u64, HostId)> {
        self.cancel_tx.subscribe()
    }

    pub async fn current_cancel_seq(&self, host_id: Option<HostId>) -> u64 {
        match host_id {
            Some(host_id) => self
                .host_cancel_seq
                .read()
                .await
                .get(&host_id)
                .copied()
                .unwrap_or(0),
            None => self.cancel_seq.load(Ordering::Acquire),
        }
    }

    pub async fn is_cancelling(&self, host_id: Option<HostId>) -> bool {
        let cancelling = self.cancelling_hosts.read().await;
        match host_id {
            Some(host_id) => cancelling.get(&host_id).copied().unwrap_or(0) > 0,
            None => cancelling.values().any(|count| *count > 0),
        }
    }

    pub async fn begin_host_cancel(&self, host_id: HostId) -> HostCancelGuard {
        let mut cancelling = self.cancelling_hosts.write().await;
        *cancelling.entry(host_id).or_insert(0) += 1;
        HostCancelGuard {
            registry: self.clone(),
            host_id,
        }
    }

    async fn end_host_cancel(&self, host_id: HostId) {
        let mut cancelling = self.cancelling_hosts.write().await;
        if let Some(count) = cancelling.get_mut(&host_id) {
            if *count <= 1 {
                cancelling.remove(&host_id);
            } else {
                *count -= 1;
            }
        }
    }

    /// Returns `(streamer id, epoch)` for `unregister_streamer`.
    pub async fn register_streamer(
        &self,
        host_id: HostId,
        stop: IpcSender<ServerIpcMessage>,
    ) -> (u64, u64) {
        let id = NEXT_STREAMER_ID.fetch_add(1, Ordering::Relaxed);
        let mut streamers = self.streamers.write().await;
        let host = streamers.entry(host_id).or_default();
        let epoch = host.epoch;
        host.streamers.insert(id, RegisteredStreamer { stop, epoch });
        (id, epoch)
    }

    pub async fn unregister_streamer(&self, host_id: HostId, id: u64, epoch: u64) {
        let mut streamers = self.streamers.write().await;
        let Some(host) = streamers.get_mut(&host_id) else {
            return;
        };
        host.streamers.remove(&id);
        if host.epoch == epoch {
            host.last_end = Some(Instant::now());
        }
    }

    /// True while a streamer of the current epoch runs for this host, or one ended recently.
    pub async fn host_session_live(&self, host_id: HostId) -> bool {
        let streamers = self.streamers.read().await;
        let Some(host) = streamers.get(&host_id) else {
            return false;
        };
        host.streamers.values().any(|streamer| streamer.epoch == host.epoch)
            || host
                .last_end
                .is_some_and(|last_end| last_end.elapsed() < HOST_SESSION_GRACE)
    }

    /// CleanSession: the next stream start for this host must run session prep again.
    pub async fn reset_host(&self, host_id: HostId) {
        let mut streamers = self.streamers.write().await;
        let host = streamers.entry(host_id).or_default();
        host.epoch += 1;
        host.last_end = None;
    }

    /// Ask every running streamer of this host to stop and wait until they exit or `wait` passes.
    /// Returns how many streamers were asked to stop.
    pub async fn stop_streamers(&self, host_id: HostId, wait: Duration) -> usize {
        let targets: Vec<(u64, IpcSender<ServerIpcMessage>)> = {
            let streamers = self.streamers.read().await;
            let Some(host) = streamers.get(&host_id) else {
                return 0;
            };
            host.streamers
                .iter()
                .map(|(id, streamer)| (*id, streamer.stop.clone()))
                .collect()
        };
        if targets.is_empty() {
            return 0;
        }

        info!(
            "[Stream]: stopping {} running streamer(s) for host {host_id:?}",
            targets.len()
        );
        let deadline = Instant::now() + wait;
        let ids: Vec<u64> = targets.iter().map(|(id, _)| *id).collect();
        for (_, mut stop) in targets {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if timeout(remaining, stop.send(ServerIpcMessage::Stop)).await.is_err() {
                break;
            }
        }

        loop {
            let still_running = {
                let streamers = self.streamers.read().await;
                streamers
                    .get(&host_id)
                    .is_some_and(|host| ids.iter().any(|id| host.streamers.contains_key(id)))
            };
            if !still_running {
                break;
            }
            if Instant::now() >= deadline {
                warn!(
                    "[Stream]: previous streamer(s) for host {host_id:?} still running after {wait:?}, continuing"
                );
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        ids.len()
    }

    pub async fn register(&self, host_id: HostId, session: Session) -> u64 {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        self.sessions
            .write()
            .await
            .entry(host_id)
            .or_default()
            .insert(id, session);
        id
    }

    pub async fn unregister(&self, host_id: HostId, session_id: u64) {
        let mut sessions = self.sessions.write().await;
        if let Some(host_sessions) = sessions.get_mut(&host_id) {
            host_sessions.remove(&session_id);
            if host_sessions.is_empty() {
                sessions.remove(&host_id);
            }
        }
    }

    /// Notify every connected watcher and open stream WebSocket for this host immediately.
    pub async fn cancel_host(&self, host_id: HostId) {
        let seq = self.cancel_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.host_cancel_seq.write().await.insert(host_id, seq);

        // Broadcast first so every open browser tab (streaming or not) redirects immediately.
        let watcher_count = self.cancel_tx.send((seq, host_id)).unwrap_or(0);

        let host_sessions = {
            let mut sessions = self.sessions.write().await;
            sessions.remove(&host_id)
        };

        let stream_count = host_sessions.as_ref().map_or(0, HashMap::len);
        debug!(
            "[CancelSession]: notifying {watcher_count} event watcher(s) and {stream_count} stream client(s) for host {host_id:?} (seq={seq})"
        );

        let Some(host_sessions) = host_sessions else {
            return;
        };

        let payload = serialize_json(&StreamServerMessage::SessionCancelled);
        for (_, mut session) in host_sessions {
            let payload = payload.clone();
            tokio::spawn(async move {
                if let Some(json) = payload {
                    let _ = timeout(SESSION_CANCEL_CLOSE_TIMEOUT, session.text(json)).await;
                }
                let _ = timeout(SESSION_CANCEL_CLOSE_TIMEOUT, session.close(None)).await;
            });
        }
    }
}

impl Default for StreamSessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub struct HostCancelGuard {
    registry: StreamSessionRegistry,
    host_id: HostId,
}

impl Drop for HostCancelGuard {
    fn drop(&mut self) {
        let registry = self.registry.clone();
        let host_id = self.host_id;
        tokio::spawn(async move {
            registry.end_host_cancel(host_id).await;
        });
    }
}

pub struct StreamSessionGuard {
    registry: StreamSessionRegistry,
    host_id: HostId,
    session_id: u64,
}

impl StreamSessionGuard {
    pub fn new(registry: StreamSessionRegistry, host_id: HostId, session_id: u64) -> Self {
        Self {
            registry,
            host_id,
            session_id,
        }
    }
}

impl Drop for StreamSessionGuard {
    fn drop(&mut self) {
        let registry = self.registry.clone();
        let host_id = self.host_id;
        let session_id = self.session_id;
        tokio::spawn(async move {
            registry.unregister(host_id, session_id).await;
        });
    }
}
