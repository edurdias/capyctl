//! T60 / ADR 0046 P2: fixtures and bounded subscription mechanisms.
use super::*;

fn fixture(name: &str) -> Value {
    let bytes: &[u8] = match name {
        "snapshot" => {
            include_bytes!("../../../../docs/design/fixtures/desktop-status/watch-snapshot.json")
        }
        "status" => {
            include_bytes!("../../../../docs/design/fixtures/desktop-status/watch-status.json")
        }
        "resync" => {
            include_bytes!("../../../../docs/design/fixtures/desktop-status/watch-resync.json")
        }
        "disconnected" => include_bytes!(
            "../../../../docs/design/fixtures/desktop-status/watch-disconnected.json"
        ),
        "heartbeat" => {
            include_bytes!("../../../../docs/design/fixtures/desktop-status/watch-heartbeat.json")
        }
        _ => panic!("unknown fixture"),
    };
    serde_json::from_slice(bytes).unwrap()
}

// T61 / ADR 0046 manage amendment: unknown additive verbs never grant authority.
#[test]
fn compatibility_ignores_unknown_string_actions() {
    let mut status = fixture("snapshot")["status"].clone();
    status["capabilities"]["actions"]
        .as_array_mut()
        .unwrap()
        .push("future_action".into());
    assert!(compatible(&status, true));
    assert!(!supported_action("future_action"));
    status["capabilities"]["actions"]
        .as_array_mut()
        .unwrap()
        .push(1.into());
    assert!(!compatible(&status, true));
}

// T60 / ADR 0046 P5: additive credential metadata is not required for reads.
#[test]
fn legacy_capability_metadata_remains_readable_without_grant_authority() {
    let mut status = fixture("snapshot")["status"].clone();
    let capabilities = status["capabilities"].as_object_mut().unwrap();
    for field in ["desktop_grants", "credential_kind", "grant_scope"] {
        capabilities.remove(field);
    }
    assert!(compatible(&status, true));
    let decoded: Status = serde_json::from_value(status).unwrap();
    assert!(!decoded.capabilities.desktop_grants);
    assert_eq!(decoded.capabilities.credential_kind, "unknown");
    assert!(decoded.capabilities.grant_scope.is_none());
}

#[test]
fn exact_five_record_fixture_shapes() {
    for kind in ["snapshot", "status", "resync", "disconnected", "heartbeat"] {
        let expected = fixture(kind);
        let cursor = expected["cursor"].as_str();
        let timestamp = expected["collected_at_ms"].as_i64().unwrap();
        let status: Option<Status> = expected
            .get("status")
            .map(|value| serde_json::from_value(value.clone()).unwrap());
        let record = match kind {
            "snapshot" | "status" => {
                Record::projection(status.as_ref().unwrap(), kind == "snapshot")
            }
            "resync" => {
                Failure::new("cursor_expired").record(cursor, timestamp, Duration::ZERO, false)
            }
            "disconnected" => {
                Failure::unavailable().record(cursor, timestamp, Duration::from_secs(1), false)
            }
            _ => Record::new(cursor, timestamp, Body::Heartbeat),
        };
        let bytes = record.encode(OutputFormat::Json).unwrap();
        assert_eq!(bytes.iter().filter(|&&byte| byte == b'\n').count(), 1);
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        let text = record.encode(OutputFormat::Text).unwrap();
        assert_eq!(text.iter().filter(|&&byte| byte == b'\n').count(), 1);
    }
}

#[test]
fn backoff_is_capped_respects_retry_after_and_resets() {
    let mut backoff = Backoff::default();
    let actual: Vec<u64> = (0..8)
        .map(|_| backoff.next(Duration::ZERO).as_secs())
        .collect();
    assert_eq!(actual, [1, 2, 5, 15, 60, 60, 60, 60]);
    assert_eq!(
        backoff.next(Duration::from_secs(120)),
        Duration::from_secs(120)
    );
    backoff.reset();
    assert_eq!(backoff.next(Duration::ZERO), Duration::from_secs(1));
}

#[test]
fn only_collection_time_is_ignored() {
    let mut a: Status = serde_json::from_value(fixture("snapshot")["status"].clone()).unwrap();
    let mut b = a.clone();
    b.collected_at_ms += 1;
    assert!(unchanged(&a, &b));
    b.cursor.push('0');
    assert!(!unchanged(&a, &b));
    // Use a full fixture to ensure age/source are not normalized away.
    let value: Value = serde_json::from_slice(include_bytes!(
        "../../../../docs/design/fixtures/desktop-status/serving.json"
    ))
    .unwrap();
    a = serde_json::from_value(value).unwrap();
    b = a.clone();
    b.hosts[0].domains[0].observation.age_ms = Some(40_000);
    assert!(!unchanged(&a, &b));
    b = a.clone();
    b.hosts[0].domains[0].observation.source = "host_report".into();
    assert!(!unchanged(&a, &b));
}

#[test]
fn capability_checks_fail_closed_and_accept_additive_fields() {
    let mut value = fixture("snapshot")["status"].clone();
    assert!(compatible(&value, true));
    value["future"] = serde_json::json!({"extra": true});
    assert!(compatible(&value, true));
    value["capabilities"]["watch"] = Value::Bool(false);
    assert!(!compatible(&value, true));
    assert!(compatible(&value, false));
    value["capabilities"]
        .as_object_mut()
        .unwrap()
        .remove("watch");
    assert!(!compatible(&value, false));
    value = fixture("snapshot")["status"].clone();
    value["api_version"] = Value::String("2".into());
    assert!(!compatible(&value, false));
}

#[test]
fn typed_refusals_stop_or_resnapshot_without_payload_disclosure() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::UPGRADE_REQUIRED,
    ] {
        let failure = Failure::http(status, true, Duration::from_secs(99));
        assert!(failure.stop);
        let encoded = failure
            .record(None, 1, Duration::ZERO, false)
            .encode(OutputFormat::Json)
            .unwrap();
        let value: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(value["kind"], "disconnected");
        assert_eq!(value["retry_after_ms"], 0);
        assert!(value["cursor"].is_null());
    }
    for status in [StatusCode::BAD_REQUEST, StatusCode::GONE] {
        assert!(Failure::http(status, true, Duration::ZERO).resnapshot);
    }
    let failure = Failure::http(StatusCode::TOO_MANY_REQUESTS, true, Duration::from_secs(7));
    assert_eq!(failure.code, "queue_full");
    assert!(!failure.stop);
    assert_eq!(failure.retry_after, Duration::from_secs(7));
    let failure = Failure::terminal("arbitrary credential-like diagnostic", true, false);
    assert_eq!(failure.code, "management_unavailable");
    assert!(failure.resnapshot);
    let permanent = Failure::terminal("internal", false, false);
    assert!(permanent.stop);
    assert!(!permanent.resnapshot);
    assert_eq!(permanent.code, "internal");
    let line = failure
        .record(None, 1, Duration::ZERO, false)
        .encode(OutputFormat::Json)
        .unwrap();
    assert!(!String::from_utf8(line).unwrap().contains("credential-like"));
}

// T61 / ADR 0046: a presented grant is not a browser sign-in. Only the words
// change; the wire code is the same closed `unauthenticated`.
#[test]
fn grant_unauthenticated_uses_grant_words_and_browser_words_stay_elsewhere() {
    let failure = Failure::http(StatusCode::UNAUTHORIZED, true, Duration::ZERO);
    let record = |grant| {
        let encoded = failure
            .record(None, 1, Duration::ZERO, grant)
            .encode(OutputFormat::Json)
            .unwrap();
        serde_json::from_slice::<Value>(&encoded).unwrap()
    };
    let (_, reason, action) =
        keystone_management::desktop::public_grant_refusal("unauthenticated").unwrap();
    let grant = record(true);
    assert_eq!(grant["code"], "unauthenticated");
    assert_eq!(grant["reason"], reason);
    assert_eq!(grant["action"], action);
    assert!(!grant["reason"].as_str().unwrap().contains("browser"));
    assert!(!grant["action"].as_str().unwrap().contains("open ui"));
    let browser = record(false);
    assert_eq!(browser["code"], "unauthenticated");
    assert_eq!(browser["reason"], "This browser is not signed in.");
    assert_eq!(
        browser["action"],
        "Run `keystone open ui` on the box and open the link it prints."
    );
    let error = failure.into_error(true);
    assert_eq!(error.code, "unauthenticated");
    assert_eq!(error.message, format!("{reason} {action}"));
    assert_eq!(error.exit_code(), crate::output::ExitCode::UNAUTHORIZED);
    assert_eq!(
        Failure::new("upgrade_needed").into_error(true).code,
        "unsupported_capability"
    );
}

// ADR 0046: numeric and HTTP-date forms share one bounded parser; garbage and
// a missing header are `None`, so no field is invented.
#[test]
fn retry_after_header_accepts_seconds_and_dates_without_exposing_raw_values() {
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    let headers = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
        headers
    };
    assert_eq!(retry_after_header(&HeaderMap::new()), None);
    assert_eq!(
        retry_after_header(&headers(" 7 ")),
        Some(Duration::from_secs(7))
    );
    assert_eq!(
        retry_after_header(&headers("18446744073709551615")),
        Some(Duration::from_secs(u64::MAX))
    );
    assert_eq!(
        retry_after_header(&headers("soon, private diagnostic")),
        None
    );
    assert_eq!(
        retry_after_header(&headers("Thu, 01 Jan 1970 00:00:00 GMT")),
        Some(Duration::ZERO)
    );
    let future = retry_after_header(&headers("Fri, 31 Dec 2100 23:59:59 GMT")).unwrap();
    assert!(future > Duration::from_secs(60 * 60 * 24 * 365));
}

#[test]
fn scheduler_has_one_dirty_bit_and_never_accumulates_work() {
    let now = Instant::now();
    let options = Options::default();
    let mut schedule = Schedule::new(now, options);
    assert_eq!(schedule.deadline(), now + Duration::from_secs(30));
    for _ in 0..10_000 {
        schedule.dirty = true;
    }
    assert_eq!(schedule.deadline(), now + Duration::from_secs(1));
    let started = now + Duration::from_secs(1);
    schedule.read_started(started);
    assert_eq!(schedule.deadline(), started + Duration::from_secs(30));
    schedule.dirty = true;
    assert_eq!(schedule.deadline(), started + Duration::from_secs(1));
}

#[tokio::test]
async fn scaled_idle_timer_and_burst_coalescing() {
    let options = Options {
        coalesce: Duration::from_millis(5),
        cached_poll: Duration::from_millis(30),
        ..Options::default()
    };
    let start = Instant::now();
    let mut schedule = Schedule::new(start, options);
    // An idle connection has no immediate timer tick or sampler callback.
    assert!(tokio::time::timeout(
        Duration::from_millis(2),
        tokio::time::sleep_until(schedule.deadline())
    )
    .await
    .is_err());
    for _ in 0..100 {
        schedule.dirty = true;
    }
    tokio::time::sleep_until(schedule.deadline()).await;
    assert!(start.elapsed() >= options.coalesce);
    schedule.read_started(Instant::now());
    assert!(!schedule.dirty);
    let idle_deadline = schedule.deadline();
    tokio::time::sleep_until(idle_deadline).await;
    assert!(Instant::now() >= idle_deadline);
    schedule.read_started(Instant::now());
    assert_eq!(
        schedule.deadline().duration_since(schedule.next_event_read),
        options.cached_poll - options.coalesce
    );
}

/// Real HTTP/SSE boundaries with scaled timing. The peer observes the resume
/// cursors and cancellation EOF; the pipe tests cover real output backpressure.
#[tokio::test]
async fn broker_snapshots_resyncs_coalesces_and_resumes_lifetime_cursor() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let snapshots = Arc::new(AtomicUsize::new(0));
    let streams = Arc::new(AtomicUsize::new(0));
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel::<()>();
    let terminal_tx = Arc::new(Mutex::new(Some(terminal_tx)));
    let terminal_rx = Arc::new(Mutex::new(Some(terminal_rx)));
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
    let closed_tx = Arc::new(Mutex::new(Some(closed_tx)));
    let server = {
        let snapshots = snapshots.clone();
        let streams = streams.clone();
        let paths = paths.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let snapshots = snapshots.clone();
                let streams = streams.clone();
                let paths = paths.clone();
                let terminal_tx = terminal_tx.clone();
                let terminal_rx = terminal_rx.clone();
                let ready_tx = ready_tx.clone();
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0; 1024];
                    while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                        let count = socket.read(&mut buffer).await.unwrap();
                        assert!(count > 0 && request.len() + count <= 8192);
                        request.extend_from_slice(&buffer[..count]);
                    }
                    let request = std::str::from_utf8(&request).unwrap();
                    let target = request.split_whitespace().nth(1).unwrap().to_owned();
                    paths.lock().unwrap().push(target.clone());
                    if target == "/desktop/status" {
                        let index = snapshots.fetch_add(1, Ordering::SeqCst);
                        let sequence = [12, 20, 23, 30][index];
                        let mut value = fixture("snapshot")["status"].clone();
                        // T61: typed broker decoding also tolerates additive verbs.
                        value["capabilities"]["actions"]
                            .as_array_mut()
                            .unwrap()
                            .push("future_action".into());
                        value["cursor"] = format!("01M5E0M1C4VQT1DXDZNMJ75NRN:{sequence}").into();
                        value["collected_at_ms"] = (1_800_000_000_000_i64 + index as i64).into();
                        let body = serde_json::to_vec(&value).unwrap();
                        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
                        socket.write_all(&body).await.unwrap();
                        if index == 2 {
                            let sender = terminal_tx.lock().unwrap().take().unwrap();
                            sender.send(()).unwrap();
                        }
                    } else {
                        let index = streams.fetch_add(1, Ordering::SeqCst);
                        if index == 0 {
                            socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                            return;
                        }
                        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
                        if index == 1 {
                            for sequence in 21..=23 {
                                let wire = format!("event: deployment_changed\r\nid: 01M5E0M1C4VQT1DXDZNMJ75NRN:{sequence}\r\ndata: private engine diagnostic\r\n\r\n");
                                for fragment in wire.as_bytes().chunks(7) {
                                    socket.write_all(fragment).await.unwrap();
                                }
                            }
                            let receiver = terminal_rx.lock().unwrap().take().unwrap();
                            receiver.await.unwrap();
                            socket.write_all(b"event: management_stream_error\ndata: {\"error\":{\"code\":\"cursor_expired\",\"resnapshot_required\":true,\"retryable\":false}}\n\n").await.unwrap();
                        } else if index == 2 {
                            socket
                                .write_all(b"id: 01M5E0M1C4VQT1DXDZNMJ75NRN:31\ndata: private\n\n")
                                .await
                                .unwrap();
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        } else {
                            let sender = ready_tx.lock().unwrap().take().unwrap();
                            sender.send(()).unwrap();
                            let count = socket.read(&mut buffer).await.unwrap();
                            assert_eq!(count, 0, "dropping broker must close upstream");
                            let sender = closed_tx.lock().unwrap().take().unwrap();
                            sender.send(()).unwrap();
                        }
                    }
                });
            }
        })
    };
    let file = tempfile::tempfile().unwrap();
    let mut output = output::Output::new(file.try_clone().unwrap().into()).unwrap();
    let management = Management {
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        endpoint: format!("http://{address}"),
        token: "private-test-credential".into(),
        grant: false,
    };
    let options = Options {
        coalesce: Duration::from_millis(50),
        cached_poll: Duration::from_millis(300),
        heartbeat: Duration::from_millis(100),
        lifetime: Duration::from_millis(15),
    };
    {
        let run = broker(
            &management,
            Some("01M5E0M1C4VQT1DXDZNMJ75NRN:11"),
            &mut output,
            OutputFormat::Json,
            options,
        );
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("broker ended unexpectedly: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(2), ready_rx) => result.unwrap().unwrap(),
        }
    }
    output.finish_started().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), closed_rx)
        .await
        .unwrap()
        .unwrap();
    server.abort();
    assert_eq!(snapshots.load(Ordering::SeqCst), 4);
    assert_eq!(streams.load(Ordering::SeqCst), 4);
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file;
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = String::new();
    file.read_to_string(&mut bytes).unwrap();
    let records: Vec<Value> = bytes
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .map(|record| record["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["snapshot", "resync", "snapshot", "status", "resync", "snapshot"]
    );
    assert_eq!(records[1]["cursor"], "01M5E0M1C4VQT1DXDZNMJ75NRN:12");
    assert!(bytes.ends_with('\n'));
    assert!(!bytes.contains("private engine diagnostic"));
    assert!(!bytes.contains("private-test-credential"));
    let afters: Vec<String> = paths
        .lock()
        .unwrap()
        .iter()
        .filter(|path| path.starts_with("/events"))
        .map(|path| {
            reqwest::Url::parse(&format!("http://local{path}"))
                .unwrap()
                .query_pairs()
                .find(|(key, _)| key == "after")
                .unwrap()
                .1
                .into_owned()
        })
        .collect();
    assert_eq!(
        afters,
        [11, 20, 30, 31].map(|sequence| format!("01M5E0M1C4VQT1DXDZNMJ75NRN:{sequence}"))
    );
}

#[test]
fn encoded_output_has_a_hard_bound_including_newline() {
    use std::io::Write;
    let mut line = EncodedLine(vec![b'x'; MAX_LINE - 1]);
    line.write_all(b"\n").unwrap();
    assert_eq!(line.0.len(), MAX_LINE);
    assert!(line.write_all(b"x").is_err());
    assert_eq!(line.0.len(), MAX_LINE);
}
