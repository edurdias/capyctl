mod support;
use axum::{body::Body, http::Request};
use futures::StreamExt;
use keystone_management::{read_only_router, ManagementCredentials, StoreSnapshotSource};
use keystone_store::Store;
use std::sync::Arc;
use tower::ServiceExt;

const MANAGEMENT: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";

use keystone_testkit::fixture;

#[tokio::test]
async fn unarmed_stop_writer_events_replay_to_sse_without_cleanup_epoch() {
    let source = fixture::owned_source().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stop.sqlite3");
    std::fs::copy(source.dir.path().join("srv.sqlite3"), &path).unwrap();
    let writer = Store::open(&path).unwrap();
    let session = writer.begin_coordinator_session().unwrap();
    writer
        .accept_start(&session, &source.fence, 1800, 10000)
        .unwrap();
    let cursor = writer.snapshot().unwrap().cursor.to_string();
    let stop = writer
        .accept_ordinary_stop_command(
            &session,
            "owner",
            &source.fence.deployment_id,
            1,
            "stop",
            1900,
            10000,
        )
        .unwrap();
    writer
        .complete_unarmed_stop(&session, &stop.step_id)
        .unwrap();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(
            Store::open(&path).unwrap(),
        ))),
    );
    let response = app
        .oneshot(
            request(&format!("/management/v1/events?after={cursor}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    for (kind, transition) in [
        ("ordinary_unarmed_stop_accepted", "unarmed_stop_accepted"),
        ("ordinary_unarmed_stop_completed", "unarmed_stop_completed"),
    ] {
        let frame = next(&mut body).await;
        assert!(frame.contains(&format!("event: {kind}\n")), "{frame}");
        assert!(
            frame.contains(&format!("\"transition\":\"{transition}\"")),
            "{frame}"
        );
        assert!(
            frame.contains(&format!("\"operation_id\":\"{}\"", stop.operation_id)),
            "{frame}"
        );
        assert!(frame.contains("\"committed_epoch\":null"), "{frame}");
    }
    writer.begin_coordinator_session().unwrap();
    assert!(next(&mut body)
        .await
        .contains("event: coordinator_session_started\n"));
}

#[tokio::test]
async fn expired_unarmed_writer_event_replays_and_stream_continues() {
    let source = fixture::owned_source().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("expiry.sqlite3");
    std::fs::copy(source.dir.path().join("srv.sqlite3"), &path).unwrap();
    let writer = Store::open(&path).unwrap();
    let session = writer.begin_coordinator_session().unwrap();
    let accepted = writer
        .accept_start(&session, &source.fence, 1800, 1900)
        .unwrap();
    let cursor = writer.snapshot().unwrap().cursor.to_string();
    writer
        .expire_unarmed_initialize(&session, &accepted.step_id, 1900)
        .unwrap();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(
            Store::open(&path).unwrap(),
        ))),
    );
    let response = app
        .oneshot(
            request(&format!("/management/v1/events?after={cursor}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    let first = next(&mut body).await;
    assert!(
        first.contains("event: initialize_expired_unarmed\n"),
        "{first}"
    );
    assert!(first.contains(&format!("\"operation_id\":\"{}\"", accepted.operation_id)));
    assert!(first.contains("\"transition\":\"expired_unarmed\""));
    assert!(first.contains("\"committed_epoch\":null"));
    writer.begin_coordinator_session().unwrap();
    let second = next(&mut body).await;
    assert!(
        second.contains("event: coordinator_session_started\n"),
        "{second}"
    );
}

#[tokio::test]
async fn authenticated_replay_recovers_write_after_snapshot_and_follows_live() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let writer = Store::open(&path).unwrap();
    let cursor = writer.snapshot().unwrap().cursor.to_string();
    writer.begin_coordinator_session().unwrap();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(
            Store::open(&path).unwrap(),
        ))),
    );
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/management/v1/events?after={cursor}"))
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body().into_data_stream();
    let first = next(&mut body).await;
    assert!(first.contains("event: coordinator_session_started\n"));
    assert!(first.contains(&format!("id: {}:1\n", cursor.split(':').next().unwrap())));
    assert!(first.contains("\"api_version\":\"1\""));
    assert!(first.contains("\"session_epoch\":\"1\""));
    writer.begin_coordinator_session().unwrap();
    let second = next(&mut body).await;
    assert!(second.contains("\"session_epoch\":\"2\""));
}

async fn next(body: &mut axum::body::BodyDataStream) -> String {
    String::from_utf8(
        tokio::time::timeout(std::time::Duration::from_secs(3), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn request(uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .uri(uri)
        .header("authorization", format!("Bearer {MANAGEMENT}"))
}

use keystone_management::{
    events::{EventSource, EventStreamOptions},
    read_only_router_with_event_options, SnapshotSource, SnapshotUnavailable,
};
use keystone_store::events::{EventCursor, EventPage, EventReadError, ManagementEvent};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
const INCARNATION: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
type ReadFn = dyn Fn(Option<&str>, usize) -> Result<EventPage, EventReadError> + Send + Sync;
struct Fake {
    calls: AtomicUsize,
    read: Box<ReadFn>,
}
impl SnapshotSource for Fake {
    fn snapshot(&self) -> Result<keystone_store::snapshot::Snapshot, SnapshotUnavailable> {
        Err(SnapshotUnavailable)
    }
}
impl EventSource for Fake {
    fn events_after(&self, after: Option<&str>, limit: usize) -> Result<EventPage, EventReadError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.read)(after, limit)
    }
}
fn fake(
    read: impl Fn(Option<&str>, usize) -> Result<EventPage, EventReadError> + Send + Sync + 'static,
) -> Arc<Fake> {
    Arc::new(Fake {
        calls: AtomicUsize::new(0),
        read: Box::new(read),
    })
}
fn event(sequence: i64) -> ManagementEvent {
    ManagementEvent {
        cursor: EventCursor {
            incarnation: INCARNATION.into(),
            sequence,
        },
        recorded_at_ms: i64::MAX,
        kind: "coordinator_session_started".into(),
        deployment_id: None,
        operation_id: None,
        payload_json: format!("{{\"version\":\"1\",\"session_epoch\":{sequence}}}"),
    }
}
fn page(events: Vec<ManagementEvent>, high: i64) -> EventPage {
    EventPage {
        events,
        high_water: EventCursor {
            incarnation: INCARNATION.into(),
            sequence: high,
        },
    }
}
fn options() -> EventStreamOptions {
    EventStreamOptions {
        max_streams: 1,
        page_size: 1,
        channel_capacity: 1,
        poll_interval: Duration::from_millis(10),
        heartbeat_interval: Duration::from_millis(30),
        send_timeout: Duration::from_millis(50),
        lifetime: Duration::from_secs(2),
        ..EventStreamOptions::default()
    }
}
fn fake_app(source: Arc<Fake>, options: EventStreamOptions) -> axum::Router {
    support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router_with_event_options(source, options).unwrap(),
    )
}

/// Opens event streams until one answers `status`. A stream slot is released
/// by the task that held it, so a slow runner frees it a little later than a
/// fast one; a slot that is never released times out.
async fn until_status(app: &axum::Router, status: u16) -> axum::response::Response {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = app
                .clone()
                .oneshot(
                    request("/management/v1/events")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == status {
                return response;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no event stream answered {status}"))
}

/// Waits until the source has not been read for 100 ms.
async fn until_quiet(source: &Fake) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let calls = source.calls.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            if source.calls.load(Ordering::SeqCst) == calls {
                return;
            }
        }
    })
    .await
    .expect("the source is still polled");
}

#[tokio::test]
async fn authentication_and_syntax_validation_precede_all_provider_work() {
    let source = fake(|_, _| panic!("provider must not be called"));
    let app = fake_app(source.clone(), options());
    for key in [None, Some(INFERENCE), Some("bad")] {
        let mut builder = Request::builder().uri("/management/v1/events?after=bad");
        if let Some(key) = key {
            builder = builder.header("authorization", format!("Bearer {key}"));
        }
        assert_eq!(
            app.clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            401
        );
    }
    assert_eq!(
        app.oneshot(
            request("/management/v1/events?after=bad")
                .body(Body::empty())
                .unwrap()
        )
        .await
        .unwrap()
        .status(),
        400
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pagination_never_skips_to_high_water_and_heartbeat_has_no_cursor() {
    let source = fake(|after, limit| {
        assert_eq!(limit, 1);
        match after {
            None => Ok(page(vec![event(1)], 3)),
            Some(s) if s.ends_with(":1") => Ok(page(vec![event(2)], 3)),
            Some(s) if s.ends_with(":2") => Ok(page(vec![event(3)], 3)),
            Some(s) if s.ends_with(":3") => Ok(page(vec![], 3)),
            _ => panic!("unexpected cursor"),
        }
    });
    let response = fake_app(source, options())
        .oneshot(
            request("/management/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut body = response.into_body().into_data_stream();
    for n in 1..=3 {
        let text = next(&mut body).await;
        assert!(text.contains(&format!("id: {INCARNATION}:{n}\n")), "{text}");
        assert!(text.contains("\"recorded_at_ms\":\"9223372036854775807\""));
    }
    assert_eq!(next(&mut body).await, ": heartbeat\n\n");
}

#[tokio::test]
async fn hostile_unknown_duplicate_and_oversized_payloads_fail_before_headers() {
    for payload in [
        r#"{"version":"1","session_epoch":1,"prompt":"secret"}"#.to_string(),
        r#"{"version":"1","session_epoch":1,"session_epoch":2}"#.into(),
        r#"{"version":"1","session_epoch":"/secret/path"}"#.into(),
        r#"{"version":"1","session_epoch":-1}"#.into(),
        "x".repeat(16 * 1024 + 1),
    ] {
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.payload_json = payload.clone();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 500);
        let text = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!text.contains("secret"));
        assert!(text.contains("\"code\":\"internal\""));
    }
    // T21: role-log transport diagnostics never enter the web event projection.
    for kind in [
        "future_event",
        "coordinator_session_started\ninjected",
        "inference_forward_failed",
    ] {
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = kind.into();
            Ok(page(vec![e], 1))
        });
        assert_eq!(
            fake_app(source, options())
                .oneshot(
                    request("/management/v1/events")
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            500
        );
    }
}

// T62: even a damaged journal cannot export a fingerprint or a secret through
// a public field of a key audit event.
#[tokio::test]
async fn inference_key_audit_rejects_private_fields_before_streaming() {
    let kind = "inference_key_created";
    for field in ["fingerprint", "key_id", "name", "actor", "action"] {
        let (mut payload, _, _) = store_shaped(kind);
        let secret = format!("inference_{}", "a".repeat(64));
        payload[field] = serde_json::json!(secret);
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = kind.into();
            e.payload_json = payload.to_string();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 500);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(!std::str::from_utf8(&body).unwrap().contains(&secret));
    }
}

#[tokio::test]
async fn terminal_expiry_and_corruption_are_explicit_without_advancing_cursor() {
    for expired in [true, false] {
        let source = fake(move |after, _| {
            if after.is_none() {
                Ok(page(vec![event(1)], 1))
            } else if expired {
                Err(EventReadError::ExpiredCursor)
            } else {
                let mut e = event(2);
                e.payload_json = "secret".into();
                Ok(page(vec![e], 2))
            }
        });
        let mut body = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_body()
            .into_data_stream();
        assert!(next(&mut body).await.contains("id:"));
        let terminal = next(&mut body).await;
        assert!(terminal.contains("event: management_stream_error\n"));
        assert!(terminal.contains(if expired {
            "cursor_expired"
        } else {
            "internal"
        }));
        assert!(!terminal.contains("id:"));
        assert!(!terminal.contains("secret"));
        assert!(body.next().await.is_none());
    }
}

#[tokio::test]
async fn slow_clients_disconnect_without_success_or_unsent_cursor_and_release_capacity() {
    let source = fake(|after, _| {
        let sequence = after
            .map(|s| s.split_once(':').unwrap().1.parse::<i64>().unwrap())
            .unwrap_or(0)
            + 1;
        Ok(page(vec![event(sequence)], sequence))
    });
    let app = fake_app(source.clone(), options());
    let response = app
        .clone()
        .oneshot(
            request("/management/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(source.calls.load(Ordering::SeqCst) <= 2);
    until_status(&app, 200).await;
    let mut body = response.into_body().into_data_stream();
    assert!(next(&mut body)
        .await
        .contains(&format!("id: {INCARNATION}:1")));
    assert!(body.next().await.is_none());
}

#[tokio::test]
async fn dropping_body_stops_polling_and_releases_stream_slot() {
    let source = fake(|_, _| Ok(page(vec![], 0)));
    let app = fake_app(source.clone(), options());
    let response = app
        .clone()
        .oneshot(
            request("/management/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        429
    );
    drop(response);
    until_quiet(&source).await;
    until_status(&app, 200).await;
}

#[tokio::test]
async fn finite_lifetime_closes_idle_stream_and_releases_capacity() {
    let source = fake(|_, _| Ok(page(vec![], 0)));
    let mut config = options();
    config.lifetime = Duration::from_millis(40);
    config.heartbeat_interval = Duration::from_secs(1);
    let app = fake_app(source, config);
    let first = app
        .clone()
        .oneshot(
            request("/management/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    until_status(&app, 200).await;
    let mut body = first.into_body().into_data_stream();
    assert!(body.next().await.is_none());
}

#[tokio::test]
async fn dropped_streams_do_not_cancel_accepted_reads_or_release_global_worker_permits() {
    use std::sync::Condvar;
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let completed = Arc::new(AtomicUsize::new(0));
    let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let source = fake({
        let release = release.clone();
        let completed = completed.clone();
        move |after, _| {
            if after.is_none() {
                return Ok(page(vec![event(1)], 1));
            }
            entered.send(()).unwrap();
            let mut unlocked = release.0.lock().unwrap();
            while !*unlocked {
                unlocked = release.1.wait(unlocked).unwrap();
            }
            completed.fetch_add(1, Ordering::SeqCst);
            Ok(page(vec![], 1))
        }
    });
    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }
    }
    let release_on_exit = Release(release);
    let app = fake_app(source, options());
    for _ in 0..2 {
        let response = until_status(&app, 200).await;
        tokio::time::timeout(Duration::from_secs(10), arrivals.recv())
            .await
            .unwrap()
            .unwrap();
        drop(response);
    }
    for uri in ["/management/v1/events", "/management/v1/snapshot"] {
        let response = app
            .clone()
            .oneshot(request(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 429);
    }
    assert_eq!(completed.load(Ordering::SeqCst), 0);
    drop(release_on_exit);
    tokio::time::timeout(Duration::from_secs(10), async {
        while completed.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The read permits drop just after the reads return.
    until_status(&app, 200).await;
}

#[tokio::test]
async fn cancelled_preflight_retains_workers_and_sanitizes_provider_failure() {
    use std::sync::Condvar;
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let source = fake({
        let release = release.clone();
        move |_, _| {
            entered.send(()).unwrap();
            let mut unlocked = release.0.lock().unwrap();
            while !*unlocked {
                unlocked = release.1.wait(unlocked).unwrap();
            }
            Err(EventReadError::Sql(rusqlite::Error::InvalidParameterName(
                "/secret/token".into(),
            )))
        }
    });
    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }
    }
    let release_on_exit = Release(release);
    let mut config = options();
    config.max_streams = 3;
    let app = fake_app(source, config);
    for _ in 0..2 {
        let task = tokio::spawn(
            app.clone().oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            ),
        );
        tokio::time::timeout(Duration::from_secs(10), arrivals.recv())
            .await
            .unwrap()
            .unwrap();
        task.abort();
        let _ = task.await;
    }
    assert_eq!(
        app.clone()
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        429
    );
    drop(release_on_exit);
    let response = until_status(&app, 500).await;
    let text = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!text.contains("secret"));
}

#[tokio::test]
async fn initialize_lifecycle_events_enforce_transition_and_commit_epoch() {
    for (kind, transition) in [
        ("initialize_accepted", "accepted"),
        ("initialize_armed", "armed"),
        ("owned_launch_associated", "owned_launch_associated"),
        ("ready_committed", "ready"),
        ("initialize_uncertain", "uncertain"),
        ("initialize_expired_unarmed", "expired_unarmed"),
        ("ordinary_cleanup_accepted", "cleanup_accepted"),
        ("ordinary_cleanup_armed", "cleanup_armed"),
        ("ordinary_cleanup_completed", "cleanup_completed"),
        // SPEC §6 / G1: a launch released against gone evidence, whether proven
        // locally or by a remote host's settlement, commits a new epoch.
        ("initialize_failed_released", "launch_failed"),
        // T10: a stopped initialization commits the same verified release epoch.
        ("initialize_stopped_released", "launch_stopped"),
    ] {
        for corruption in 0..4 {
            let source = fake(move |_, _| {
                let mut e = event(1);
                e.kind = kind.into();
                e.operation_id = Some(INCARNATION.into());
                e.deployment_id = Some(INCARNATION.into());
                let ready = matches!(
                    transition,
                    "ready" | "cleanup_completed" | "launch_failed" | "launch_stopped"
                );
                let epoch = if corruption == 3 {
                    serde_json::json!(0)
                } else if ready ^ (corruption == 2) {
                    serde_json::json!(u64::MAX)
                } else {
                    serde_json::Value::Null
                };
                e.payload_json = serde_json::json!({
                    "version":"1", "transition": if corruption == 1 { "wrong" } else { transition },
                    "operation_id":INCARNATION, "deployment_id":INCARNATION,
                    "step_id":INCARNATION, "session_epoch":1, "committed_epoch":epoch
                })
                .to_string();
                Ok(page(vec![e], 1))
            });
            let response = fake_app(source, options())
                .oneshot(
                    request("/management/v1/events")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if corruption == 0 { 200 } else { 500 },
                "{kind}, corruption {corruption}"
            );
            if corruption == 0 {
                let mut body = response.into_body().into_data_stream();
                let text = next(&mut body).await;
                assert!(text.contains(&format!("event: {kind}\n")));
                let data = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                let json: serde_json::Value = serde_json::from_str(data).unwrap();
                assert_eq!(json["payload"]["transition"], transition);
                assert_eq!(
                    json["payload"]["committed_epoch"],
                    if matches!(
                        transition,
                        "ready" | "cleanup_completed" | "launch_failed" | "launch_stopped"
                    ) {
                        serde_json::json!("18446744073709551615")
                    } else {
                        serde_json::Value::Null
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn every_supported_kind_projects_only_known_fields_and_wide_integer_strings() {
    let cases = [
        (
            "managed_configuration_accepted",
            "operation_id,deployment_id,revision,generation,session_epoch",
        ),
        // SPEC §6.3 (W6).
        (
            "deployment_deleted",
            "operation_id,deployment_id,revision,session_epoch",
        ),
        (
            "host_resource_policy_bootstrapped",
            "revision,ledger_epoch,session_epoch",
        ),
        (
            "host_resource_policy_updated",
            "operation_id,previous_revision,current_revision,ledger_epoch,session_epoch",
        ),
        // ADR 0019: a generated policy replaced for a changed machine shape.
        (
            "host_resource_policy_migrated",
            "previous_revision,current_revision,ledger_epoch,session_epoch",
        ),
    ];
    for (kind, fields) in cases {
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = kind.into();
            let mut payload = serde_json::json!({"version":"1"});
            for field in fields.split(',') {
                payload[field] = if field.ends_with("_id") {
                    serde_json::json!(INCARNATION)
                } else if matches!(field, "ledger_epoch" | "committed_epoch") {
                    serde_json::json!(u64::MAX)
                } else {
                    serde_json::json!(i64::MAX)
                };
            }
            e.operation_id = payload["operation_id"].as_str().map(str::to_owned);
            e.deployment_id = payload["deployment_id"].as_str().map(str::to_owned);
            e.payload_json = payload.to_string();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{kind}");
        let mut body = response.into_body().into_data_stream();
        let text = next(&mut body).await;
        assert!(text.contains(&format!("event: {kind}\n")));
        let data = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(json["api_version"], "1");
        assert_eq!(json["recorded_at_ms"], "9223372036854775807");
        assert_eq!(
            json["payload"].as_object().unwrap().len(),
            fields.split(',').count()
        );
        for field in fields.split(',').filter(|field| !field.ends_with("_id")) {
            assert_eq!(
                json["payload"][field],
                if matches!(field, "ledger_epoch" | "committed_epoch") {
                    "18446744073709551615"
                } else {
                    "9223372036854775807"
                }
            );
        }
    }
}

// T26 T33 (SPEC §16.5, ADR 0025 §1, #275): the journaled replacement limits
// and current observed capacity must survive the management event projection.
#[tokio::test]
async fn policy_memory_changes_project_exact_bytes_to_event_stream() {
    let f = fixture::fixture_with(|_, host| {
        host["resource_policy"]["domains"]["unified"]["managed_limit"] =
            serde_json::json!("117596853000B");
        host["resource_policy"]["domains"]["unified"]["free_reserve"] =
            serde_json::json!("13066317000B");
    });
    let cursor = f.store.snapshot().unwrap().cursor.to_string();
    let mut controls = f.store.resource_policy("lab").unwrap().unwrap().controls;
    controls.domains.get_mut("unified").unwrap().managed_limit = 117_596_642_850;
    controls.domains.get_mut("unified").unwrap().free_reserve = 13_066_293_650;
    let mut observed = f.observations.clone();
    observed[0].capacity_bytes = 130_662_936_576;
    observed[0].available_bytes = 130_662_936_576;
    f.store
        .update_resource_policy(
            &f.session, "owner", "lab", 1, "reboot", &controls, &observed, 1000,
        )
        .unwrap();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(
            Store::open(&f._dir.path().join("ordinary.db")).unwrap(),
        ))),
    );
    let response = app
        .oneshot(
            request(&format!("/management/v1/events?after={cursor}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    let frame = next(&mut body).await;
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(
        json["payload"]["memory_changes"][0],
        serde_json::json!({
            "domain": "unified",
            "observed_capacity_bytes": "130662936576",
            "previous_managed_limit_bytes": "117596853000",
            "previous_free_reserve_bytes": "13066317000",
            "managed_limit_bytes": "117596642850",
            "free_reserve_bytes": "13066293650"
        })
    );
}

// T26 T37: the added structured evidence keeps the event API closed and
// bounded; malformed byte values or domain records fail before SSE headers.
#[tokio::test]
async fn policy_memory_changes_reject_corruption_and_keep_valid_domain_names() {
    for corruption in 0..8 {
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = "host_resource_policy_updated".into();
            let (mut payload, deployment, operation) = store_shaped(&e.kind);
            let mut change = serde_json::json!({
                "domain":"unified", "observed_capacity_bytes":100,
                "previous_managed_limit_bytes":80, "previous_free_reserve_bytes":20,
                "managed_limit_bytes":79, "free_reserve_bytes":20
            });
            match corruption {
                0 => change["managed_limit_bytes"] = serde_json::json!(-1),
                1 => change["unexpected"] = serde_json::json!(1),
                2 => {
                    change.as_object_mut().unwrap().remove("free_reserve_bytes");
                }
                3 => change["domain"] = serde_json::json!(""),
                4 => change["observed_capacity_bytes"] = serde_json::json!(u64::MAX),
                7 => change["domain"] = serde_json::json!("d".repeat(300)),
                _ => {}
            }
            payload["memory_changes"] = match corruption {
                5 => serde_json::json!([change.clone(), change]),
                6 => change,
                _ => serde_json::json!([change]),
            };
            e.deployment_id = deployment;
            e.operation_id = operation;
            e.payload_json = payload.to_string();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if corruption == 7 { 200 } else { 500 },
            "corruption {corruption}"
        );
    }
}

#[tokio::test]
async fn page_count_bytes_order_and_identity_corruption_fail_before_headers() {
    for case in 0..5 {
        let source = fake(move |_, _| {
            let mut e = event(1);
            match case {
                0 => return Ok(page(vec![e.clone(), e], 1)),
                1 => e.cursor.sequence = 2,
                2 => e.cursor.incarnation = "00000000000000000000000000".into(),
                3 => e.operation_id = Some("/secret".into()),
                _ => (),
            }
            Ok(page(vec![e], 1))
        });
        let mut config = options();
        if case == 4 {
            config.page_bytes = 10;
        }
        assert_eq!(
            fake_app(source, config)
                .oneshot(
                    request("/management/v1/events")
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            500
        );
    }
}

#[tokio::test]
async fn null_required_revision_is_corruption() {
    let source = fake(|_, _| {
        let mut e = event(1);
        e.kind = "host_resource_policy_updated".into();
        e.operation_id = Some(INCARNATION.into());
        e.payload_json = serde_json::json!({"version":"1", "operation_id":INCARNATION, "previous_revision":null, "current_revision":1, "ledger_epoch":1, "session_epoch":1}).to_string();
        Ok(page(vec![e], 1))
    });
    assert_eq!(
        fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        500
    );
}

#[tokio::test]
async fn managed_configuration_projection_rejects_corrupt_or_expanded_payloads() {
    for case in 0..15 {
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = "managed_configuration_accepted".into();
            e.operation_id = Some(INCARNATION.into());
            e.deployment_id = Some(INCARNATION.into());
            let mut payload = serde_json::json!({"version":"1", "operation_id":INCARNATION,
                "deployment_id":INCARNATION,"revision":1,"generation":1,"session_epoch":i64::MAX});
            match case {
                0 => payload["version"] = serde_json::json!(1),
                1 => payload["session_epoch"] = serde_json::json!("1"),
                2 => payload["session_epoch"] = serde_json::json!(-1),
                3 => payload["session_epoch"] = serde_json::json!(u64::MAX),
                4 => payload["deployment_id"] = serde_json::json!("bad-id"),
                5 => {
                    payload.as_object_mut().unwrap().remove("revision");
                }
                6 => payload["step_id"] = serde_json::json!(INCARNATION),
                7 => payload["committed_epoch"] = serde_json::json!(1),
                8 => payload["deployment_id"] = serde_json::json!("x".repeat(16 * 1024)),
                9 => e.operation_id = Some("00000000000000000000000000".into()),
                10 => e.deployment_id = None,
                11 => payload["session_epoch"] = serde_json::Value::Null,
                _ => (),
            }
            e.payload_json = payload.to_string();
            match case {
                12 => e.payload_json = e.payload_json.replacen('{', "{\"session_epoch\":1,", 1),
                13 => e.payload_json.push_str(" trailing"),
                14 => e.payload_json = "[".into(),
                _ => (),
            }
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 500, "corruption case {case}");
    }
}

#[tokio::test]
async fn malformed_duplicate_and_disagreeing_cursors_and_methods_fail_closed() {
    let store = Store::open_in_memory().unwrap();
    let cursor = store.snapshot().unwrap().cursor.to_string();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(store))),
    );
    for query in [
        "after=bad".to_string(),
        "extra=1".into(),
        "after=%GG".into(),
        "after=%FF".into(),
        format!("after={cursor}&after={cursor}"),
        format!("after={cursor}&"),
        format!("after={}1", "x".repeat(100)),
        format!("after={}:1", cursor.split(':').next().unwrap()),
    ] {
        let response = app
            .clone()
            .oneshot(
                request(&format!("/management/v1/events?{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{query}");
    }
    for builder in [
        request("/management/v1/events")
            .header("last-event-id", &cursor)
            .header("last-event-id", &cursor),
        request(&format!("/management/v1/events?after={cursor}"))
            .header("last-event-id", "00000000000000000000000000:0"),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            400
        );
    }
    for method in ["POST", "HEAD", "OPTIONS"] {
        assert_eq!(
            app.clone()
                .oneshot(
                    request("/management/v1/events")
                        .method(method)
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            405
        );
    }
}

#[tokio::test]
async fn real_store_retention_and_incarnation_require_resnapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let store = Store::open(&path).unwrap();
    let cursor = store.snapshot().unwrap().cursor.to_string();
    store.begin_coordinator_session().unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE management_events SET recorded_at_ms=0", [])
        .unwrap();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(store))),
    );
    for cursor in [cursor, "00000000000000000000000000:0".into()] {
        let response = app
            .clone()
            .oneshot(
                request("/management/v1/events")
                    .header("last-event-id", cursor)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 410);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["api_version"], "1");
        assert_eq!(json["error"]["code"], "cursor_expired");
        assert_eq!(json["error"]["details"]["resnapshot_required"], true);
    }
}

/// Every kind the store's `EventMetadata::kind` can write, read from its
/// source so a new kind without a projection fails here rather than as a
/// `/events` 500 in production.
fn store_event_kinds() -> Vec<String> {
    let source = include_str!("../../keystone-store/src/events.rs");
    let start = source.find("fn kind(&self)").expect("EventMetadata::kind");
    let end = start + source[start..].find("fn identifiers").expect("identifiers");
    source[start..end]
        .split("=> \"")
        .skip(1)
        .map(|rest| rest[..rest.find('"').unwrap()].to_owned())
        .collect()
}

/// A payload shaped as the store serializes `kind`, with its columns.
fn store_shaped(kind: &str) -> (serde_json::Value, Option<String>, Option<String>) {
    const DEP: &str = "01BX5ZZKBKACTAV9WEVGEMMVRZ";
    const OP: &str = "01BX5ZZKBKACTAV9WEVGEMMVS0";
    const STEP: &str = "01BX5ZZKBKACTAV9WEVGEMMVS1";
    let step = |transition: &str, committed: Option<u64>| {
        serde_json::json!({"version":"1","transition":transition,"operation_id":OP,
            "deployment_id":DEP,"step_id":STEP,"session_epoch":3,"committed_epoch":committed})
    };
    let ids = (Some(DEP.to_owned()), Some(OP.to_owned()));
    let (payload, (deployment, operation)) = match kind {
        // T61 / ADR 0046: the atomic actor link survives a missing outcome.
        "operation_command_accepted" => (
            serde_json::json!({"version":"1","principal_id":format!("desktop:{STEP}"),
                "operation_id":OP,"deployment_id":DEP}),
            ids,
        ),
        // T61 / ADR 0046: named-grant activity is admin-visible and records
        // a request separately from acceptance or refusal.
        "desktop_action_requested" | "desktop_action_accepted" | "desktop_action_refused" => {
            let accepted = kind == "desktop_action_accepted";
            (
                serde_json::json!({
                    "version":"1","grant_id":STEP,"grant_name":"desktop operator",
                    "deployment_id":DEP,"instance_index":null,"action":"delete",
                    "idempotency_key":"desktop-delete",
                    "outcome":kind.strip_prefix("desktop_action_").unwrap(),
                    "operation_id":if accepted { Some(OP) } else { None },
                }),
                (Some(DEP.to_owned()), accepted.then(|| OP.to_owned())),
            )
        }
        "coordinator_session_started" => (
            serde_json::json!({"version":"1","session_epoch":1}),
            (None, None),
        ),
        "managed_configuration_accepted" => (
            serde_json::json!({"version":"1","operation_id":OP,
            "deployment_id":DEP,"revision":1,"generation":1,"session_epoch":1}),
            ids,
        ),
        "deployment_deleted" => (
            serde_json::json!({"version":"1","operation_id":OP,
            "deployment_id":DEP,"revision":2,"session_epoch":1}),
            ids,
        ),
        "host_resource_policy_bootstrapped" => (
            serde_json::json!({"version":"1","revision":1,
            "ledger_epoch":1,"session_epoch":1}),
            (None, None),
        ),
        "host_resource_policy_updated" => (
            serde_json::json!({"version":"1","operation_id":OP,
            "previous_revision":1,"current_revision":2,"ledger_epoch":2,"session_epoch":1}),
            (None, Some(OP.to_owned())),
        ),
        "host_resource_policy_migrated" => (
            serde_json::json!({"version":"1","previous_revision":1,
            "current_revision":2,"ledger_epoch":2,"session_epoch":1}),
            (None, None),
        ),
        "installation_drift_flagged" => (
            serde_json::json!({"version":"1","host_id":"host-a",
            "installation":"sglang-main","registered_digest":"sha256:aa","observed_digest":"unmeasured"}),
            (None, None),
        ),
        "inference_key_created" | "inference_key_revoked" => (
            serde_json::json!({"version":"1","key_id":"ik_01BX5ZZKBKACTAV9WEVGEMMVS2","name":"writer","actor":"administrator","action":if kind == "inference_key_created" {"create"} else {"revoke"}}),
            (None, None),
        ),
        "host_revoked" => (
            serde_json::json!({"version":"1","host_id":"01BX5ZZKBKACTAV9WEVGEMMVS2",
            "host_name":"host-a"}),
            (None, None),
        ),
        "host_recovery_invited" => (
            serde_json::json!({"version":"1","host_id":"01BX5ZZKBKACTAV9WEVGEMMVS2",
            "host_name":"host-a","expires_unix":1790000900}),
            (None, None),
        ),
        "host_recovered" => (
            serde_json::json!({"version":"1","host_id":"01BX5ZZKBKACTAV9WEVGEMMVS2",
            "host_name":"host-a"}),
            (None, None),
        ),
        "host_drain_intent_expired" => (
            serde_json::json!({"version":"1","host_id":"host-a",
            "drain_key":"01BX5ZZKBKACTAV9WEVGEMMVS3","deadline_ms":900000}),
            (None, None),
        ),
        "request_cancellation_acknowledged" => (
            serde_json::json!({"version":"1","deployment_id":DEP,
            "binding_id":"01BX5ZZKBKACTAV9WEVGEMMVS4","count":1,
            "receipt":"the engine's own counters read no running and no waiting request after the client hung up"}),
            (Some(DEP.to_owned()), None),
        ),
        "lmcache_off" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"instance_index":0,
            "generation":3,"binding_id":"01BX5ZZKBKACTAV9WEVGEMMVS4","host_id":"host-a",
            "reason":"host_off","detail":"turned off on this host"}),
            (Some(DEP.to_owned()), None),
        ),
        "lmcache_server_exited" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"instance_index":0,
            "generation":3,"binding_id":"01BX5ZZKBKACTAV9WEVGEMMVS4","host_id":"host-a",
            "detail":"the LMCache server exited"}),
            (Some(DEP.to_owned()), None),
        ),
        // T45 (ADR 0034 §3a, §6): a `lmcache: required` launch outside the
        // certified set.
        "lmcache_uncertified" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"instance_index":0,
            "generation":3,"binding_id":"01BX5ZZKBKACTAV9WEVGEMMVS4","host_id":"host-a",
            "detail":"vLLM 0.32.0 / qwen3 / NVIDIA GB10 / deep is not in the qualified table"}),
            (Some(DEP.to_owned()), None),
        ),
        // T45 (ADR 0034 §4): an automatic pool short of one full context.
        "lmcache_pool_short" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"instance_index":0,
            "generation":3,"binding_id":"01BX5ZZKBKACTAV9WEVGEMMVS4","host_id":"host-a",
            "detail":"the LMCache pool (12 GiB) keeps about 55,900 tokens after eviction; \
            one full context of 65,536 tokens needs 15 GiB: raise host_kv_limit or set lmcache_pool"}),
            (Some(DEP.to_owned()), None),
        ),
        "instance_restarted_for_held_requests" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"operation_id":OP,
            "instance_index":0,"generation":3,"count":32}),
            ids.clone(),
        ),
        // T47 T37 EM4 (ADR 0036 §6, SPEC §14): restart verdicts expose
        // the measurement and baseline identity, never a vector or input.
        "embedding_canary_checked" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"operation_id":OP,
            "instance_index":0,"generation":3,"incarnation":"launch-current",
            "reference_generation":1,"reference_incarnation":"launch-reference",
            "probe_kind":"embedding","probe_version":1,"reference_dimension":2,
            "observed_dimension":2,"relative_distance":0.001,"tolerance":0.02,"verdict":"pass"}),
            ids.clone(),
        ),
        // T46 T37 (ADR 0035 §1a): `auto` chose another N on these GPUs.
        "topology_auto_changed" => (
            serde_json::json!({"version":"1","deployment_id":DEP,"instance_index":0,
            "generation":3,"host_id":"host-a","previous_tensor_parallel":1,
            "tensor_parallel":2,"devices":["gpu0","gpu1"]}),
            (Some(DEP.to_owned()), None),
        ),
        k if k.starts_with("switch_") => (
            serde_json::json!({"version":"1","phase":&k["switch_".len()..],
            "switch_id":"sw-1","target_deployment":DEP,"host":"host-a",
            "victims":[format!("{OP}/0")],"detail":"planned on host-a"}),
            (Some(DEP.to_owned()), None),
        ),
        "ready_committed" => (step("ready", Some(4)), ids),
        "initialize_failed_released" => (step("launch_failed", Some(4)), ids),
        "initialize_stopped_released" => (step("launch_stopped", Some(4)), ids),
        "ordinary_cleanup_completed" => (step("cleanup_completed", Some(4)), ids),
        "parked_committed" => (step("parked", Some(4)), ids),
        "restored_committed" => (step("restored", Some(4)), ids),
        "park_refused" | "restore_refused" => (step(kind, Some(4)), ids),
        "residency_cancelled" => (step("cancelled", None), ids),
        k => {
            let transition = k
                .strip_prefix("initialize_")
                .or_else(|| k.strip_prefix("ordinary_"))
                .unwrap_or(k);
            let transition = if k == "owned_launch_associated" {
                k
            } else {
                transition
            };
            let transition = if k.starts_with("ordinary_cleanup_") {
                k.strip_prefix("ordinary_").unwrap()
            } else {
                transition
            };
            (step(transition, None), ids)
        }
    };
    (payload, deployment, operation)
}

// T37 (SPEC §14): the management API's required operations include events.
// Every kind the store can journal projects; an unprojected kind would turn
// `/management/v1/events` into a 500 for as long as that event is retained.
#[tokio::test]
async fn every_store_event_kind_projects_through_the_events_stream() {
    let kinds = store_event_kinds();
    assert!(kinds.len() >= 30, "{kinds:?}");
    for kind in kinds {
        let (payload, deployment, operation) = store_shaped(&kind);
        let owned = kind.clone();
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = owned.clone();
            e.payload_json = payload.to_string();
            e.deployment_id = deployment.clone();
            e.operation_id = operation.clone();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{kind}");
        let text = next(&mut response.into_body().into_data_stream()).await;
        assert!(text.contains(&format!("event: {kind}\n")), "{kind}: {text}");
    }
}

// T47 T37 EM4 (ADR 0036 §6, SPEC §14): pass and fail measurements replay
// with closed fields. A dimension mismatch has no defined distance; malformed
// measurements, unknown verdicts and vector/input/credential fields are refused.
#[tokio::test]
async fn embedding_canary_events_project_their_closed_measurements() {
    for (changes, expected) in [
        (serde_json::json!({}), 200),
        (
            serde_json::json!({"verdict":"fail","relative_distance":0.3}),
            200,
        ),
        (
            serde_json::json!({"verdict":"fail","relative_distance":null,"observed_dimension":3}),
            200,
        ),
        (
            serde_json::json!({"relative_distance":0.0,"tolerance":0.0}),
            200,
        ),
        (serde_json::json!({"verdict":"unknown"}), 500),
        (serde_json::json!({"relative_distance":-0.1}), 500),
        (serde_json::json!({"relative_distance":"0.001"}), 500),
        (serde_json::json!({"relative_distance":[]}), 500),
        (serde_json::json!({"tolerance":-0.02}), 500),
        (serde_json::json!({"tolerance":null}), 500),
        (serde_json::json!({"tolerance":"0.02"}), 500),
        (serde_json::json!({"engine_key":MANAGEMENT}), 500),
        (serde_json::json!({"vector":[1.0,0.0]}), 500),
        (serde_json::json!({"input":"private input"}), 500),
    ] {
        let (mut payload, deployment, operation) = store_shaped("embedding_canary_checked");
        payload["generation"] = serde_json::json!(9_007_199_254_740_993_i64);
        for (field, value) in changes.as_object().unwrap() {
            payload[field.as_str()] = value.clone();
        }
        let expected_payload = payload.clone();
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = "embedding_canary_checked".into();
            e.payload_json = payload.to_string();
            e.deployment_id = deployment.clone();
            e.operation_id = operation.clone();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{changes}");
        let text = next(&mut response.into_body().into_data_stream()).await;
        assert!(!text.contains(MANAGEMENT));
        assert!(!text.contains("private input"));
        if expected == 200 {
            let data = text
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            let projected: serde_json::Value = serde_json::from_str(data).unwrap();
            let payload = &projected["payload"];
            assert_eq!(
                projected["deployment_id"],
                expected_payload["deployment_id"]
            );
            assert_eq!(projected["operation_id"], expected_payload["operation_id"]);
            assert_eq!(payload["verdict"], expected_payload["verdict"]);
            assert_eq!(
                payload["relative_distance"],
                expected_payload["relative_distance"]
            );
            assert_eq!(payload["tolerance"], expected_payload["tolerance"]);
            assert_eq!(payload["generation"], "9007199254740993");
            assert_eq!(payload["reference_generation"], "1");
            assert_eq!(payload["reference_incarnation"], "launch-reference");
            assert_eq!(payload["incarnation"], "launch-current");
            assert_eq!(payload["probe_kind"], "embedding");
            assert_eq!(payload["probe_version"], "1");
            assert_eq!(payload["reference_dimension"], "2");
            assert_eq!(
                payload["observed_dimension"],
                expected_payload["observed_dimension"].to_string()
            );
            assert!(payload.get("vector").is_none());
            assert!(payload.get("input").is_none());
        }
    }
}

// T52 T37 / ADR 0014 A25: denominator changes retain exact bytes through
// the closed event stream; historical accepted events omit this field.
#[tokio::test]
async fn fixed_share_total_changes_project_exact_bytes_and_reject_corruption() {
    for change in [
        serde_json::json!({"previous_total_bytes": 130_663_170_048i64,
                          "total_bytes": 130_662_936_576i64}),
        serde_json::json!({"previous_total_bytes": 0, "total_bytes": 1}),
        serde_json::json!({"previous_total_bytes": 1, "total_bytes": 1}),
        serde_json::json!({"previous_total_bytes": 1, "total_bytes": 2, "extra": 3}),
        serde_json::Value::Null,
    ] {
        let valid = change["previous_total_bytes"] == 130_663_170_048i64;
        let (mut payload, deployment, operation) = store_shaped("managed_configuration_accepted");
        payload["memory_share_total_change"] = change;
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = "managed_configuration_accepted".into();
            e.payload_json = payload.to_string();
            e.deployment_id = deployment.clone();
            e.operation_id = operation.clone();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if valid {
            assert_eq!(response.status(), 200);
            let frame = next(&mut response.into_body().into_data_stream()).await;
            assert!(
                frame.contains("\"previous_total_bytes\":\"130663170048\""),
                "{frame}"
            );
            assert!(
                frame.contains("\"total_bytes\":\"130662936576\""),
                "{frame}"
            );
        } else {
            assert_eq!(response.status(), 500);
        }
    }
}

// T45 T37 (ADR 0033 §§3, 8, 9, 14): `lmcache_off` and `lmcache_server_exited`
// recorded by the store reach `/management/v1/events` with their closed
// fields, associated with the deployment; a launch's repeated `lmcache_off`
// is one event.
#[tokio::test]
async fn lmcache_events_recorded_by_the_store_project_through_the_stream() {
    use keystone_config::lmcache::LmcacheOffReason;
    const DEP: &str = "01BX5ZZKBKACTAV9WEVGEMMVRZ";
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("events.sqlite")).unwrap();
    let launch = keystone_store::events::LmcacheLaunch {
        deployment_id: DEP,
        instance_index: 1,
        generation: 3,
        binding_id: "01BX5ZZKBKACTAV9WEVGEMMVS4",
        host_id: "host-a",
    };
    assert!(store
        .record_lmcache_off(
            &launch,
            LmcacheOffReason::ParkUnqualified,
            "not qualified with deep park on 0.32.0 / qwen3 / GB10"
        )
        .unwrap());
    assert!(!store
        .record_lmcache_off(&launch, LmcacheOffReason::ParkUnqualified, "again")
        .unwrap());
    store
        .record_lmcache_server_exited(&launch, "exited with status 1")
        .unwrap();
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        read_only_router(Arc::new(StoreSnapshotSource::new(store))),
    );
    let response = app
        .oneshot(
            request("/management/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    let data = |frame: &str| -> serde_json::Value {
        let line = frame
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        serde_json::from_str(line).unwrap()
    };
    let frame = next(&mut body).await;
    assert!(frame.contains("event: lmcache_off\n"), "{frame}");
    let off = data(&frame);
    assert_eq!(off["deployment_id"], DEP, "{off}");
    assert_eq!(
        off["payload"],
        serde_json::json!({"deployment_id": DEP, "instance_index": "1", "generation": "3",
            "binding_id": "01BX5ZZKBKACTAV9WEVGEMMVS4", "host_id": "host-a",
            "reason": "park_unqualified",
            "detail": "not qualified with deep park on 0.32.0 / qwen3 / GB10"}),
    );
    let frame = next(&mut body).await;
    assert!(frame.contains("event: lmcache_server_exited\n"), "{frame}");
    let exited = data(&frame);
    assert_eq!(exited["payload"]["detail"], "exited with status 1");
    assert_eq!(exited["payload"]["instance_index"], "1");
}

// T45 (ADR 0033 §14): an `lmcache_off` whose reason is not one of the closed
// reasons is corruption, as any field outside its schema is; the shaped one
// projects.
#[tokio::test]
async fn an_lmcache_off_with_an_unknown_reason_is_corruption() {
    for (reason, status) in [("host_off", 200), ("disk_full", 500)] {
        let (mut payload, deployment, operation) = store_shaped("lmcache_off");
        payload["reason"] = reason.into();
        let source = fake(move |_, _| {
            let mut e = event(1);
            e.kind = "lmcache_off".into();
            e.payload_json = payload.to_string();
            e.deployment_id = deployment.clone();
            e.operation_id = operation.clone();
            Ok(page(vec![e], 1))
        });
        let response = fake_app(source, options())
            .oneshot(
                request("/management/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{reason}");
    }
}

fn frame_fields(frame: &str) -> (String, String, String) {
    let field = |name: &str| {
        let prefix = format!("{name}: ");
        let mut lines = frame
            .lines()
            .filter_map(|l| l.strip_prefix(prefix.as_str()));
        let value = lines.next().unwrap_or_else(|| panic!("{name} in {frame}"));
        assert!(lines.next().is_none(), "one {name} in {frame}");
        value.to_owned()
    };
    (field("event"), field("id"), field("data"))
}

// T61 (ADR 0046 P4): the desktop view turns every durable event, a kind from a
// future store and a payload full of secrets included, into the same bare
// notification whose only datum is the ordinary cursor. The payload is never
// read, so a hostile or unprojectable one can neither leak nor fail the stream.
#[tokio::test]
async fn t61_desktop_view_emits_only_the_cursor_for_every_kind() {
    const SECRET: &str = "sk-desktop-secret-/etc/keystone/config.toml";
    let mut kinds = store_event_kinds();
    assert!(kinds.len() >= 30, "{kinds:?}");
    kinds.push("event_kind_from_a_future_store".into());
    kinds.push("../../etc/passwd\nevent: injected".into());
    let count = kinds.len() * 4 + 1;
    // One stream walks all kinds and payload variants. Rebuilding a migrated
    // session store for every event obscures this small projection test.
    let source = fake(move |after, limit| {
        let start = after.map_or(0, |cursor| {
            cursor.rsplit_once(':').unwrap().1.parse::<usize>().unwrap()
        });
        let events = (start..(start + limit).min(count)).map(|index| {
            let mut event = event((index + 1) as i64);
            if index == count - 1 {
                event.kind = "oversized_unknown_kind".into();
                event.payload_json = "x".repeat(4 * 1024 * 1024);
                return event;
            }
            let kind = &kinds[index / 4];
            event.kind = kind.clone();
            let (payload, deployment, operation) = match index % 4 {
                0 => {
                    let (payload, deployment, operation) = store_shaped(kind);
                    (payload.to_string(), deployment, operation)
                }
                1 => (
                    serde_json::json!({"version":"1","token":SECRET,"path":SECRET,"log":SECRET}).to_string(),
                    Some(SECRET.to_owned()), Some(SECRET.to_owned()),
                ),
                2 => (format!("not json {SECRET} {{{{"), None, None),
                _ => ("x".repeat(4096), None, None),
            };
            event.payload_json = payload;
            event.deployment_id = deployment;
            event.operation_id = operation;
            event
        }).collect();
        Ok(page(events, count as i64))
    });
    let mut bounds = options();
    bounds.page_size = 64;
    bounds.channel_capacity = 8;
    bounds.lifetime = Duration::from_secs(5);
    let response = fake_app(source, bounds)
        .oneshot(
            request("/management/v1/events?view=desktop")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut stream = response.into_body().into_data_stream();
    for sequence in 1..=count {
        let text = next(&mut stream).await;
        let (name, id, data) = frame_fields(&text);
        assert_eq!(name, "desktop_changed");
        assert_eq!(id, format!("{INCARNATION}:{sequence}"));
        assert_eq!(
            data,
            format!("{{\"api_version\":\"1\",\"cursor\":\"{INCARNATION}:{sequence}\"}}")
        );
        assert!(
            !text.contains("secret") && !text.contains("passwd") && !text.contains("injected"),
            "{text}"
        );
    }
}

// T61: the selector composes with the ordinary cursor rules in either query
// order and through Last-Event-ID; pages advance one cursor at a time and the
// quiet stream carries the same heartbeat as the raw one.
#[tokio::test]
async fn t61_desktop_view_resumes_pages_and_heartbeats_like_the_raw_stream() {
    let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let log = seen.clone();
    let source = fake(move |after, limit| {
        assert_eq!(limit, 1);
        log.lock().unwrap().push(after.map(str::to_owned));
        match after {
            Some(s) if s.ends_with(":1") => Ok(page(vec![event(2)], 3)),
            Some(s) if s.ends_with(":2") => Ok(page(vec![event(3)], 3)),
            Some(s) if s.ends_with(":3") => Ok(page(vec![], 3)),
            _ => panic!("unexpected cursor"),
        }
    });
    let app = fake_app(source, options());
    let first = format!("{INCARNATION}:1");
    for builder in [
        request(&format!("/management/v1/events?view=desktop&after={first}")),
        request(&format!("/management/v1/events?after={first}&view=desktop")),
        request("/management/v1/events?view=desktop").header("last-event-id", &first),
    ] {
        let response = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let mut body = response.into_body().into_data_stream();
        for n in 2..=3 {
            let (name, id, data) = frame_fields(&next(&mut body).await);
            assert_eq!(name, "desktop_changed");
            assert_eq!(id, format!("{INCARNATION}:{n}"));
            assert_eq!(
                data,
                format!("{{\"api_version\":\"1\",\"cursor\":\"{INCARNATION}:{n}\"}}")
            );
        }
        assert_eq!(next(&mut body).await, ": heartbeat\n\n");
        drop(body);
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].as_deref(), Some(first.as_str()));
    assert!(seen.iter().all(Option::is_some));
}

// T61: malformed selectors are refused before provider work with the existing
// cursor semantics; an unknown view is an invalid request, not a raw stream.
#[tokio::test]
async fn t61_desktop_view_selector_validation_precedes_provider_work() {
    let source = fake(|_, _| panic!("provider must not be called"));
    let app = fake_app(source.clone(), options());
    let good = format!("{INCARNATION}:1");
    for (query, code) in [
        ("view=desktop&after=bad".to_owned(), "invalid_cursor"),
        (
            format!("view=desktop&after={good}&after={good}"),
            "invalid_cursor",
        ),
        ("view=desktop&view=desktop".to_owned(), "invalid_cursor"),
        ("view=desktop&extra=1".to_owned(), "invalid_cursor"),
        ("view=desktop&".to_owned(), "invalid_cursor"),
        ("view".to_owned(), "invalid_cursor"),
        ("view=desktop&after=%GG".to_owned(), "invalid_cursor"),
        ("view=%FF".to_owned(), "invalid_cursor"),
        ("view=".to_owned(), "invalid_request"),
        ("view=raw".to_owned(), "invalid_request"),
        ("view=Desktop".to_owned(), "invalid_request"),
        ("view=desktop%20".to_owned(), "invalid_request"),
        (format!("view=operate&after={good}"), "invalid_request"),
    ] {
        let response = app
            .clone()
            .oneshot(
                request(&format!("/management/v1/events?{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{query}");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], code, "{query}: {body}");
    }
    for builder in [
        request("/management/v1/events?view=desktop")
            .header("last-event-id", &good)
            .header("last-event-id", &good),
        request(&format!("/management/v1/events?view=desktop&after={good}"))
            .header("last-event-id", format!("{INCARNATION}:2")),
        request("/management/v1/events?view=desktop").header("last-event-id", "bad"),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            400
        );
    }
    // Unauthenticated callers learn nothing about the selector.
    for uri in [
        "/management/v1/events?view=desktop",
        "/management/v1/events?view=bogus",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            401
        );
    }
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
}

// T61: the desktop view keeps the page limits and the cursor integrity checks
// of the raw one; corruption of ordering or identity fails before headers, and
// a provider failure is sanitized.
#[tokio::test]
async fn t61_desktop_view_keeps_cursor_integrity_and_limits() {
    for case in 0..4 {
        let source = fake(move |_, _| match case {
            0 => Ok(page(vec![event(2), event(2)], 2)),
            1 => Ok(page(vec![event(2), event(1)], 2)),
            2 => Ok(page(vec![event(3)], 2)),
            _ => {
                let mut wrong = event(1);
                wrong.cursor.incarnation = "01BX5ZZKBKACTAV9WEVGEMMVRZ".into();
                Ok(page(vec![wrong], 1))
            }
        });
        let mut wide = options();
        wide.page_size = 2;
        let response = fake_app(source, wide)
            .oneshot(
                request("/management/v1/events?view=desktop")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 500, "case {case}");
    }
    let source = fake(|_, _| Ok(page(vec![event(1), event(2)], 2)));
    let response = fake_app(source, options())
        .oneshot(
            request("/management/v1/events?view=desktop")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 500, "more events than the page size");
    for status in [410, 400] {
        let source = fake(move |_, _| {
            Err(if status == 410 {
                EventReadError::ExpiredCursor
            } else {
                EventReadError::FutureCursor
            })
        });
        let response = fake_app(source, options())
            .oneshot(
                request(&format!(
                    "/management/v1/events?view=desktop&after={INCARNATION}:1"
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
}

// T61: bytes are counted on the emitted notification alone, so a page whose raw
// projections would overflow `page_bytes` still streams, and a budget below one
// notification is refused.
#[tokio::test]
async fn t61_desktop_view_counts_only_the_emitted_event_bytes() {
    let big = "y".repeat(400);
    let source = fake(move |_, _| {
        let mut e = event(1);
        e.payload_json = format!("{{\"version\":\"1\",\"secret\":\"{big}\"}}");
        Ok(page(vec![e], 1))
    });
    let mut small = options();
    small.page_bytes = 200;
    let response = fake_app(source.clone(), small.clone())
        .oneshot(
            request("/management/v1/events?view=desktop")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let (name, _, data) = frame_fields(&next(&mut response.into_body().into_data_stream()).await);
    assert_eq!(name, "desktop_changed");
    assert!(!data.contains("yyyy"));
    small.page_bytes = 1;
    let response = fake_app(source, small)
        .oneshot(
            request("/management/v1/events?view=desktop")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
}

// T61: the raw stream is unchanged by the selector's existence.
#[tokio::test]
async fn t61_raw_stream_is_unchanged_without_the_desktop_view() {
    let source = fake(|_, _| Ok(page(vec![event(1)], 1)));
    let response = fake_app(source, options())
        .oneshot(
            request("/management/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let text = next(&mut response.into_body().into_data_stream()).await;
    assert!(
        text.contains("event: coordinator_session_started\n"),
        "{text}"
    );
    assert!(text.contains("\"session_epoch\":\"1\""), "{text}");
    assert!(!text.contains("desktop_changed"), "{text}");
}
