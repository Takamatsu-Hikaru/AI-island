//! Keep every state transition, but avoid rendering intermediate progress in a burst.
use crate::{model::IslandSnapshot, store::IslandStore};
use chrono::Utc;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc};

/// Single-slot dirty signal. The first change wakes an idle worker immediately.
/// While busy, ordinary updates share a snapshot per interval. Waits and direct
/// user actions bypass this interval. No timer runs while the island is idle.
#[derive(Clone)]
pub struct SnapshotFeed {
    store: Arc<Mutex<IslandStore>>,
    frames: broadcast::Sender<Arc<IslandSnapshot>>,
    dirty: mpsc::Sender<()>,
}

impl SnapshotFeed {
    pub(crate) fn new(store: Arc<Mutex<IslandStore>>) -> Self {
        let (frames, _) = broadcast::channel(1);
        let (dirty, mut requests) = mpsc::channel(1);
        let source = store.clone();
        let output = frames.clone();
        tokio::spawn(async move {
            while requests.recv().await.is_some() {
                Self::send_latest(&source, &output);
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        });
        Self {
            store,
            frames,
            dirty,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<IslandSnapshot>> {
        self.frames.subscribe()
    }

    pub(crate) fn changed(&self, urgent: bool) {
        if urgent {
            self.publish();
        } else {
            // Full means a refresh is already pending. No event data lives here.
            let _ = self.dirty.try_send(());
        }
    }

    pub(crate) fn publish(&self) -> Arc<IslandSnapshot> {
        Self::send_latest(&self.store, &self.frames)
    }

    fn send_latest(
        store: &Mutex<IslandStore>,
        frames: &broadcast::Sender<Arc<IslandSnapshot>>,
    ) -> Arc<IslandSnapshot> {
        // Publish in store order, so a delayed progress frame cannot replace a wait.
        let mut guard = store.lock().unwrap();
        let snapshot = Arc::new(guard.snapshot(Utc::now(), true));
        let _ = frames.send(snapshot.clone());
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AttentionEvent;
    use serde_json::json;
    use tokio::sync::broadcast::error::TryRecvError;

    #[tokio::test]
    async fn burst_coalesces_but_a_wait_does_not_need_a_timer_tick() {
        let root = tempfile::tempdir().unwrap();
        let mut store = IslandStore::load(root.path().into(), 0).unwrap();
        store
            .register_project(
                serde_json::from_value(json!({"path":root.path(),"name":"probe"})).unwrap(),
            )
            .unwrap();
        let source = Arc::new(Mutex::new(store));
        let feed = SnapshotFeed::new(source.clone());
        let mut updates = feed.subscribe();
        let apply = |mode: &str| {
            let event: AttentionEvent = serde_json::from_value(json!({
                "source":"cli","harness":"claude","session_id":"probe",
                "mode":mode,"cwd":root.path(),
            }))
            .unwrap();
            assert!(source.lock().unwrap().apply_event(event));
            feed.changed(mode == "wait");
        };
        // A single-thread runtime makes this burst deterministic. No yield yet.
        for _ in 0..384 {
            apply("hop");
        }
        assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
        apply("wait");
        let first = updates.try_recv().unwrap();
        assert_eq!(first.alert.as_ref().unwrap().session_id, "probe");
        // Previously queued progress must be built from the current state.
        let next = tokio::time::timeout(Duration::from_secs(2), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(next.alert.is_some());
        apply("sleep");
        let last = tokio::time::timeout(Duration::from_secs(2), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(last.alert.is_none());
        assert_eq!(
            last.projects[0].agents[0].mode,
            crate::model::AgentMode::Sleep
        );
        assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn slow_view_catches_up_in_one_read_and_receivers_share_the_frame() {
        let tmp = tempfile::tempdir().unwrap();
        let store = IslandStore::load(tmp.path().into(), 0).unwrap();
        let feed = SnapshotFeed::new(Arc::new(Mutex::new(store)));
        let mut slow = feed.subscribe();
        for _ in 0..128 {
            feed.publish();
        }
        let mut fresh = feed.subscribe();
        let latest = feed.publish();
        assert!(matches!(
            slow.recv().await,
            Err(broadcast::error::RecvError::Lagged(128))
        ));
        assert!(Arc::ptr_eq(&slow.recv().await.unwrap(), &latest));
        assert!(Arc::ptr_eq(&fresh.recv().await.unwrap(), &latest));
    }
}
