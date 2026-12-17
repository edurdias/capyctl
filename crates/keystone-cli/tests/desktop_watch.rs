//! T60 / ADR 0046: the shipped watch client, driven only through management HTTP.
mod support;

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json, Router,
};
use keystone_cli::grammar::{self, Command};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    io::{ErrorKind, Read},
    os::fd::AsRawFd,
    pin::Pin,
    process::{ChildStdout, Stdio},
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_stream::Stream;

const INSTALLATION: &str = "01M5E0M1C4VQT1DXDZNMJ75NRN";
const PRIVATE: &str = "private-event-source-payload-canary";
const WAIT: Duration = Duration::from_secs(4);

fn cursor(sequence: u64) -> String {
    format!("{INSTALLATION}:{sequence}")
}

fn fixture(name: &str) -> Value {
    serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                "../../docs/design/fixtures/desktop-status/{name}.json"
            )),
        )
        .unwrap(),
    )
    .unwrap()
}

fn projection(sequence: u64) -> Value {
    let mut value = fixture("serving");
    value["capabilities"]["watch"] = json!(true);
    value["cursor"] = json!(cursor(sequence));
    value["collected_at_ms"] = json!(1_800_000_000_000_u64 + sequence * 1000);
    value
}

#[test]
fn watch_and_resume_use_the_public_grammar() {
    assert_eq!(
        grammar::parse(["keystone", "desktop", "status", "--watch"]).unwrap(),
        Command::DesktopWatch { after: None }
    );
    let after = cursor(9);
    assert_eq!(
        grammar::parse(["keystone", "desktop", "status", "--watch", "--after", &after]).unwrap(),
        Command::DesktopWatch {
            after: Some(after.clone())
        }
    );
    assert!(grammar::parse(["keystone", "desktop", "status", "--after", &after]).is_err());
}

struct Refusal {
    status: StatusCode,
    code: &'static str,
    replacement: Option<Value>,
}

#[derive(Default)]
struct Observed {
    paths: Vec<String>,
    reads: Vec<Instant>,
    cursors: Vec<Option<String>>,
    streams: BTreeMap<usize, mpsc::Sender<String>>,
    active: usize,
    maximum_active: usize,
}

struct Api {
    authorization: String,
    projection: Mutex<Value>,
    refusals: Mutex<VecDeque<Refusal>>,
    observed: Mutex<Observed>,
}

// Track the response body itself, not a producer task that could outlive it.
struct TrackedBody {
    api: Arc<Api>,
    id: usize,
    receiver: mpsc::Receiver<String>,
}
impl Stream for TrackedBody {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver
            .poll_recv(cx)
            .map(|item| item.map(|value| Ok(Bytes::from(value))))
    }
}
impl Drop for TrackedBody {
    fn drop(&mut self) {
        let mut observed = self.api.observed.lock().unwrap();
        observed.active -= 1;
        observed.streams.remove(&self.id);
    }
}

async fn serve(State(api): State<Arc<Api>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    api.observed.lock().unwrap().paths.push(path.clone());
    if request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        != Some(api.authorization.as_str())
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"api_version":"1", "error":{
                "code":"unauthenticated", "retryable":false
            }})),
        )
            .into_response();
    }
    if path == "/management/v1/desktop/status" {
        api.observed.lock().unwrap().reads.push(Instant::now());
        return Json(api.projection.lock().unwrap().clone()).into_response();
    }
    if path != "/management/v1/events" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.uri())).unwrap();
    // T61: every desktop broker, including an admin broker, uses only the
    // payload-free desktop selector. A grant cannot open the raw event feed.
    if !url
        .query_pairs()
        .any(|(key, value)| key == "view" && value == "desktop")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"api_version":"1","error":{
                "code":"desktop_scope_refused","retryable":false
            }})),
        )
            .into_response();
    }
    let query = url
        .query_pairs()
        .find(|(key, _)| key == "after")
        .map(|(_, v)| v.into_owned());
    let header = request
        .headers()
        .get("last-event-id")
        .map(|v| v.to_str().unwrap().to_owned());
    if let (Some(query), Some(header)) = (&query, &header) {
        assert_eq!(query, header);
    }
    api.observed.lock().unwrap().cursors.push(query.or(header));
    let refusal = api.refusals.lock().unwrap().pop_front();
    if let Some(refusal) = refusal {
        if let Some(value) = refusal.replacement {
            *api.projection.lock().unwrap() = value;
        }
        return (
            refusal.status,
            [("retry-after", "1")],
            Json(json!({"api_version":"1", "error":{
                "code":refusal.code, "message":PRIVATE, "retryable":true
            }})),
        )
            .into_response();
    }
    let (sender, receiver) = mpsc::channel(128);
    let id = {
        let mut observed = api.observed.lock().unwrap();
        let id = observed.cursors.len();
        observed.streams.insert(id, sender);
        observed.active += 1;
        observed.maximum_active = observed.maximum_active.max(observed.active);
        id
    };
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .body(Body::from_stream(TrackedBody { api, id, receiver }))
        .unwrap()
}

struct Server {
    api: Arc<Api>,
    address: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}
impl Server {
    async fn start(state_dir: &std::path::Path) -> Self {
        // support::boot writes the normal protected role credential; the binary's
        // resolver must read it. Merely presenting any Authorization header fails.
        let credentials =
            std::fs::read_to_string(keystone_cli::roles::credentials_path(state_dir)).unwrap();
        let token = credentials
            .lines()
            .find_map(|line| line.strip_prefix("admin_token: "))
            .unwrap();
        Self::with_token(token.trim().trim_matches('"'), projection(12)).await
    }

    async fn with_token(token: &str, projection: Value) -> Self {
        let api = Arc::new(Api {
            authorization: format!("Bearer {token}"),
            projection: Mutex::new(projection),
            refusals: Mutex::new(VecDeque::new()),
            observed: Mutex::new(Observed::default()),
        });
        let router = Router::new().fallback(serve).with_state(api.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { api, address, task }
    }

    async fn connected(&self, count: usize) {
        until(|| {
            let observed = self.api.observed.lock().unwrap();
            observed.cursors.len() >= count && observed.active == 1
        })
        .await;
    }

    async fn closed(&self) {
        until(|| self.api.observed.lock().unwrap().active == 0).await;
        assert!(self.api.observed.lock().unwrap().streams.is_empty());
    }

    async fn send(&self, frame: String) {
        let sender = self
            .api
            .observed
            .lock()
            .unwrap()
            .streams
            .values()
            .next()
            .unwrap()
            .clone();
        tokio::time::timeout(WAIT, sender.send(frame))
            .await
            .unwrap()
            .unwrap();
    }

    async fn burst(&self, first: u64, last: u64) {
        use std::fmt::Write as _;
        let mut frames = String::new();
        for sequence in first..=last {
            writeln!(
                frames,
                "id: {}\nevent: switch_planned\ndata: {}\n",
                cursor(sequence),
                json!({"api_version":"1", "recorded_at_ms":"1800000000000",
                "deployment_id":null,"operation_id":null,"payload":{
                    "phase":"planned", "switch_id":"private-switch", "target_deployment":
                    "01M5E0MPXN61STKHGZ6BTEFVM3", "host":null,"victims":[],"detail":PRIVATE
                }})
            )
            .unwrap();
        }
        // A blocked client may stop polling HTTP. One bounded chunk per burst
        // keeps this test server from blocking on its own fixture queue.
        self.send(frames).await;
    }

    fn disconnect(&self) {
        self.api.observed.lock().unwrap().streams.clear();
    }

    fn assert_passive_routes(&self) {
        let observed = self.api.observed.lock().unwrap();
        assert_eq!(observed.maximum_active, 1);
        assert!(
            observed.paths.iter().all(|path| matches!(
                path.as_str(),
                "/management/v1/desktop/status" | "/management/v1/events"
            )),
            "{:?}",
            observed.paths
        );
        assert_eq!(
            observed.paths.first().unwrap(),
            "/management/v1/desktop/status"
        );
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watch condition reached within seconds");
}

struct Client {
    process: support::process::Guarded,
    stdout: Option<ChildStdout>,
    buffered: Vec<u8>,
    stderr: String,
}
impl Client {
    fn start(dir: &std::path::Path, server: &Server, flags: &[&str]) -> Self {
        let mut command = support::keystone();
        command
            .env("KEYSTONE_STATE_DIR", dir)
            .env(
                keystone_cli::roles::MANAGEMENT_ADDR_ENV,
                server.address.to_string(),
            )
            .args(["desktop", "status", "--watch"])
            .args(flags);
        Self::spawn(command)
    }

    /// A desktop-grant watch: the credential is a private token file and the
    /// role's administrator state is never consulted.
    fn start_grant(server: &Server, token_file: &std::path::Path, flags: &[&str]) -> Self {
        let mut command = support::keystone();
        command
            .env_remove("KEYSTONE_STATE_DIR")
            .args(["desktop", "status", "--watch", "--address"])
            .arg(server.address.to_string())
            .arg("--token-file")
            .arg(token_file)
            .args(flags);
        Self::spawn(command)
    }

    fn spawn(mut command: std::process::Command) -> Self {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = support::process::Guarded::spawn(&mut command);
        let stdout = process.child().stdout.take().unwrap();
        let fd = stdout.as_raw_fd();
        // Nonblocking reads keep deadlines cancellable without a detached reader.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        }
        Self {
            process,
            stdout: Some(stdout),
            buffered: Vec::new(),
            stderr: String::new(),
        }
    }

    async fn line(&mut self) -> String {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Some(end) = self.buffered.iter().position(|b| *b == b'\n') {
                    let bytes: Vec<_> = self.buffered.drain(..=end).collect();
                    let text = String::from_utf8(bytes).unwrap();
                    assert!(!text.contains(PRIVATE), "source payload escaped: {text}");
                    assert!(!text.contains("switch_planned"));
                    assert!(!text.contains("private-switch"));
                    return text;
                }
                let mut bytes = [0; 8192];
                match self.stdout.as_mut().unwrap().read(&mut bytes) {
                    Ok(0) => panic!("watch stdout ended before its next complete record"),
                    Ok(n) => self.buffered.extend_from_slice(&bytes[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => panic!("watch stdout: {e}"),
                }
            }
        })
        .await
        .expect("watch emits a complete line within seconds")
    }

    async fn record(&mut self) -> Value {
        let line = self.line().await;
        let record: Value = serde_json::from_str(&line).expect("one JSON record, with no banner");
        assert_eq!(record["schema_version"], 1);
        assert!(record["collected_at_ms"].is_u64());
        assert!(record["cursor"].is_string());
        record
    }

    async fn exited(&mut self) -> std::process::ExitStatus {
        until(|| self.process.child().try_wait().unwrap().is_some()).await;
        let status = self.process.child().try_wait().unwrap().unwrap();
        let mut stderr = String::new();
        self.process
            .child()
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(
            !stderr.contains(PRIVATE),
            "source payload on stderr: {stderr}"
        );
        self.stderr = stderr;
        if let Some(stdout) = self.stdout.as_mut() {
            let mut tail = std::mem::take(&mut self.buffered);
            stdout.read_to_end(&mut tail).unwrap();
            assert!(
                tail.is_empty() || tail.ends_with(b"\n"),
                "cooperative cancellation left a partial line"
            );
            assert!(!String::from_utf8_lossy(&tail).contains(PRIVATE));
            for line in tail
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
            {
                if line.first() == Some(&b'{') {
                    serde_json::from_slice::<Value>(line).expect("complete final JSON record");
                }
            }
        }
        status
    }

    /// Intentional cancellation is a success, never a refusal.
    async fn cancel(&mut self, server: &Server, signal: i32) {
        self.process.signal(signal);
        let status = self.exited().await;
        assert!(status.success(), "cancellation exit: {status:?}");
        server.closed().await;
    }
}

fn assert_projection(record: &Value, kind: &str, expected: &Value) {
    assert_eq!(record["kind"], kind);
    assert_eq!(record["cursor"], expected["cursor"]);
    assert_eq!(record["collected_at_ms"], expected["collected_at_ms"]);
    assert_eq!(record["status"], *expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_emits_snapshot_and_coalesces_event_bursts_without_printing_source() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    let mut client = Client::start(dir.path(), &server, &["--json"]);
    assert_projection(&client.record().await, "snapshot", &projection(12));
    server.connected(1).await;
    assert_eq!(
        server.api.observed.lock().unwrap().cursors,
        vec![Some(cursor(12))]
    );
    *server.api.projection.lock().unwrap() = projection(76);
    server.burst(13, 76).await;
    assert_projection(&client.record().await, "status", &projection(76));
    // A second burst while the coalescing window is open must not start 64 reads.
    *server.api.projection.lock().unwrap() = projection(140);
    server.burst(77, 140).await;
    assert_projection(&client.record().await, "status", &projection(140));
    {
        let observed = server.api.observed.lock().unwrap();
        assert_eq!(observed.reads.len(), 3);
        for pair in observed.reads.windows(2) {
            assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(950));
        }
    }
    client.cancel(&server, libc::SIGINT).await;
    server.assert_passive_routes();
}

// T61: a realistic grant-only HTTP boundary refuses the raw event selector.
// The shipped broker reads a private token without any role/admin state,
// handles payload-free desktop_changed invalidation, and never prints secrets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_grant_watch_needs_no_admin_state_and_consumes_filtered_events() {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = private.path().join("grant");
    let token = format!("desktop_{}", "b".repeat(64));
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        writeln!(file, "{token}").unwrap();
    }
    let mut initial = projection(12);
    initial["capabilities"]["actions"] = json!([]);
    let server = Server::with_token(&token, initial.clone()).await;
    // A regular file cannot serve as role state; a named config is equally
    // unreadable as a role document. Any admin resolver access would fail.
    let invalid_state = private.path().join("not-role-state");
    std::fs::write(&invalid_state, "not a directory").unwrap();
    let address = server.address.to_string();
    let mut client = Client::start(
        &invalid_state,
        &server,
        &[
            "--json",
            "--address",
            &address,
            "--token-file",
            path.to_str().unwrap(),
            "--config",
            invalid_state.to_str().unwrap(),
        ],
    );
    let snapshot = client.record().await;
    assert_projection(&snapshot, "snapshot", &initial);
    assert!(!snapshot.to_string().contains(&token));
    server.connected(1).await;
    let mut changed = projection(13);
    changed["capabilities"]["actions"] = json!([]);
    *server.api.projection.lock().unwrap() = changed.clone();
    server
        .send(format!(
            "id: {}\nevent: desktop_changed\ndata: {}\n\n",
            cursor(13),
            json!({"api_version":"1","cursor":cursor(13)})
        ))
        .await;
    let record = client.record().await;
    assert_projection(&record, "status", &changed);
    assert!(!record.to_string().contains(&token));
    client.cancel(&server, libc::SIGTERM).await;
    server.assert_passive_routes();
    assert_eq!(
        server.api.observed.lock().unwrap().cursors,
        vec![Some(cursor(12))]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_still_snapshots_and_reconnects_after_the_last_processed_cursor() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    let after = cursor(9);
    let mut client = Client::start(
        dir.path(),
        &server,
        &["--format", "json", "--after", &after],
    );
    assert_projection(&client.record().await, "snapshot", &projection(12));
    server.connected(1).await;
    assert_eq!(server.api.observed.lock().unwrap().cursors[0], Some(after));
    *server.api.projection.lock().unwrap() = projection(13);
    server.burst(13, 13).await;
    assert_projection(&client.record().await, "status", &projection(13));
    server.disconnect();
    server.connected(2).await;
    assert_eq!(
        server.api.observed.lock().unwrap().cursors[1],
        Some(cursor(13))
    );
    assert_eq!(server.api.observed.lock().unwrap().reads.len(), 2);
    client.cancel(&server, libc::SIGTERM).await;
    server.assert_passive_routes();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_incarnation_emits_resync_then_authoritative_fresh_snapshot() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    server.api.refusals.lock().unwrap().push_back(Refusal {
        status: StatusCode::GONE,
        code: "cursor_expired",
        replacement: Some(projection(50)),
    });
    let old = "01M5E0M1C4VQT1DXDZNMJ75NRA:1";
    let mut client = Client::start(dir.path(), &server, &["--output", "json", "--after", old]);
    assert_projection(&client.record().await, "snapshot", &projection(12));
    let resync = client.record().await;
    let contract = fixture("watch-resync");
    assert_eq!(resync["kind"], contract["kind"]);
    assert_eq!(resync["code"], "cursor_expired");
    assert_eq!(resync["reason"], contract["reason"]);
    assert_eq!(resync["action"], contract["action"]);
    assert_projection(&client.record().await, "snapshot", &projection(50));
    server.connected(2).await;
    assert_eq!(
        server.api.observed.lock().unwrap().cursors,
        vec![Some(old.to_owned()), Some(cursor(50))]
    );
    assert_eq!(server.api.observed.lock().unwrap().reads.len(), 2);
    client.cancel(&server, libc::SIGTERM).await;
    server.assert_passive_routes();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_limit_is_a_typed_queue_full_refusal_not_a_raw_server_message() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    server.api.refusals.lock().unwrap().push_back(Refusal {
        status: StatusCode::TOO_MANY_REQUESTS,
        code: "queue_full",
        replacement: None,
    });
    let mut client = Client::start(dir.path(), &server, &["--json"]);
    assert_projection(&client.record().await, "snapshot", &projection(12));
    let refusal = client.record().await;
    assert_eq!(refusal["kind"], "disconnected");
    assert_eq!(refusal["code"], "queue_full");
    assert_eq!(refusal["reason"], "Keystone is busy with other requests.");
    assert_eq!(refusal["action"], "Wait a moment and try again.");
    assert!(refusal["retry_after_ms"].as_u64().unwrap() >= 1000);
    client.cancel(&server, libc::SIGTERM).await;
    assert_eq!(server.api.observed.lock().unwrap().reads.len(), 1);
    assert_eq!(server.api.observed.lock().unwrap().maximum_active, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_stdout_closure_cancels_the_server_body_without_waiting_for_an_event() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    let mut client = Client::start(dir.path(), &server, &["--json"]);
    assert_eq!(client.record().await["kind"], "snapshot");
    server.connected(1).await;
    drop(client.stdout.take());
    let status = client.exited().await;
    assert!(
        status.success(),
        "closed stdout is not a failure: {status:?}"
    );
    server.closed().await;
    assert_eq!(server.api.observed.lock().unwrap().reads.len(), 1);
    server.assert_passive_routes();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_watch_emits_one_line_per_record() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    let mut client = Client::start(dir.path(), &server, &[]);
    let snapshot = client.line().await;
    assert!(
        snapshot.to_ascii_lowercase().contains("snapshot"),
        "{snapshot}"
    );
    assert!(snapshot.contains(&cursor(12)), "{snapshot}");
    assert!(serde_json::from_str::<Value>(&snapshot).is_err());
    server.connected(1).await;
    *server.api.projection.lock().unwrap() = projection(13);
    server.burst(13, 13).await;
    let status = client.line().await;
    assert!(status.to_ascii_lowercase().contains("status"), "{status}");
    assert!(status.contains(&cursor(13)), "{status}");
    assert!(serde_json::from_str::<Value>(&status).is_err());
    client.cancel(&server, libc::SIGINT).await;
    server.assert_passive_routes();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_stdout_keeps_projection_reads_bounded_and_only_one_stream() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    let mut client = Client::start(dir.path(), &server, &["--json"]);
    assert_eq!(client.record().await["kind"], "snapshot");
    server.connected(1).await;
    let pipe = client.stdout.as_ref().unwrap().as_raw_fd();
    // Make the next full, valid projection exceed this pipe, then stop reading.
    assert!(unsafe { libc::fcntl(pipe, libc::F_SETPIPE_SZ, 4096) } > 0);
    let mut large = projection(76);
    let row = large["deployments"][0].clone();
    large["deployments"] = Value::Array(
        (1..=64_u128)
            .map(|index| {
                let mut row = row.clone();
                row["id"] = json!(ulid::Ulid::from(index).to_string());
                row["name"] = json!(format!("bounded-model-{index}"));
                row
            })
            .collect(),
    );
    assert!(serde_json::to_vec(&large).unwrap().len() > 4096);
    *server.api.projection.lock().unwrap() = large;
    server.burst(13, 76).await;
    until(|| server.api.observed.lock().unwrap().reads.len() >= 2).await;
    let started = Instant::now();
    for index in 0..4 {
        let first = 77 + index * 64;
        let last = first + 63;
        {
            let mut projection = server.api.projection.lock().unwrap();
            projection["cursor"] = json!(cursor(last));
            projection["collected_at_ms"] = json!(1_800_000_000_000_u64 + last * 1000);
        }
        server.burst(first, last).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let observed = server.api.observed.lock().unwrap();
        assert!(observed.active <= 1);
        assert_eq!(observed.maximum_active, 1);
        assert!(observed.reads.len() <= 2 + started.elapsed().as_secs() as usize + 1);
    }
    {
        let observed = server.api.observed.lock().unwrap();
        assert!(observed.reads.len() <= 4);
        for pair in observed.reads.windows(2) {
            assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(950));
        }
    }
    // Confirm a record actually started writing. Cooperative cancellation must
    // close upstream even before this stalled consumer resumes its final line.
    until(|| {
        let mut available = 0_i32;
        unsafe { libc::ioctl(pipe, libc::FIONREAD, &mut available) == 0 && available >= 4096 }
    })
    .await;
    client.process.signal(libc::SIGTERM);
    server.closed().await;
    assert_eq!(client.record().await["kind"], "status");
    client.exited().await;
    server.assert_passive_routes();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_resnapshot_requirement_closes_old_stream_before_subscribing_again() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    let mut client = Client::start(dir.path(), &server, &["--json"]);
    assert_projection(&client.record().await, "snapshot", &projection(12));
    server.connected(1).await;
    *server.api.projection.lock().unwrap() = projection(50);
    server
        .send(format!(
            "event: management_stream_error\ndata: {}\n\n",
            json!({"api_version":"1","error":{
                "code":"cursor_expired","resnapshot_required":true,"retryable":false
            }})
        ))
        .await;
    let resync = client.record().await;
    assert_eq!(resync["kind"], "resync");
    assert_eq!(resync["code"], "cursor_expired");
    assert_projection(&client.record().await, "snapshot", &projection(50));
    server.connected(2).await;
    assert_eq!(
        server.api.observed.lock().unwrap().cursors,
        vec![Some(cursor(12)), Some(cursor(50))]
    );
    assert_eq!(server.api.observed.lock().unwrap().reads.len(), 2);
    client.cancel(&server, libc::SIGTERM).await;
    server.assert_passive_routes();
}

fn grant_token(letter: &str) -> String {
    format!("desktop_{}", letter.repeat(64))
}

fn grant_token_file(directory: &std::path::Path, token: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = directory.join("grant");
    std::fs::write(&path, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

// T60 / T61 / ADR 0046: a revoked or unknown grant ends the watch with its
// closed, grant-worded record AND a nonzero exit; the same code and exit apply
// to an administrator credential, whose browser words are unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthenticated_watch_writes_its_closed_record_and_exits_nonzero() {
    let private = tempfile::tempdir().unwrap();
    let file = grant_token_file(private.path(), &grant_token("b"));
    // The role accepts a different grant, so this one is revoked or unknown.
    let server = Server::with_token(&grant_token("a"), projection(12)).await;
    let mut client = Client::start_grant(&server, &file, &["--json"]);
    let record: Value = serde_json::from_str(&client.line().await).unwrap();
    assert_eq!(record["kind"], "disconnected");
    assert_eq!(record["code"], "unauthenticated");
    assert_eq!(record["retry_after_ms"], 0);
    let (_, reason, action) =
        keystone_management::desktop::public_grant_refusal("unauthenticated").unwrap();
    assert_eq!(record["reason"], reason);
    assert_eq!(record["action"], action);
    assert!(!reason.contains("browser") && !action.contains("open ui"));
    let status = client.exited().await;
    assert_eq!(status.code(), Some(3), "stderr: {}", client.stderr);
    let refusal: Value = serde_json::from_str(client.stderr.trim()).unwrap();
    assert_eq!(refusal["code"], "unauthenticated");
    assert!(!client.stderr.contains(&grant_token("b")));
    // One snapshot attempt and nothing else: the stop is terminal.
    assert_eq!(server.api.observed.lock().unwrap().paths.len(), 1);

    // Text output: a complete line, a nonzero exit, and the same words.
    let mut client = Client::start_grant(&server, &file, &[]);
    let line = client.line().await;
    assert!(line.contains("unauthenticated"), "{line}");
    assert!(line.contains(reason), "{line}");
    let status = client.exited().await;
    assert_eq!(status.code(), Some(3));
    assert!(client.stderr.contains("unauthenticated"));

    // Administrator credential: browser words stay, and the exit is the same.
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let other = Server::with_token("not-the-admin-token", projection(12)).await;
    let mut client = Client::start(dir.path(), &other, &["--json"]);
    let record: Value = serde_json::from_str(&client.line().await).unwrap();
    assert_eq!(record["code"], "unauthenticated");
    assert_eq!(record["reason"], "This browser is not signed in.");
    assert_eq!(
        record["action"],
        "Run `keystone open ui` on the box and open the link it prints."
    );
    assert_eq!(client.exited().await.code(), Some(3));
}

// T61 / ADR 0046: a grant watch that is cancelled is not an error, even after
// it has printed its records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_watch_cancellation_still_exits_zero() {
    let private = tempfile::tempdir().unwrap();
    let file = grant_token_file(private.path(), &grant_token("a"));
    let server = Server::with_token(&grant_token("a"), projection(12)).await;
    let mut client = Client::start_grant(&server, &file, &["--json"]);
    assert_projection(&client.record().await, "snapshot", &projection(12));
    server.connected(1).await;
    client.cancel(&server, libc::SIGTERM).await;
}

// ADR 0046 additive-contract rule: unknown capability fields, unknown action
// strings and unknown fields elsewhere never stop a reader, administrator or
// grant; legacy projections without grant metadata still read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_actions_and_fields_never_stop_the_watch_or_the_read() {
    let mut extended = projection(12);
    extended["capabilities"]["actions"]
        .as_array_mut()
        .unwrap()
        .push(json!("future_action"));
    extended["capabilities"]["desktop_grants"] = json!(true);
    extended["capabilities"]["credential_kind"] = json!("desktop_grant");
    extended["capabilities"]["grant_scope"] = json!("operate");
    extended["capabilities"]["future_capability"] = json!({"nested": [1, 2]});
    extended["future_top_level"] = json!("ignored");
    extended["deployments"][0]["future_row_field"] = json!(7);
    let private = tempfile::tempdir().unwrap();
    let file = grant_token_file(private.path(), &grant_token("a"));
    let server = Server::with_token(&grant_token("a"), extended.clone()).await;
    let mut client = Client::start_grant(&server, &file, &["--json"]);
    let snapshot = client.record().await;
    assert_eq!(snapshot["kind"], "snapshot");
    assert!(snapshot["status"]["capabilities"]["actions"]
        .as_array()
        .unwrap()
        .contains(&json!("future_action")));
    server.connected(1).await;
    client.cancel(&server, libc::SIGTERM).await;

    // The one-shot grant read returns the projection with every additive field.
    let output = support::keystone()
        .env_remove("KEYSTONE_STATE_DIR")
        .args(["desktop", "status", "--json", "--address"])
        .arg(server.address.to_string())
        .arg("--token-file")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        extended
    );

    // A legacy read-only projection without any grant metadata still reads as
    // an administrator, in JSON and in text, and unknown verbs grant nothing.
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let server = Server::start(dir.path()).await;
    *server.api.projection.lock().unwrap() = extended.clone();
    for format in [&["--json"][..], &["--format", "text"][..]] {
        let output = support::keystone()
            .env("KEYSTONE_STATE_DIR", dir.path())
            .env(
                keystone_cli::roles::MANAGEMENT_ADDR_ENV,
                server.address.to_string(),
            )
            .args(["desktop", "status"])
            .args(format)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if format == ["--json"].as_slice() {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                extended
            );
        } else {
            assert!(!String::from_utf8_lossy(&output.stdout).contains("future_action"));
        }
    }
    *server.api.projection.lock().unwrap() = projection(12);
    let output = support::keystone()
        .env("KEYSTONE_STATE_DIR", dir.path())
        .env(
            keystone_cli::roles::MANAGEMENT_ADDR_ENV,
            server.address.to_string(),
        )
        .args(["desktop", "status", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        projection(12)
    );
}
