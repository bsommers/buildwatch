//! Live updates: the SSE stream of `model::Event`, and leases for pages in polling mode.
//!
//! Each open SSE stream holds a `Core::client_attached()` guard until the stream is dropped. A
//! page that cannot use SSE polls instead and sends `X-BW-Client: <random id>`; each id holds one
//! guard until it has not been seen for `LEASE_TTL`. Either way host polling pauses
//! `collector::CLIENT_IDLE` after the last page went away.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures::Stream;
use tokio::sync::{broadcast, watch};

use super::AppState;
use crate::collector::ClientGuard;
use crate::core::Core;
use crate::model::Event;

/// Header a polling page sends with its requests (8 to 64 of `[A-Za-z0-9_-]`).
pub const CLIENT_HEADER: &str = "x-bw-client";
/// A polling page counts as attached until it has not been seen for this long.
pub const LEASE_TTL: Duration = Duration::from_secs(30);
/// At most this many polling pages hold a guard at once.
const LEASES_MAX: usize = 64;

pub(crate) struct Leases {
    core: Arc<Core>,
    map: Mutex<HashMap<String, (ClientGuard, Instant)>>,
}

impl Leases {
    pub(crate) fn new(core: Arc<Core>) -> Self {
        Self {
            core,
            map: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (ClientGuard, Instant)>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record that client `id` was seen at `now` (attaching it if new).
    pub(crate) fn touch(&self, id: &str, now: Instant) {
        if !valid_client_id(id) {
            return;
        }
        self.reap(now);
        let mut map = self.lock();
        if let Some(e) = map.get_mut(id) {
            e.1 = now;
        } else if map.len() < LEASES_MAX {
            map.insert(id.to_owned(), (self.core.client_attached(), now));
        }
    }

    /// Drop leases not seen for `LEASE_TTL`.
    pub(crate) fn reap(&self, now: Instant) {
        self.lock()
            .retain(|_, (_, seen)| now.saturating_duration_since(*seen) < LEASE_TTL);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

fn valid_client_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Middleware: refresh the lease of a polling page.
pub(crate) async fn touch_lease(State(s): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(id) = req
        .headers()
        .get(CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        s.leases.touch(id, Instant::now());
    }
    next.run(req).await
}

/// Expire leases while no requests arrive; ends at shutdown.
pub(crate) async fn reap_loop(leases: Arc<Leases>, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    loop {
        tokio::select! {
            _ = tick.tick() => leases.reap(Instant::now()),
            r = shutdown.changed() => if r.is_err() || *shutdown.borrow() { break },
        }
    }
}

struct StreamState {
    rx: broadcast::Receiver<Event>,
    shutdown: watch::Receiver<bool>,
    _guard: ClientGuard,
    hello: bool,
}

/// `GET /api/events`: a `hello` event, then one unnamed event per `model::Event` (JSON), and a
/// `lagged` event when this stream fell behind (the page should re-fetch the snapshot).
pub(crate) async fn events(
    State(s): State<AppState>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let st = StreamState {
        rx: s.core.subscribe(),
        shutdown: s.shutdown.clone(),
        _guard: s.core.client_attached(),
        hello: true,
    };
    let stream = futures::stream::unfold(st, |mut st| async move {
        if st.hello {
            st.hello = false;
            return Some((Ok(SseEvent::default().event("hello").data("{}")), st));
        }
        let ev = next_event(&mut st).await?;
        Some((Ok(ev), st))
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn next_event(st: &mut StreamState) -> Option<SseEvent> {
    loop {
        if *st.shutdown.borrow() {
            return None;
        }
        tokio::select! {
            r = st.shutdown.changed() => {
                if r.is_err() {
                    return None;
                }
            }
            r = st.rx.recv() => {
                return match r {
                    Ok(ev) => serde_json::to_string(&ev)
                        .ok()
                        .map(|d| SseEvent::default().data(d)),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        Some(SseEvent::default().event("lagged").data(n.to_string()))
                    }
                    Err(broadcast::error::RecvError::Closed) => None,
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_ids() {
        assert!(valid_client_id("abcd1234"));
        assert!(valid_client_id(&"a".repeat(64)));
        for bad in ["", "short", "has space1", "semi;colon", &"a".repeat(65)] {
            assert!(!valid_client_id(bad), "{bad}");
        }
    }

    fn core() -> (tempfile::TempDir, Arc<Core>) {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::paths::Paths::new(dir.path().join("c"), dir.path().join("s"));
        let core = Core::new(
            crate::config::Config::default(),
            paths,
            Arc::new(crate::transport::FakeTransport::new()),
            Arc::new(crate::clock::ManualClock::new(crate::model::Timestamp(0))),
        )
        .unwrap();
        (dir, Arc::new(core))
    }

    #[test]
    fn leases_attach_once_and_expire() {
        let (_d, core) = core();
        let l = Leases::new(core.clone());
        let t0 = Instant::now();
        l.touch("client-aaaa", t0);
        l.touch("client-aaaa", t0 + Duration::from_secs(5));
        l.touch("bad id", t0);
        assert_eq!((l.len(), core.clients()), (1, 1));
        l.reap(t0 + Duration::from_secs(5) + LEASE_TTL - Duration::from_secs(1));
        assert_eq!(core.clients(), 1, "seen 29 s ago");
        l.reap(t0 + Duration::from_secs(5) + LEASE_TTL);
        assert_eq!((l.len(), core.clients()), (0, 0));
    }

    #[test]
    fn leases_are_capped() {
        let (_d, core) = core();
        let l = Leases::new(core.clone());
        let t0 = Instant::now();
        for i in 0..LEASES_MAX + 10 {
            l.touch(&format!("client-{i:04}"), t0);
        }
        assert_eq!(core.clients(), LEASES_MAX);
    }
}
