//! Release-mode, non-gating CPU-side snapshot probe. No user files or WebView required.
use island_core::model::AttentionEvent;
use island_core::server::start_daemon;
use serde_json::json;
use std::{hint::black_box, time::Instant};

fn measure(mut work: impl FnMut()) -> (f64, f64) {
    for _ in 0..64 {
        work();
    }
    let mut times = Vec::with_capacity(1300);
    for _ in 0..1300 {
        let start = Instant::now();
        work();
        times.push(start.elapsed().as_nanos() as f64 / 1000.);
    }
    times.sort_unstable_by(f64::total_cmp);
    (times[650], times[1235])
}

#[tokio::test]
#[ignore = "manual CPU benchmark, run in release mode with --nocapture"]
async fn snapshot_stages() {
    for count in [0, 19, 243] {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = start_daemon(tmp.path().into(), 0, None).await.unwrap();
        let h = &daemon.handle;
        let mut rx = h.tx.subscribe();
        {
            let mut store = h.store.lock().unwrap();
            for i in 0..13 {
                let name = format!("project-{i:02}");
                let path = tmp.path().join(&name);
                std::fs::create_dir(&path).unwrap();
                store
                    .register_project(
                        serde_json::from_value(json!({"path":path,"name":name})).unwrap(),
                    )
                    .unwrap();
            }
            for i in 0..count {
                for n in 0..3 {
                    let e: AttentionEvent = serde_json::from_value(json!({
                        "session_id":format!("thread-{i:03}"),
                        "cwd":tmp.path().join(format!("project-{:02}",i%13)),
                        "harness":"codex","source":"cli","mode":"hop",
                        "traj_text":format!("Running task {i}, step {n}")
                    }))
                    .unwrap();
                    assert!(store.apply_event(e));
                }
            }
        }
        let snap = h.snapshot();
        assert_eq!(snap.projects.len(), 13);
        assert_eq!(
            snap.projects.iter().map(|p| p.agents.len()).sum::<usize>(),
            count
        );
        assert!(snap
            .projects
            .iter()
            .flat_map(|p| &p.agents)
            .all(|a| a.traj.len() == 3));
        let bytes = serde_json::to_vec(&snap).unwrap().len();
        let build = measure(|| {
            black_box(h.snapshot());
        });
        let json = measure(|| {
            black_box(serde_json::to_vec(&snap).unwrap());
        });
        let pipeline = measure(|| {
            h.broadcast_now();
            let update = rx.try_recv().unwrap();
            black_box(serde_json::to_vec(&update as &island_core::model::IslandSnapshot).unwrap());
        });
        println!("rows={count} bytes={bytes} build_us={build:?} json_us={json:?} pipeline_us={pipeline:?}");
    }
}
