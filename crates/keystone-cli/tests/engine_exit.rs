//! SPEC §13.2 (W13, G08): an owned engine that exits while Ready is detected
//! promptly, its dispatch closes, it is settled with verified cleanup (the rest
//! of its recorded group is terminated and proven gone before anything is
//! released), status reads `failed`, and the next request relaunches it on
//! demand. Driven through the real `keystone` binary, standalone and remote.
//!
//! The engine is a fake vLLM executable (a small Python HTTP server with one
//! forked worker in its process group). CPU and fake-engine tests are not
//! qualification: passing these never shows a native engine recipe works on
//! either Spark (SPEC §18).

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use keystone_config::effective::ModelSource;
use serde_json::{json, Value};

mod support;
use support::process::{free_port, free_ports, Guarded};

/// A vLLM stand-in: `serve <model> --port P --served-model-name R`, the key only
/// from `VLLM_API_KEY`, every `/v1` route keyed, one forked worker child in the
/// same process group, SSE chat. Each start appends its pid to `launches.log`
/// and its worker's pid to `workers.log`. A chat whose last message is `slower`
/// streams for about 12 s. The worker starts one helper of its own before the
/// engine serves (as a scheduler starts a compile worker pool), appended to
/// `helpers.log`; the helper exits once `helper.exit` exists, and the worker
/// lives on. While `fail.before.ready` exists, a start prints one line of
/// engine output and exits 1 before it serves.
const FAKE_VLLM: &str = r#"
import json, os, sys, time, http.server
args = sys.argv[1:]
here = os.path.dirname(os.path.abspath(__file__))
key = os.environ.get("VLLM_API_KEY", "")
with open(os.path.join(here, "launches.log"), "a") as f:
    f.write(str(os.getpid()) + "\n")
if os.path.exists(os.path.join(here, "fail.before.ready")):
    sys.stderr.write("torch.AcceleratorError: CUDA error: out of memory\n")
    sys.stderr.flush()
    sys.exit(1)
port = int(args[args.index("--port") + 1])
served = args[args.index("--served-model-name") + 1]
ready_r, ready_w = os.pipe()
worker = os.fork()
if worker == 0:
    helper = os.fork()
    if helper == 0:
        while not os.path.exists(os.path.join(here, "helper.exit")):
            time.sleep(0.1)
        os._exit(0)
    with open(os.path.join(here, "helpers.log"), "a") as f:
        f.write(str(helper) + "\n")
    os.write(ready_w, b"x")
    while True:
        time.sleep(0.1)
        try:
            os.waitpid(helper, os.WNOHANG)
        except ChildProcessError:
            pass
os.read(ready_r, 1)
with open(os.path.join(here, "workers.log"), "a") as f:
    f.write(str(worker) + "\n")

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def log_message(self, *a):
        pass
    def keyed(self):
        if not key or self.headers.get("Authorization") != "Bearer " + key:
            self.send_response(401); self.end_headers(); return False
        return True
    def send_json(self, value):
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers(); self.wfile.write(body)
    def do_GET(self):
        if self.path == "/health":
            self.send_response(200); self.send_header("Content-Length", "0"); self.end_headers(); return
        if not self.keyed(): return
        if self.path == "/v1/models":
            self.send_json({"object": "list", "data": [{"id": served, "object": "model"}]})
        elif self.path == "/is_sleeping":
            self.send_json({"is_sleeping": False})
        elif self.path == "/metrics":
            body = b"vllm:num_requests_running 0\nvllm:num_requests_waiting 0\nvllm:kv_cache_usage_perc 0.0\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers(); self.wfile.write(body)
        else:
            self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers()
    def do_POST(self):
        if not self.keyed(): return
        if self.path != "/v1/chat/completions":
            self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers(); return
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        if body.get("model") != served:
            self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers(); return
        last = (body.get("messages") or [{}])[-1].get("content")
        count = {"slower": 120}.get(last, 1)
        def chunk(delta, finish):
            return {"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": served,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
        if body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(("data: " + json.dumps(chunk({"role": "assistant", "content": ""}, None)) + "\n\n").encode())
            self.wfile.flush()
            for i in range(count):
                if count > 1:
                    time.sleep(0.1)
                self.wfile.write(("data: " + json.dumps(chunk({"content": "fake-vllm-answer " + str(i) + " "}, None)) + "\n\n").encode())
                self.wfile.flush()
            self.wfile.write(("data: " + json.dumps(chunk({}, "stop")) + "\n\n").encode())
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        else:
            self.send_json({"id": "c1", "object": "chat.completion", "created": 1, "model": served,
                            "choices": [{"index": 0, "finish_reason": "stop",
                                         "message": {"role": "assistant", "content": "fake-vllm-answer"}}]})

http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
"#;

fn python3() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("python3"))
                .find(|candidate| candidate.is_file())
        })
        .expect("python3 on PATH for the fake engine")
}

/// A per-installation engine port range (`KEYSTONE_ENGINE_PORTS`):
/// four consecutive loopback ports free when chosen, below the ephemeral
/// range (`support::process::free_ports`). The 8100 default would make every
/// standalone fake engine in parallel tests bind the same port.
fn engine_ports() -> String {
    let ports = free_ports(4, true);
    format!("{}-{}", ports[0], ports[3])
}

fn alive(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_default()
            .contains(") Z ")
}

fn pids(file: &Path) -> Vec<i32> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect()
}

/// The fake engine, keystone's protected vLLM entry that runs it, and the guard.
fn engine_files(root: &Path, runtime_mode: u32) -> (PathBuf, PathBuf) {
    let bin = root.join("engine");
    std::fs::create_dir_all(&bin).unwrap();
    let engine = bin.join("vllm");
    keystone_config::test_support::write_executable(
        &engine,
        format!("#!{}\n{FAKE_VLLM}", python3().display()),
        0o755,
    )
    .unwrap();
    std::os::unix::fs::symlink(python3(), bin.join("python3")).unwrap();
    let runtime = root.join("runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(runtime.join("keystone_vllm_guard.py"), "# test guard\n").unwrap();
    std::fs::write(
        runtime.join("vllm_entry.py"),
        format!(
            "import runpy\nrunpy.run_path({:?}, run_name=\"__main__\")\n",
            engine.display().to_string()
        ),
    )
    .unwrap();
    for module in ["vllm_entry.py", "keystone_vllm_guard.py"] {
        std::fs::set_permissions(runtime.join(module), std::fs::Permissions::from_mode(0o644))
            .unwrap();
    }
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(runtime_mode)).unwrap();
    std::fs::create_dir_all(root.join("models/toy")).unwrap();
    // SPEC §13.3 / T67: a complete local source holds a config and a tokenizer file.
    std::fs::write(root.join("models/toy").join("config.json"), "{}").unwrap();
    std::fs::write(root.join("models/toy").join("tokenizer.json"), "{}").unwrap();
    (engine, runtime)
}

/// A running role. Its guard is built before anything can fail, so a role
/// that never prints its ready line is still killed (with its process group)
/// when the wait panics.
struct Role {
    _child: Guarded,
    lines: mpsc::Receiver<String>,
}

impl Role {
    fn spawn(mut command: Command, ready: Option<&str>) -> Self {
        let mut child = Guarded::spawn(command.stdout(Stdio::piped()).stderr(Stdio::inherit()));
        let (lines, received) = mpsc::channel();
        let stdout = child.child().stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    return;
                }
            }
        });
        let role = Self {
            _child: child,
            lines: received,
        };
        if let Some(ready) = ready {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match role.lines.recv_timeout(left) {
                    Ok(line) if line.contains(ready) => break,
                    Ok(_) => {}
                    Err(error) => panic!("the role never printed {ready:?}: {error}"),
                }
            }
        }
        role
    }
}

/// Read the whole remaining stream; whether the engine finished it.
async fn finished(mut streaming: reqwest::Response) -> bool {
    let mut rest = Vec::new();
    while let Ok(Some(chunk)) = streaming.chunk().await {
        rest.extend_from_slice(&chunk);
    }
    String::from_utf8_lossy(&rest).contains("[DONE]")
}

/// Poll `status` until `want` holds, returning the status and how long it took.
fn status_until(
    status: impl Fn() -> Value,
    want: impl Fn(&str) -> bool,
    within: Duration,
) -> (Value, Duration) {
    let started = Instant::now();
    loop {
        let value = status();
        if value["observed_state"].as_str().is_some_and(&want) {
            return (value, started.elapsed());
        }
        assert!(
            started.elapsed() < within,
            "status never matched within {within:?}: {value}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_gone(pid: i32, within: Duration) {
    let deadline = Instant::now() + within;
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} is still alive");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `GET /management/v1/deployments/<id>/engine-log` on `management`.
async fn engine_log(
    management: &str,
    token: &str,
    deployment: &str,
) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!(
            "http://{management}/management/v1/deployments/{deployment}/engine-log"
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// What the fake engine prints when it fails before readiness.
const FAILED_BEFORE_READY: &str = "CUDA error: out of memory";

// ---------------------------------------------------------------- standalone

struct Installation {
    root: tempfile::TempDir,
    inference: String,
    management: String,
    engines: String,
}

impl Installation {
    fn new() -> Self {
        let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        engine_files(root.path(), 0o755);
        Self {
            inference: format!("127.0.0.1:{}", free_port()),
            management: format!("127.0.0.1:{}", free_port()),
            engines: engine_ports(),
            root,
        }
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn command(&self) -> Command {
        let mut command = support::keystone();
        command
            .env("KEYSTONE_STATE_DIR", self.state())
            .env("KEYSTONE_VLLM_BIN", self.root.path().join("engine/vllm"))
            .env_remove("KEYSTONE_SGLANG_BIN")
            .env("KEYSTONE_MODELS_ROOT", self.root.path().join("models"))
            .env("KEYSTONE_RUNTIME_DIR", self.root.path().join("runtime"))
            .env("KEYSTONE_ENGINE_FINGERPRINT", "fake-vllm-w13")
            .env("KEYSTONE_KV_CACHE_BYTES", "64MiB")
            .env("KEYSTONE_DEEP_PARK", "off")
            .env("KEYSTONE_INFERENCE_ADDR", &self.inference)
            .env_remove("KEYSTONE_STANDALONE_INFERENCE_ADDR")
            .env("KEYSTONE_MANAGEMENT_ADDR", &self.management)
            .env("KEYSTONE_ENGINE_PORTS", &self.engines);
        command
    }

    fn cli(&self, args: &[&str]) -> std::process::Output {
        self.command().args(args).output().unwrap()
    }

    fn launches(&self) -> Vec<i32> {
        pids(&self.root.path().join("engine/launches.log"))
    }

    fn workers(&self) -> Vec<i32> {
        pids(&self.root.path().join("engine/workers.log"))
    }

    fn helpers(&self) -> Vec<i32> {
        pids(&self.root.path().join("engine/helpers.log"))
    }

    fn api_key(&self) -> String {
        std::fs::read_to_string(self.state().join("identity/credentials"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("api_key: "))
            .unwrap()
            .to_owned()
    }

    fn chat(&self, content: &str, stream: bool) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", self.inference))
            .bearer_auth(self.api_key())
            .json(&json!({
                "model": "w13-model",
                "stream": stream,
                "messages": [{"role": "user", "content": content}]
            }))
    }

    async fn served_within(&self, within: Duration) {
        let started = Instant::now();
        loop {
            if let Ok(response) = self.chat("hello", false).send().await {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                if status == 200 {
                    assert!(body.contains("fake-vllm-answer"), "{body}");
                    return;
                }
            }
            assert!(started.elapsed() < within, "not served within {within:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn status(&self, deployment: &str) -> Value {
        let out = self.cli(&["status", "deployment", deployment, "--format", "json"]);
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    }

    /// The deployment, accepted and activated; `wait` waits for it to serve.
    fn deploy(&self, wait: bool) -> String {
        // Sized for the unified shape the binary publishes with its GPUs
        // pinned to none, from an explicit capacity rather than this
        // machine's (see `support::binary_template_memory`).
        let document = keystone_cli::standalone_config::deployment_document(
            "w13-model",
            "w13-model",
            &ModelSource::Local {
                path: self
                    .root
                    .path()
                    .join("models/toy")
                    .to_string_lossy()
                    .into_owned(),
            },
            &support::binary_template_memory(),
            keystone_cli::standalone_config::DEFAULT_REQUEST_DEADLINE,
            // The host runs with KEYSTONE_DEEP_PARK=off (ADR 0012 opt-out), so
            // its generated deployment is restart_only.
            false,
            "local",
        )
        .expect("the unified template");
        let file = self.root.path().join("deployment.json");
        std::fs::write(&file, document.to_string()).unwrap();
        let file = file.to_str().unwrap();
        let mut args = vec!["deploy", "model", "--file", file, "--activate", "--json"];
        if wait {
            args.push("--wait");
        }
        let out = self.cli(&args);
        assert!(
            out.status.success(),
            "deploy: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let deployed: Value = serde_json::from_slice(&out.stdout).unwrap();
        // `--wait` prints the deployment; without it, the start's receipt.
        deployed["deployment"]["id"]
            .as_str()
            .or(deployed["deployment_id"].as_str())
            .unwrap_or_else(|| panic!("no deployment id: {deployed}"))
            .to_owned()
    }

    /// `GET /management/v1/deployments/<id>/engine-log` with the admin token.
    async fn engine_log(&self, deployment: &str) -> (reqwest::StatusCode, Value) {
        let token = std::fs::read_to_string(self.state().join("identity/credentials"))
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("admin_token: "))
            .unwrap()
            .to_owned();
        engine_log(&self.management, &token, deployment).await
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        for pid in self.launches() {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
        for pid in self.workers().into_iter().chain(self.helpers()) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

/// T20 T30 T32 T33 T38 (W13): SIGKILL of the embedded engine's API process
/// while a stream is in flight. The stream ends without `[DONE]` (no resumable
/// or exactly-once claim), dispatch closes within about a second, the worker the
/// dead engine left behind (a partial group) is terminated and proven gone
/// before the reservation is released, status reads `failed`, the exit is
/// journaled with its signal, no request lease is left charged, and the next
/// request relaunches the deployment on demand.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_standalone_engine_exit_is_settled_and_relaunched_on_demand() {
    let installation = Installation::new();
    let _role = Role::spawn(
        {
            let mut command = installation.command();
            command.args(["start", "standalone"]);
            command
        },
        Some("\"role\":\"standalone\""),
    );
    let deployment = installation.deploy(true);
    installation.served_within(Duration::from_secs(20)).await;
    let engine = installation.launches();
    assert_eq!(engine.len(), 1);
    let (engine, worker) = (engine[0], installation.workers()[0]);

    // T38: a stream in flight when the engine dies.
    let mut streaming = installation.chat("slower", true).send().await.unwrap();
    assert_eq!(streaming.status(), 200);
    streaming.chunk().await.unwrap().unwrap();
    unsafe {
        libc::kill(engine, libc::SIGKILL);
    }
    let (_, closed) = status_until(
        || installation.status(&deployment),
        |state| state != "ready",
        Duration::from_secs(10),
    );
    assert!(
        closed < Duration::from_secs(2),
        "dispatch closed promptly: {closed:?}"
    );
    assert!(
        !finished(streaming).await,
        "the cut stream never claims completion"
    );

    // Settled with verified cleanup: the partial group is terminated first.
    let (status, _) = status_until(
        || installation.status(&deployment),
        |state| state == "failed",
        Duration::from_secs(30),
    );
    assert_eq!(status["suspended"], false, "not an operator stop: {status}");
    wait_gone(worker, Duration::from_secs(5));
    // ADR 0027: the helper the worker started is ended with the group.
    wait_gone(installation.helpers()[0], Duration::from_secs(5));
    {
        let store =
            keystone_store::Store::open(&installation.state().join("server/srv.sqlite3")).unwrap();
        let evidence = store.journal_evidence_of(&deployment).unwrap();
        assert!(
            evidence
                .iter()
                .any(|entry| entry.contains("exited (signal 9)")),
            "{evidence:?}"
        );
        assert!(
            store.pending_dispatches(&deployment).unwrap().is_empty(),
            "request leases left charged"
        );
        assert!(store.resource_snapshot().unwrap().owners.is_empty());
    }

    // Q5: the next request relaunches it on demand, as a new launch.
    installation.served_within(Duration::from_secs(60)).await;
    let launches = installation.launches();
    assert_eq!(launches.len(), 2, "relaunched on demand: {launches:?}");
    assert!(alive(launches[1]));
    let (status, _) = status_until(
        || installation.status(&deployment),
        |state| state == "ready",
        Duration::from_secs(10),
    );
    assert_eq!(status["observed_state"], "ready");
}

/// ADR 0027: a helper of a Ready standalone engine (a process its worker
/// started, as an SGLang scheduler starts torch inductor compile workers) that
/// exits on its own is not the engine exiting. The engine stays ready and
/// serves, nothing is journaled as an exit, a role restart re-adopts it and
/// reopens dispatch without the helper, the API process exiting still fails
/// it, and a stop still ends the whole group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_exit_after_ready_does_not_stop_a_standalone_engine() {
    let installation = Installation::new();
    let role = Role::spawn(
        {
            let mut command = installation.command();
            command.args(["start", "standalone"]);
            command
        },
        Some("\"role\":\"standalone\""),
    );
    let deployment = installation.deploy(true);
    installation.served_within(Duration::from_secs(20)).await;
    let (engine, worker) = (installation.launches()[0], installation.workers()[0]);
    let helper = installation.helpers()[0];
    assert!(alive(helper), "the helper runs beside the engine");

    // The helper exits on its own, as an idle compile worker does.
    let exit_flag = installation.root.path().join("engine/helper.exit");
    std::fs::write(&exit_flag, "").unwrap();
    wait_gone(helper, Duration::from_secs(5));
    std::fs::remove_file(&exit_flag).unwrap();
    // Several exit-watcher passes later the engine is still the one serving.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        installation.status(&deployment)["observed_state"],
        "ready",
        "a helper's exit is not the engine's"
    );
    installation.served_within(Duration::from_secs(5)).await;
    let journaled_exit = || {
        let store =
            keystone_store::Store::open(&installation.state().join("server/srv.sqlite3")).unwrap();
        store
            .journal_evidence_of(&deployment)
            .unwrap()
            .iter()
            .any(|entry| entry.contains(" exited ("))
    };
    assert!(!journaled_exit(), "no engine exit was journaled");

    // A role restart adopts the engine and re-proves it on its own processes.
    drop(role);
    assert!(
        alive(engine) && alive(worker),
        "the engine outlives the role"
    );
    let _role = Role::spawn(
        {
            let mut command = installation.command();
            command.args(["start", "standalone"]);
            command
        },
        Some("\"role\":\"standalone\""),
    );
    status_until(
        || installation.status(&deployment),
        |state| state == "ready",
        Duration::from_secs(30),
    );
    installation.served_within(Duration::from_secs(20)).await;
    assert_eq!(
        installation.launches(),
        vec![engine],
        "adopted, not relaunched"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(installation.status(&deployment)["observed_state"], "ready");
    assert!(!journaled_exit());

    // The engine's own API process exiting is still the engine exiting; the
    // settlement ends the rest of the group.
    unsafe {
        libc::kill(engine, libc::SIGKILL);
    }
    status_until(
        || installation.status(&deployment),
        |state| state == "failed",
        Duration::from_secs(30),
    );
    wait_gone(worker, Duration::from_secs(5));
    assert!(journaled_exit(), "the engine's exit was journaled");

    // A stop of the relaunched engine ends its helper too.
    installation.served_within(Duration::from_secs(60)).await;
    let launches = installation.launches();
    assert_eq!(launches.len(), 2, "relaunched on demand: {launches:?}");
    let helper = *installation.helpers().last().unwrap();
    assert!(alive(helper));
    let out = installation.cli(&["stop", "deployment", &deployment]);
    assert!(
        out.status.success(),
        "stop: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    status_until(
        || installation.status(&deployment),
        |state| state == "stopped",
        Duration::from_secs(30),
    );
    wait_gone(launches[1], Duration::from_secs(5));
    wait_gone(helper, Duration::from_secs(5));
}

/// #226 (SPEC §13.3 / T21): a launch whose engine exits before readiness
/// keeps its engine log readable through the management API once the
/// launch is released, so its output tells a transient failure from a
/// misfit. `files` reads the launch's file; `memory` reads the writer's
/// buffer while it lingers after the engine exits.
async fn a_standalone_launch_that_failed_before_ready_serves_its_engine_log(engine_logs: &str) {
    let installation = Installation::new();
    std::fs::write(
        installation.root.path().join("engine/fail.before.ready"),
        "",
    )
    .unwrap();
    let setting = format!("host.engine_logs={engine_logs}");
    let _role = Role::spawn(
        {
            let mut command = installation.command();
            command.args(["start", "standalone", "--set", &setting]);
            command
        },
        Some("\"role\":\"standalone\""),
    );
    let deployment = installation.deploy(false);
    let (status, _) = status_until(
        || installation.status(&deployment),
        |state| state == "failed",
        Duration::from_secs(30),
    );
    assert_eq!(installation.launches().len(), 1, "{status}");
    let (code, body) = installation.engine_log(&deployment).await;
    assert_eq!(code, 200, "{engine_logs}: {body}");
    let text = body["text"].as_str().unwrap();
    assert!(text.contains(FAILED_BEFORE_READY), "{engine_logs}: {text}");
    assert!(body["incarnation"].is_string(), "{body}");
}

// T21
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_standalone_launch_that_failed_before_ready_serves_its_file_log() {
    a_standalone_launch_that_failed_before_ready_serves_its_engine_log("files").await;
}

// T21
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_standalone_launch_that_failed_before_ready_serves_its_memory_log() {
    a_standalone_launch_that_failed_before_ready_serves_its_engine_log("memory").await;
}

// -------------------------------------------------------------------- remote

/// A server and one enrolled host on this machine.
struct TwoRoles {
    root: tempfile::TempDir,
    server_state: PathBuf,
    host_state: PathBuf,
    server_config: PathBuf,
    host_config: PathBuf,
    inference: String,
    management: String,
}

impl TwoRoles {
    fn new() -> Self {
        let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.path().to_path_buf();
        let mut roles = Self {
            server_state: path.join("server"),
            host_state: path.join("host"),
            server_config: path.join("server.yaml"),
            host_config: path.join("host.yaml"),
            inference: String::new(),
            management: String::new(),
            root,
        };
        for (state, role, config) in [
            (&roles.server_state, "server", &roles.server_config),
            (&roles.host_state, "host", &roles.host_config),
        ] {
            let out = cli(state, &["init", role, "--output", config.to_str().unwrap()]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let mut server: Value = keystone_config::parse_document(
            &std::fs::read_to_string(&roles.server_config).unwrap(),
        )
        .unwrap();
        for name in ["management", "inference", "bootstrap", "control"] {
            let address = format!("127.0.0.1:{}", free_port());
            server["listeners"][name]["bind"] = address.clone().into();
            if matches!(name, "bootstrap" | "control") {
                server["enrollment"][format!("{name}_address")] =
                    format!("https://{address}").into();
            }
            match name {
                "inference" => roles.inference = address,
                "management" => roles.management = address,
                _ => {}
            }
        }
        server["shutdown"] = json!({"drain_timeout": "10s"});
        std::fs::write(&roles.server_config, serde_json::to_vec(&server).unwrap()).unwrap();

        let (engine, runtime) = engine_files(&path, 0o700);
        let golden: Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let template: Value =
            keystone_config::parse_document(&std::fs::read_to_string(&roles.host_config).unwrap())
                .unwrap();
        let mut host = golden["input"]["host"].clone();
        host["name"] = "w13-host".into();
        host["state_dir"] = template["state_dir"].clone();
        host["identity_dir"] = template["identity_dir"].clone();
        host["runtime_dir"] = json!(runtime);
        host["model_store"]["path"] = json!(path.join("models"));
        let port = free_port();
        host["resource_policy"]["endpoint_port_range"] = json!({"start": port, "end": port});
        host["resource_policy"]["queue"]["request_deadline"] = json!("900s");
        host["resource_policy"]["domains"]["unified"] = json!({
            "free_reserve": "16MiB", "host_kv_limit": "64MiB", "managed_limit": "1GiB",
            "memory": "unified", "parked_limit": "256MiB"
        });
        let profile = &mut host["runtime_profiles"]["local"];
        profile["executable"] = json!(engine);
        profile["security"]["deep_park"] = json!("disabled");
        let ingress = format!("127.0.0.1:{}", free_port());
        host["ingress"] = json!({
            "transport": "trusted_private_link",
            "address": format!("http://{ingress}"),
            "bind": ingress,
        });
        host["shutdown"] = json!({"drain_timeout": "10s"});
        std::fs::write(&roles.host_config, serde_json::to_vec(&host).unwrap()).unwrap();
        std::fs::set_permissions(path.join("models"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        roles
    }

    fn manage(&self, args: &[&str]) -> std::process::Output {
        let mut all = args.to_vec();
        all.extend(["--config", self.server_config.to_str().unwrap()]);
        cli(&self.server_state, &all)
    }

    fn start(&self, role: &str) -> Role {
        let (state, config) = match role {
            "server" => (&self.server_state, &self.server_config),
            _ => (&self.host_state, &self.host_config),
        };
        let mut command = command(state);
        command.args(["start", role, "--config", config.to_str().unwrap()]);
        Role::spawn(command, None)
    }

    fn hosts(&self, expected: usize) -> Value {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let out = self.manage(&["list", "hosts", "--format", "json"]);
            if out.status.success() {
                let value: Value = serde_json::from_slice(&out.stdout).unwrap();
                if value["hosts"].as_array().is_some_and(|hosts| {
                    hosts.len() == expected
                        && hosts
                            .iter()
                            .all(|h| h["online"] == true && h["eligible"] == true)
                }) {
                    return value;
                }
            }
            assert!(Instant::now() < deadline, "the host never became eligible");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn api_key(&self) -> String {
        let credentials: Value = serde_json::from_slice(
            &std::fs::read(self.server_state.join("identity/server-credentials.json")).unwrap(),
        )
        .unwrap();
        credentials["api_key"].as_str().unwrap().to_owned()
    }

    /// `GET /management/v1/deployments/<id>/engine-log` with the admin token.
    async fn engine_log(&self, deployment: &str) -> (reqwest::StatusCode, Value) {
        let credentials: Value = serde_json::from_slice(
            &std::fs::read(self.server_state.join("identity/server-credentials.json")).unwrap(),
        )
        .unwrap();
        let token = credentials["admin_token"].as_str().unwrap();
        engine_log(&self.management, token, deployment).await
    }

    /// Start the server, enroll the host and start it: the two roles and the
    /// host's id.
    fn enrolled(&self) -> (Role, Role, String) {
        let server = self.start("server");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self
            .manage(&["list", "hosts", "--format", "json"])
            .status
            .success()
        {
            assert!(Instant::now() < deadline, "the server never answered");
            std::thread::sleep(Duration::from_millis(100));
        }
        let invitation = self.root.path().join("host.join");
        let out = self.manage(&[
            "invite",
            "host",
            "--name",
            "w13-host",
            "--output",
            invitation.to_str().unwrap(),
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = cli(
            &self.host_state,
            &[
                "join",
                "host",
                "--join-file",
                invitation.to_str().unwrap(),
                "--config",
                self.host_config.to_str().unwrap(),
            ],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let host = self.start("host");
        let listed = self.hosts(1);
        let host_id = listed["hosts"][0]["host_id"].as_str().unwrap().to_owned();
        (server, host, host_id)
    }

    /// A deployment on `host_id`, accepted and activated; `wait` waits for it
    /// to serve.
    fn deploy(&self, host_id: &str, wait: bool) -> String {
        let golden: Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut deployment = golden["input"]["deployment"].clone();
        deployment["host"] = host_id.into();
        deployment["runtime_profile_revision"] =
            golden["input"]["host"]["runtime_profiles"]["local"]["revision"].clone();
        deployment["model"] = json!({
            "source": {"type": "local", "path": self.root.path().join("models/toy")},
            "content_fingerprint": "sha256:toy",
            "revision": "r1"
        });
        deployment["residency"] = json!("restart_only");
        deployment["engine_config"] = json!({"memory": {"kv_cache": "64MiB"}});
        deployment["request_deadline"] = json!("900s");
        for (phase, bytes) in [
            ("cold", "256MiB"),
            ("ready", "128MiB"),
            ("parking", "128MiB"),
            ("parked", "32MiB"),
            ("wake", "256MiB"),
        ] {
            deployment["resources"][phase]["allocations"][0]["bytes"] = json!(bytes);
            deployment["resources"][phase]["allocations"][0]["host_kv_bytes"] = json!("0B");
        }
        let file = self.root.path().join("deployment.json");
        std::fs::write(&file, deployment.to_string()).unwrap();
        let file = file.to_str().unwrap();
        let mut args = vec!["deploy", "model", "--file", file, "--activate", "--json"];
        if wait {
            args.push("--wait");
        }
        let out = self.manage(&args);
        assert!(
            out.status.success(),
            "deploy: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let deployed: Value = serde_json::from_slice(&out.stdout).unwrap();
        // `--wait` prints the deployment; without it, the start's receipt.
        deployed["deployment"]["id"]
            .as_str()
            .or(deployed["deployment_id"].as_str())
            .unwrap_or_else(|| panic!("no deployment id: {deployed}"))
            .to_owned()
    }

    fn launches(&self) -> Vec<i32> {
        pids(&self.root.path().join("engine/launches.log"))
    }

    fn workers(&self) -> Vec<i32> {
        pids(&self.root.path().join("engine/workers.log"))
    }

    fn chat(&self, content: &str, stream: bool) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", self.inference))
            .bearer_auth(self.api_key())
            .json(&json!({
                "model": "toy",
                "stream": stream,
                "messages": [{"role": "user", "content": content}]
            }))
    }

    async fn served_within(&self, within: Duration) {
        let started = Instant::now();
        loop {
            if let Ok(response) = self.chat("hello", false).send().await {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                if status == 200 {
                    assert!(body.contains("fake-vllm-answer"), "{body}");
                    return;
                }
            }
            assert!(started.elapsed() < within, "not served within {within:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn status(&self, deployment: &str) -> Value {
        let out = self.manage(&["status", "deployment", deployment, "--format", "json"]);
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    }
}

impl Drop for TwoRoles {
    fn drop(&mut self) {
        for pid in self.launches() {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
        for pid in self.workers() {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

fn command(state: &Path) -> Command {
    let mut command = support::keystone();
    command
        .env("KEYSTONE_STATE_DIR", state)
        .env_remove("KEYSTONE_VLLM_BIN")
        .env_remove("KEYSTONE_SGLANG_BIN");
    command
}

fn cli(state: &Path, args: &[&str]) -> std::process::Output {
    command(state).args(args).output().unwrap()
}

/// T20 T30 T32 T33 T38 (W13): SIGKILL of a remote engine's API process while a
/// stream is in flight. The host agent reports the exit on its control session
/// with the signal its launcher reaped; the server closes that instance's
/// dispatch within about a second, the stream ends without `[DONE]`, the host's
/// Terminate kills the worker the engine left behind and proves the whole
/// recorded group gone before anything is released, status reads `failed`, and
/// the next request relaunches the deployment on demand on the same host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_engine_exit_is_reported_settled_and_relaunched_on_demand() {
    let roles = TwoRoles::new();
    let (_server, _host, host_id) = roles.enrolled();
    let deployment = roles.deploy(&host_id, true);
    roles.served_within(Duration::from_secs(30)).await;
    let engine = roles.launches();
    assert_eq!(engine.len(), 1);
    let (engine, worker) = (engine[0], roles.workers()[0]);

    // T38: a stream in flight through the host's ingress when the engine dies.
    let mut streaming = roles.chat("slower", true).send().await.unwrap();
    assert_eq!(streaming.status(), 200);
    streaming.chunk().await.unwrap().unwrap();
    unsafe {
        libc::kill(engine, libc::SIGKILL);
    }
    let (_, closed) = status_until(
        || roles.status(&deployment),
        |state| state != "ready",
        Duration::from_secs(10),
    );
    assert!(
        closed < Duration::from_secs(2),
        "dispatch closed promptly: {closed:?}"
    );
    assert!(
        !finished(streaming).await,
        "the cut stream never claims completion"
    );

    // T32: the host's Terminate kills the worker left behind and proves the
    // whole recorded group gone; only then is anything released.
    let (status, _) = status_until(
        || roles.status(&deployment),
        |state| state == "failed",
        Duration::from_secs(40),
    );
    assert_eq!(status["suspended"], false, "not an operator stop: {status}");
    wait_gone(worker, Duration::from_secs(5));
    {
        let store = keystone_store::Store::open(&roles.server_state.join("srv.sqlite3")).unwrap();
        let evidence = store.journal_evidence_of(&deployment).unwrap();
        assert!(
            evidence
                .iter()
                .any(|entry| entry.contains("exited (signal 9)")),
            "{evidence:?}"
        );
        assert!(
            store.pending_dispatches(&deployment).unwrap().is_empty(),
            "request leases left charged"
        );
        assert!(store.resource_snapshot().unwrap().owners.is_empty());
    }

    // Q5: the next request relaunches it on demand on the same host.
    roles.served_within(Duration::from_secs(60)).await;
    let launches = roles.launches();
    assert_eq!(launches.len(), 2, "relaunched on demand: {launches:?}");
    assert!(alive(launches[1]));
}

/// #226 (SPEC §13.3 / T21): a remote launch whose engine exits before
/// readiness keeps its engine log readable through the management API after
/// the host's Terminate released its claim and the server released the
/// launch.
// T21
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_launch_that_failed_before_ready_serves_its_engine_log() {
    let roles = TwoRoles::new();
    std::fs::write(roles.root.path().join("engine/fail.before.ready"), "").unwrap();
    let (_server, _host, host_id) = roles.enrolled();
    let deployment = roles.deploy(&host_id, false);
    let (status, _) = status_until(
        || roles.status(&deployment),
        |state| state == "failed",
        Duration::from_secs(40),
    );
    assert_eq!(roles.launches().len(), 1, "{status}");
    let (code, body) = roles.engine_log(&deployment).await;
    assert_eq!(code, 200, "{body}");
    let text = body["text"].as_str().unwrap();
    assert!(text.contains(FAILED_BEFORE_READY), "{text}");
    assert_eq!(body["host_id"], host_id.as_str(), "{body}");
}
