//! Owner decision 2026-09-25: commands that read records print an aligned,
//! human-readable table by default (terminal or not), like the docker CLI.
//! `--format json` prints the command's JSON result unchanged. Only the
//! rendering lives here; every view is built from that same JSON result, so
//! a table can never show something the JSON does not carry. Wide or nested
//! detail (latency distributions, fingerprints, development-control marks)
//! stays in the JSON.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::grammar::{Command, ListResource};

/// Host id to host name, from the server's host inventory.
pub type HostNames = BTreeMap<String, String>;

/// The record views that print as a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// `list hosts`
    Hosts,
    /// `list deployments`
    Deployments,
    /// `list engines`: every host's published runtime profiles.
    Engines,
    /// `status deployment`
    Status,
    /// `engine list`: this machine's runtime profiles.
    LocalEngines,
    /// `engine detect`
    Detected,
}

impl View {
    /// The table view of a command, or `None` when it prints its JSON result
    /// (mutations, `inspect`, `validate`, `prune`, `drain`, `revoke`).
    pub fn of(command: &Command) -> Option<Self> {
        match command {
            Command::List { resource } => Some(match resource {
                ListResource::Hosts => View::Hosts,
                ListResource::Deployments => View::Deployments,
                ListResource::Engines => View::Engines,
            }),
            Command::Status { .. } => Some(View::Status),
            Command::EngineList => Some(View::LocalEngines),
            Command::EngineDetect { .. } => Some(View::Detected),
            _ => None,
        }
    }

    /// Views whose records name hosts by id only; the caller resolves names
    /// from the host inventory (best effort) before rendering.
    pub fn needs_host_names(self) -> bool {
        matches!(self, View::Deployments | View::Status)
    }
}

/// The host names in a `GET /management/v1/hosts` answer.
pub fn host_names(inventory: &Value) -> HostNames {
    inventory["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|host| {
            let id = host["host_id"].as_str()?;
            let name = host["name"].as_str().filter(|name| !name.is_empty())?;
            Some((id.to_owned(), name.to_owned()))
        })
        .collect()
}

/// Render `value` (the command's JSON result) as the view's table.
pub fn render(view: View, value: &Value, names: &HostNames) -> String {
    match view {
        View::Hosts => hosts(value),
        View::Deployments => deployments(value, names),
        View::Engines => engines(value),
        View::Status => status(value, names),
        View::LocalEngines => local_engines(value),
        View::Detected => detected(value),
    }
}

/// Columns left-aligned, separated by three spaces, upper-case headers, no
/// trailing blanks. An empty result prints the header line only.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    columns(headers, rows, "   ", "")
}

/// [`table`] with its own column gap, every line led by `indent`.
fn columns(headers: &[&str], rows: &[Vec<String>], gap: &str, indent: &str) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(width) = widths.get_mut(i) {
                *width = (*width).max(cell.chars().count());
            }
        }
    }
    let mut out = String::new();
    let mut line = |cells: &mut dyn Iterator<Item = &str>| {
        let mut text = String::from(indent);
        for (i, cell) in cells.enumerate() {
            if i > 0 {
                text.push_str(gap);
            }
            text.push_str(cell);
            let pad = widths[i].saturating_sub(cell.chars().count());
            text.push_str(&" ".repeat(pad));
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(&mut headers.iter().copied());
    for row in rows {
        line(&mut row.iter().map(String::as_str).take(headers.len()));
    }
    out
}

/// Bytes in GiB with one decimal (`12.5 GiB`).
pub fn gib(bytes: i64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// Milliseconds as seconds (`600s`, `1.5s`).
pub fn seconds(ms: i64) -> String {
    if ms % 1000 == 0 {
        format!("{}s", ms / 1000)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// A host by name; its id when the inventory has no name for it.
pub fn host_label(id: &str, names: &HostNames) -> String {
    names.get(id).cloned().unwrap_or_else(|| id.to_owned())
}

/// One line of text: control characters (a multi-line error) become spaces
/// so they cannot break the alignment.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// A scalar cell: strings as they are, numbers as written, `-` for absent.
pub(crate) fn text(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::String(s) if s.is_empty() => "-".into(),
        Value::String(s) => clean(s),
        Value::Bool(b) => yes_no(*b),
        Value::Array(items) => list(items),
        other => clean(&other.to_string()),
    }
}

fn yes_no(flag: bool) -> String {
    if flag { "yes" } else { "no" }.into()
}

/// A list cell: names joined with commas, `-` when empty.
fn list(items: &[Value]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|item| match item {
            Value::String(s) => clean(s),
            Value::Object(o) => o
                .get("name")
                .or_else(|| o.get("deployment"))
                .or_else(|| o.get("id"))
                .and_then(Value::as_str)
                .map(clean)
                .unwrap_or_else(|| clean(&item.to_string())),
            other => clean(&other.to_string()),
        })
        .collect();
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(",")
    }
}

fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

/// SPEC §4.1 / ADR 0017: a host's standing, most severe first.
fn host_state(host: &Value) -> &'static str {
    let session = &host["session"];
    if host["revoked"] == true {
        "revoked"
    } else if host["online"] != true {
        "offline"
    } else if session["unresponsive"] == true {
        "unresponsive"
    } else if session["drain_pending"] == true {
        "draining"
    } else if session["reconciled"] == false {
        "reconciling"
    } else {
        "online"
    }
}

fn hosts(value: &Value) -> String {
    let rows: Vec<Vec<String>> = value["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|host| {
            let id = host["host_id"].as_str().unwrap_or("-");
            let name = host["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or(id);
            let (gpu, ram) = match host["session"]["domains"]
                .as_array()
                .filter(|d| !d.is_empty())
            {
                Some(domains) => memory_columns(domains),
                None => ("-".into(), "-".into()),
            };
            let engines = host["session"]["profiles"]
                .as_array()
                .map(|p| list(p))
                .unwrap_or_else(|| "-".into());
            vec![
                clean(name),
                host_state(host).into(),
                yes_no(host["eligible"] == true),
                text(&host["binary_version"]),
                text(&host["compatibility"]),
                gpu,
                ram,
                engines,
            ]
        })
        .collect();
    let mut out = table(
        &[
            "NAME",
            "STATE",
            "ELIGIBLE",
            "VERSION",
            "COMPATIBILITY",
            "GPU (FREE / TOTAL)",
            "RAM (FREE / TOTAL)",
            "ENGINES",
        ],
        &rows,
    );
    // SPEC §7.2 (found live 2026-10-09): a host whose limits plus reserve
    // exceed the memory it had available says so below the table.
    for host in value["hosts"].as_array().into_iter().flatten() {
        let id = host["host_id"].as_str().unwrap_or("-");
        let name = host["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .unwrap_or(id);
        for warning in host["session"]["memory_warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            out.push_str(&format!("warning: {}: {}\n", clean(name), clean(warning)));
        }
        // ADR 0033 §1: a profile whose LMCache changed since `engine add`.
        for profile in host["session"]["profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["installation"]["lmcache"]["state"] == "drifted")
        {
            out.push_str(&format!(
                "warning: {}: LMCache of profile {} drifted from its registration: measured {}\n",
                clean(name),
                text(&profile["name"]),
                text(&profile["installation"]["lmcache"]["observed_digest"])
            ));
        }
        // ADR 0037 §13: a host role whose latest report says tracing is on
        // gets its line; off (the default) stays out of the table and is in
        // the JSON output.
        if host["tracing"]["on"] == true {
            let line = crate::role_tracing::status_line(host).unwrap_or_default();
            out.push_str(&format!("{}: {line}\n", clean(name)));
        }
    }
    out
}

/// SPEC §7.2, ADR 0019 (found live 2026-11-14): a discrete GPU's own memory
/// and host RAM are separate pools, and only GPU memory decides whether a
/// model fits on the card, so they are never added together (a 16 GB card
/// beside 61 GiB of RAM read as 77 GiB). A host with no device domain (a
/// unified-memory machine such as a GB10) has one pool, shown under GPU.
fn memory_columns(domains: &[Value]) -> (String, String) {
    let usable: Vec<&Value> = domains
        .iter()
        .filter(|d| number(&d["capacity_bytes"]).is_some_and(|c| c > 0))
        .collect();
    let pair = |gpu: Option<bool>| {
        let sum = |key: &str| {
            usable
                .iter()
                .filter(|d| gpu.is_none_or(|gpu| (d["kind"] == "device") == gpu))
                .filter_map(|d| number(&d[key]))
                .sum::<i64>()
        };
        format!(
            "{} / {}",
            gib(sum("available_bytes")),
            gib(sum("capacity_bytes"))
        )
    };
    if usable.iter().any(|d| d["kind"] == "device") {
        (pair(Some(true)), pair(Some(false)))
    } else {
        (pair(None), "unified".into())
    }
}

/// The hosts an instance runs on, by name: its placed host, or every member
/// host of a group (ADR 0028 §15: a group records no placed host).
fn hosts_of(instance: &Value, names: &HostNames) -> Vec<String> {
    match instance["members"].as_array() {
        Some(members) => members
            .iter()
            .filter_map(|m| m["host"].as_str())
            .map(|id| host_label(id, names))
            .collect(),
        None => instance["host_id"]
            .as_str()
            .map(|id| host_label(id, names))
            .into_iter()
            .collect(),
    }
}

/// The distinct hosts a deployment's instances are placed on, by name.
pub(crate) fn instance_hosts(deployment: &Value, names: &HostNames) -> String {
    let mut seen: Vec<String> = Vec::new();
    for instance in deployment["instances"].as_array().into_iter().flatten() {
        for label in hosts_of(instance, names) {
            if !seen.contains(&label) {
                seen.push(label);
            }
        }
    }
    if seen.is_empty() {
        "-".into()
    } else {
        seen.join(",")
    }
}

pub(crate) fn ready(deployment: &Value) -> String {
    format!(
        "{}/{}",
        number(&deployment["ready_instances"]).unwrap_or(0),
        number(&deployment["desired_instances"]).unwrap_or(0)
    )
}

// Owner decision 2026-09-26: KIND is always "model" today and DESIRED is
// operator intent, not what is happening; both stay out of the table. STATE
// alone is the store's already-derived `observed_state` (SPEC §§6.1, 6.4;
// see the comment on `OBSERVED_STATE` in capyctl-store's snapshot query), which
// reads the desired/observed combination for us: a crash reads `failed`, a
// stop in flight reads `stopping`, a park in flight reads `parking`, and so
// on, never a bare `stopped` that could mean either intent or failure.
// `--format json` is unchanged: both fields stay in the JSON result.
fn deployments(value: &Value, names: &HostNames) -> String {
    let rows: Vec<Vec<String>> = value
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            vec![
                text(&d["name"]),
                text(&d["observed_state"]),
                ready(d),
                text(&d["revision"]),
                instance_hosts(d, names),
            ]
        })
        .collect();
    table(&["NAME", "STATE", "READY", "REVISION", "HOSTS"], &rows)
}

/// A startup reservation: on a discrete GPU the card's figure with the host
/// RAM beside it (ADR 0019 §3), else the one pool's.
pub(crate) fn startup(startup: &Value) -> String {
    match (
        number(&startup["device_bytes"]),
        number(&startup["host_bytes"]),
    ) {
        (Some(device), Some(host)) => format!("{} (+{} RAM)", gib(device), gib(host)),
        _ => number(&startup["bytes"])
            .map(gib)
            .unwrap_or_else(|| "-".into()),
    }
}

/// #219 (ADR 0019 §3): a card whose startup charge is above its managed
/// limit (`over_limit`), on which no start is ever admitted. It names the
/// host and card the revision was resolved on; another GPU or host may hold
/// the start.
pub(crate) fn startup_over_limit(startup: &Value, names: &HostNames) -> Option<String> {
    let over = &startup["over_limit"];
    let (bytes, limit) = (number(&over["bytes"])?, number(&over["limit_bytes"])?);
    Some(format!(
        "a start on {} of host {} needs {}, above the {} it manages, so it cannot start \
         there; on a card the start is charged engine_config.memory.startup (the request \
         when unset) plus the engine's CUDA context",
        clean(over["domain"].as_str()?),
        clean(&host_label(over["host"].as_str()?, names)),
        gib(bytes),
        gib(limit)
    ))
}

pub(crate) fn operation(op: &Value) -> String {
    if !op.is_object() {
        return "-".into();
    }
    let mut out = format!("{} {}", text(&op["kind"]), text(&op["state"]));
    if let Some(code) = op["error_code"].as_str() {
        out.push_str(&format!(" ({})", clean(code)));
    }
    out
}

/// An instance's LAST ERROR: the error it recorded (a placement refusal),
/// else, when its latest operation failed, that failure's code and the first
/// line of its message.
fn last_error(instance: &Value) -> String {
    if let Some(error) = instance["last_error"].as_str().filter(|e| !e.is_empty()) {
        return clean(error);
    }
    let op = &instance["latest_operation"];
    if op["state"] != "failed" {
        return "-".into();
    }
    let message = op["reason"].as_str().and_then(|r| r.lines().next());
    match (op["error_code"].as_str(), message) {
        (Some(code), Some(message)) => clean(&format!("{code}: {message}")),
        (Some(code), None) => clean(code),
        (None, Some(message)) => clean(message),
        (None, None) => "failed".into(),
    }
}

/// ADR 0028 §15: a group instance's block: its engine and shape, the head's
/// rendezvous address, the peer transport (ADR 0028 §13: unauthenticated),
/// one row per member in rank order, each member host's check warnings, and
/// a line for each member that still holds its charge on a host that has not
/// proven it gone. `None` for a single-host instance.
fn group(instance: &Value, names: &HostNames) -> Option<String> {
    let members = instance["members"].as_array()?;
    let hosts = members.len();
    let mut out = format!(
        "Group of instance {}: {}, TP {} x PP {} on {hosts} host{}\n",
        text(&instance["index"]),
        text(&instance["engine"]),
        text(&instance["topology"]["tensor_parallel"]),
        text(&instance["topology"]["pipeline_parallel"]),
        if hosts == 1 { "" } else { "s" },
    );
    out.push_str(&format!(
        "  {:<14} {}\n",
        "rendezvous",
        text(&instance["rendezvous"])
    ));
    out.push_str(&format!(
        "  {:<14} {} (keep group hosts on a private link)\n",
        "peer transport",
        text(&instance["peer_transport"])
    ));
    let charge = |m: &Value| match number(&m["reservation"]["bytes"]) {
        Some(bytes) => format!("{} {}", gib(bytes), text(&m["reservation"]["phase"])),
        None => "-".into(),
    };
    let label = |m: &Value| host_label(m["host"].as_str().unwrap_or("-"), names);
    let rows: Vec<Vec<String>> = members
        .iter()
        .map(|m| {
            vec![
                text(&m["node_rank"]),
                label(m),
                text(&m["role"]),
                text(&m["state"]),
                text(&m["processes"]),
                charge(m),
                text(&m["residency"]),
                text(&m["last_error"]),
            ]
        })
        .collect();
    out.push('\n');
    out.push_str(&columns(
        &[
            "RANK",
            "HOST",
            "ROLE",
            "STATE",
            "PROCESSES",
            "CHARGED",
            "RESIDENCY",
            "LAST ERROR",
        ],
        &rows,
        "  ",
        "  ",
    ));
    let mut notes = Vec::new();
    for m in members {
        let warnings: Vec<String> = m["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(clean)
            .collect();
        if !warnings.is_empty() {
            notes.push(("warnings", format!("{}: {}", label(m), warnings.join(", "))));
        }
    }
    // ADR 0028 §11 (Task 8 concern): why capacity is held. An uncertain
    // member is never released on time alone.
    for m in members.iter().filter(|m| m["state"] == "uncertain") {
        let held = number(&m["reservation"]["bytes"]).map_or_else(|| "its share".into(), gib);
        notes.push((
            "held",
            format!(
                "rank {} on {} keeps {held} charged until its host proves it gone",
                text(&m["node_rank"]),
                label(m),
            ),
        ));
    }
    if !notes.is_empty() {
        out.push('\n');
        for (name, note) in notes {
            out.push_str(&format!("  {name:<8}  {note}\n"));
        }
    }
    Some(out)
}

fn status(value: &Value, names: &HostNames) -> String {
    let d = value;
    let startup = startup(&d["startup"]);
    let initialize = number(&d["timeouts"]["initialize_ms"])
        .map(seconds)
        .unwrap_or_else(|| "-".into());
    // KIND and DESIRED stay out of the summary table; a deferred Stop shows
    // its desired intent separately from the still-starting observed state.
    let mut out = table(
        &[
            "NAME",
            "STATE",
            "READY",
            "REVISION",
            "STARTUP",
            "INITIALIZE",
            "LAST OPERATION",
        ],
        &[vec![
            text(&d["name"]),
            text(&d["observed_state"]),
            ready(d),
            text(&d["revision"]),
            startup,
            initialize,
            operation(&d["latest_operation"]),
        ]],
    );
    // Found live 2026-10-03: a start that waits (for memory, a measurement)
    // or a checkpoint the host cannot measure says why here, not only in
    // the JSON.
    let mut notes = Vec::new();
    // ADR 0008 / T34: failed downloads retain their safe host-side context.
    for source in d["model_sources"].as_array().into_iter().flatten() {
        if source["state"] == "failed" {
            let reason = source["reason"].as_str().unwrap_or("failed");
            let detail = source["detail"].as_str().unwrap_or("");
            notes.push(format!(
                "Source      {}: {}{}",
                clean(source["host_id"].as_str().unwrap_or("unknown")),
                clean(reason),
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", clean(detail))
                }
            ));
        }
    }
    let op = &d["latest_operation"];
    if op["state"] == "pending" {
        // SPEC §6.4 / T10: the raw operation name alone does not explain
        // why an accepted Stop can still show an engine loading.
        if op["kind"] == "administrative_stop_deferred" {
            notes.push(format!("Desired     {}", text(&d["desired_state"])));
            notes.push(
                "Stop        accepted; cleanup waits for recorded, verifiable process ownership, \
                 not model readiness; older hosts may defer until initialization settles. \
                 Resources remain charged until verified exit."
                    .into(),
            );
        }
        if let Some(reason) = op["reason"].as_str().and_then(|r| r.lines().next()) {
            notes.push(format!("Waiting     {}: {}", operation(op), clean(reason)));
        }
    }
    // #219: a start the card it was resolved on can never admit says so
    // before it is refused.
    if let Some(note) = startup_over_limit(&d["startup"], names) {
        notes.push(format!("Startup     {note}"));
    }
    // ADR 0014 §7 (found live on a 16 GB card): a checkpoint that measured
    // to its digest but whose weights do not resolve the revision says why,
    // not that it could not be measured.
    if let Some(diagnostic) = d["checkpoint_digest"]["diagnostic"].as_str() {
        notes.push(if d["checkpoint_digest"]["state"] == "unusable" {
            format!(
                "Checkpoint  unusable: the memory does not resolve with the measured weights ({}); deploy a corrected configuration",
                clean(diagnostic)
            )
        } else {
            format!("Checkpoint  could not be measured ({})", clean(diagnostic))
        });
    }
    // Found live 2026-10-04: a declared fingerprint that is a weight file's
    // hash, not CapyCTL's checkpoint digest, says which value is expected.
    let digest = &d["checkpoint_digest"];
    if digest["state"] == "mismatch" {
        if let (Some(declared), Some(measured)) =
            (digest["expected"].as_str(), digest["digest"].as_str())
        {
            notes.push(format!(
                "Checkpoint  mismatch: declared {}, measured {}. model.content_fingerprint is \
                 CapyCTL's checkpoint digest (over every file under the model directory), not \
                 a file hash: set it to the measured value, or leave it out",
                clean(declared),
                clean(measured)
            ));
        }
    }
    // ADR 0014 amendment A19: a launch whose parked charge grew past its
    // host's `parked_growth_limit` says so, and that its park is a stop.
    for growth in d["parked"]["growth"].as_array().into_iter().flatten() {
        let action = match growth["state"].as_str() {
            Some("past_limit") => "its next park stops it (parked_growth)",
            Some("stopped") => {
                "it was stopped instead of parked (parked_growth); its next start is fresh"
            }
            _ => continue,
        };
        let (Some(first), Some(last)) = (
            number(&growth["first_bytes"]),
            number(&growth["last_bytes"]),
        ) else {
            continue;
        };
        let limit = number(&growth["limit_bytes"])
            .map(|bytes| format!(", limit +{}", gib(bytes)))
            .unwrap_or_default();
        notes.push(format!(
            "Parked      instance {}: the parked charge grew from {} to {}{limit}; {action}",
            text(&growth["instance"]),
            gib(first),
            gib(last),
        ));
    }
    // ADR 0014 §7 (amendment of 2026-10-08): a recorded digest that was not
    // measured in full says where it came from; never trusted silently. The
    // JSON carries `provenance` for every stored digest, `measured` included.
    if digest["state"] == "recorded" {
        match digest["provenance"].as_str() {
            Some("fetched") => notes.push(
                "Checkpoint  digest fetched: built from the file hashes verified while \
                 CapyCTL downloaded it, not read again"
                    .into(),
            ),
            Some("declared_trusted") => notes.push(
                "Checkpoint  digest declared and trusted by this host's policy \
                 (checkpoints.trust_declared_digest), not measured; a changed file is \
                 measured in full"
                    .into(),
            ),
            _ => {}
        }
    }
    if !notes.is_empty() {
        out.push('\n');
        for note in notes {
            out.push_str(&note);
            out.push('\n');
        }
    }
    let instances: Vec<Vec<String>> = d["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| {
            let host = Some(hosts_of(i, names).join(","))
                .filter(|hosts| !hosts.is_empty())
                .unwrap_or_else(|| "-".into());
            let devices = match &i["devices"] {
                Value::Object(o) if o.is_empty() => "-".into(),
                Value::Object(o) => clean(&Value::Object(o.clone()).to_string()),
                other => text(other),
            };
            vec![
                text(&i["index"]),
                host,
                text(&i["observed_state"]),
                text(&i["lifecycle"]),
                devices,
                last_error(i),
            ]
        })
        .collect();
    out.push('\n');
    out.push_str(&table(
        &[
            "INSTANCE",
            "HOST",
            "STATE",
            "LIFECYCLE",
            "DEVICES",
            "LAST ERROR",
        ],
        &instances,
    ));
    // ADR 0028 §13, §15: each group instance's plan, its members on their
    // own hosts, and the peer transport, which nothing authenticates.
    for instance in d["instances"].as_array().into_iter().flatten() {
        if let Some(block) = group(instance, names) {
            out.push('\n');
            out.push_str(&block);
        }
    }
    // ADR 0035 §1a, §5: an instance on several GPUs of one host, or under
    // `topology: auto`: its tensor-parallel size and GPUs, and that its
    // collectives listen on loopback, unauthenticated there.
    let topology: Vec<String> = d["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(topology_line)
        .collect();
    if !topology.is_empty() {
        out.push('\n');
        for line in topology {
            out.push_str(&line);
        }
        if d["instances"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|i| i["collectives"] == "loopback")
        {
            out.push_str(
                "Collectives  loopback (the ranks' collective listeners are on this host's \
                 loopback, unauthenticated there)\n",
            );
        }
    }
    // ADR 0031 §6, SPEC §10: each instance's cancelled requests still charged,
    // and what settles them.
    let cancelling: Vec<String> = d["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(cancelling_line)
        .collect();
    if !cancelling.is_empty() {
        out.push('\n');
        for line in cancelling {
            out.push_str(&line);
        }
    }
    // ADR 0033 §9: each instance's LMCache, on with its pool, charge and
    // server, or off with why.
    let lmcache: Vec<String> = d["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(lmcache_line)
        .collect();
    if !lmcache.is_empty() {
        out.push('\n');
        for line in lmcache {
            out.push_str(&line);
        }
    }
    // ADR 0037 §13: each instance's engine tracing, on or off with why.
    let tracing: Vec<String> = d["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(engine_tracing_line)
        .collect();
    if !tracing.is_empty() {
        out.push('\n');
        for line in tracing {
            out.push_str(&line);
        }
    }
    // ADR 0037 §13: the role's own tracing, `tracing: off` or on with its
    // endpoint, spans dropped and the last export error.
    if let Some(line) = crate::role_tracing::status_line(d) {
        out.push_str(&format!("\n{line}\n"));
    }
    if let Some(engine) = d["engine"].as_str() {
        out.push_str(&format!("\nEngine  {engine}\n"));
    } else if d["installation"].is_object() {
        let i = &d["installation"];
        out.push_str(&format!(
            "\nEngine  {} {} ({})\n",
            text(&i["profile"]),
            text(&i["version"]),
            text(&i["executable"])
        ));
        if let Some(note) = d["engine_note"].as_str() {
            out.push_str(&format!("note: {note}\n"));
        }
        // ADR 0033 §1: LMCache in the engine's environment changed since
        // `engine add` registered it.
        if let Some(line) = lmcache_drift(&i["lmcache"]) {
            out.push_str(&line);
        }
    }
    if let Some(line) = parsers(&d["parsers"]) {
        // Under the engine line when there is one, else after a blank line.
        if !(d["engine"].is_string() || d["installation"].is_object()) {
            out.push('\n');
        }
        out.push_str(&line);
    }
    // ADR 0030 §1: a deployment serving decision models says so; chat, the
    // default, adds no line. ADR 0036 §1: an embeddings deployment adds its
    // engine version's certification: `API     embeddings (certified)`.
    if let Some(api) = d["api"].as_str() {
        if !(d["engine"].is_string() || d["installation"].is_object() || d["parsers"].is_object()) {
            out.push('\n');
        }
        match d["certification"].as_str() {
            Some(certification) => out.push_str(&format!(
                "API     {} ({})\n",
                clean(api),
                clean(certification)
            )),
            None => out.push_str(&format!("API     {}\n", clean(api))),
        }
    }
    // ADR 0014 amendment A14: a hybrid model's state cache holds fewer
    // running requests than the deployment asked for.
    if let Some(limit) = d["context"]["running_limit"].as_u64() {
        out.push_str(&format!(
            "Running limited to {limit} request{} by the state cache\n",
            if limit == 1 { "" } else { "s" }
        ));
    }
    if let Some(line) = streams(&d["context"]["streams"]) {
        out.push_str(&line);
    }
    // ADR 0039 §3, §7: an uncertified TensorFold native version or
    // checkpoint runs with these notes; nothing is refused for them.
    for note in d["notes"].as_array().into_iter().flatten() {
        out.push_str(&format!("note: {}\n", text(note)));
    }
    out
}

/// ADR 0031 §6, SPEC §10: one instance's cancelled requests, shown only when
/// it has some: `Instance 0  cancelling: 2 (settles ...)`. Amended
/// 2026-10-21: on an engine with an idle signal, those cancelled before the
/// engine answered them settle at the next stop or restart, and the line
/// says how many settle each way.
fn cancelling_line(instance: &Value) -> Option<String> {
    let requests = &instance["requests"];
    let count = number(&requests["cancelling"]).filter(|n| *n > 0)?;
    const UNANSWERED: &str = "cancelled before the engine answered";
    let settles = match requests["cancelling_settles"].as_str() {
        Some("stop") => {
            " (settles at the next stop or restart: the engine reports no idle signal)".to_owned()
        }
        Some("idle_signal") => {
            let at_stop = number(&requests["settle_at_stop"])
                .unwrap_or(0)
                .clamp(0, count);
            match count - at_stop {
                _ if at_stop == 0 => " (settles on the engine's idle signal)".to_owned(),
                0 => format!(" (settles at the next stop or restart: {UNANSWERED})"),
                when_idle => format!(
                    " ({when_idle} {} on the engine's idle signal; {at_stop} at the next stop \
                     or restart: {UNANSWERED})",
                    if when_idle == 1 { "settles" } else { "settle" }
                ),
            }
        }
        _ => String::new(),
    };
    Some(format!(
        "Instance {}  cancelling: {count}{settles}\n",
        text(&instance["index"])
    ))
}

/// ADR 0035 §1a, §5: one instance's tensor-parallel line, absent on one GPU
/// without `topology: auto`: `Instance 0  TP auto (2) on gpu0, gpu1` for a
/// placed `auto` instance, `TP auto` before it is placed, `TP 2` for a
/// stated size.
fn topology_line(instance: &Value) -> Option<String> {
    let topology = instance.get("topology").filter(|t| t.is_object())?;
    // A group's flattened topology is a mapping of its own dimensions.
    if instance.get("members").is_some() {
        return None;
    }
    let placed = topology["tensor_parallel"].as_u64();
    let size = match (&topology["requested"], placed) {
        (Value::String(auto), Some(n)) => format!("{} ({n})", clean(auto)),
        (Value::String(auto), None) => clean(auto),
        (Value::Number(n), _) => n.to_string(),
        (_, Some(n)) => n.to_string(),
        _ => return None,
    };
    let on = topology["devices"]
        .as_array()
        .filter(|devices| !devices.is_empty())
        .map(|devices| {
            format!(
                " on {}",
                devices.iter().map(text).collect::<Vec<_>>().join(", ")
            )
        })
        .unwrap_or_default();
    Some(format!(
        "Instance {}  TP {size}{on}\n",
        text(&instance["index"])
    ))
}

/// ADR 0037 §13: one instance's engine tracing line, absent when status has
/// none: `Instance 0  engine tracing: on` or `... off (<reason>)`.
fn engine_tracing_line(instance: &Value) -> Option<String> {
    let tracing = instance.get("engine_tracing").filter(|t| t.is_object())?;
    let index = text(&instance["index"]);
    Some(match tracing["state"].as_str() {
        Some("on") => format!("Instance {index}  engine tracing: on\n"),
        _ => format!(
            "Instance {index}  engine tracing: off ({})\n",
            text(&tracing["reason"])
        ),
    })
}

/// ADR 0033 §9: one instance's LMCache line, absent when status has none:
/// `LMCache   instance 0 on: pool 4.0 GiB, ...` or `... off: <why>`. ADR
/// 0034 §4: the pool names its basis (`pool 8.0 GiB (auto: one
/// 32,768-token context of qwen3 at 144 KiB per token)`), and its warning
/// follows on its own line; §3a: an uncertified run says so, `on
/// (uncertified: <why>)`. A launch planned before ADR 0034 shows neither.
fn lmcache_line(instance: &Value) -> Option<String> {
    let lmcache = instance.get("lmcache").filter(|l| l.is_object())?;
    let index = text(&instance["index"]);
    if lmcache["state"] != "on" {
        return Some(format!(
            "LMCache   instance {index} off: {}\n",
            text(&lmcache["message"])
        ));
    }
    let mut parts = Vec::new();
    if let Some(pool) = number(&lmcache["pool_bytes"]) {
        let basis = lmcache["pool_basis"]
            .as_str()
            .map(|basis| format!(" ({})", clean(basis)))
            .unwrap_or_default();
        parts.push(format!("pool {}{basis}", gib(pool)));
    }
    if let Some(used) = number(&lmcache["used_bytes"]) {
        parts.push(format!("used {}", gib(used)));
    }
    if let Some(overhead) = number(&lmcache["overhead_bytes"]) {
        parts.push(format!(
            "overhead {} ({})",
            gib(overhead),
            if lmcache["measured"] == true {
                "measured"
            } else {
                "allowance"
            }
        ));
    }
    if let Some(device) = number(&lmcache["device_bytes"]).filter(|d| *d > 0) {
        parts.push(format!("GPU {}", gib(device)));
    }
    if let Some(charge) = number(&lmcache["charge_bytes"]) {
        parts.push(format!("charged {}", gib(charge)));
    }
    if let Some(server) = lmcache["server"].as_str() {
        parts.push(format!("server {}", clean(server)));
    }
    match (number(&lmcache["hits"]), number(&lmcache["lookups"])) {
        (Some(hits), Some(lookups)) => parts.push(format!("{hits} hits / {lookups} lookups")),
        (Some(hits), None) => parts.push(format!("{hits} hits")),
        _ => {}
    }
    let on = match lmcache["uncertified"].as_str() {
        Some(why) => format!("on (uncertified: {})", clean(why)),
        None => "on".to_owned(),
    };
    let mut line = format!("LMCache   instance {index} {on}: {}\n", parts.join(", "));
    if let Some(warning) = lmcache["warning"].as_str() {
        line.push_str(&format!("warning: {}\n", clean(warning)));
    }
    Some(line)
}

/// ADR 0034 §§3a, 4: what `deploy` warns about one instance's LMCache: an
/// uncertified run, and a pool short of one full context or shrunk to the
/// room left. Empty when there is nothing to warn about.
pub fn lmcache_warnings(instance: &Value) -> Vec<String> {
    let lmcache = &instance["lmcache"];
    if lmcache["state"] != "on" {
        return Vec::new();
    }
    let index = text(&instance["index"]);
    let mut warnings = Vec::new();
    if let Some(why) = lmcache["uncertified"].as_str() {
        warnings.push(format!(
            "instance {index}: LMCache runs uncertified: {}",
            clean(why)
        ));
    }
    if let Some(warning) = lmcache["warning"].as_str() {
        warnings.push(format!("instance {index}: {}", clean(warning)));
    }
    warnings
}

/// ADR 0033 §1: LMCache drifted from the registration `engine add` made,
/// as an installation view reports it (`state: drifted`).
fn lmcache_drift(view: &Value) -> Option<String> {
    (view["state"] == "drifted").then(|| {
        format!(
            "LMCache drifted from its registration: registered {}, measured {}\n",
            text(&view["digest"]),
            text(&view["observed_digest"])
        )
    })
}

/// ADR 0023 §4 (amended 2026-10-03): the requests a TensorFold launch decodes
/// together, one line, absent for other engines.
fn streams(s: &Value) -> Option<String> {
    let source = s["source"].as_str()?;
    let whose = match source {
        "declared" => "engine_config.max_concurrent_requests",
        "default" => "CapyCTL default",
        "extra_args" => "from extra_args",
        "host_fixed" => "from host-fixed args",
        other => other,
    };
    let reason = s["reason"]
        .as_str()
        .map(|r| format!(": {}", clean(r)))
        .unwrap_or_default();
    Some(match s["count"].as_u64() {
        Some(1) => format!("Streams 1 request at a time ({whose}){reason}\n"),
        Some(n) => format!("Streams up to {n} requests decoded together ({whose}){reason}\n"),
        None => format!(
            "Streams set by {}{reason}\n",
            whose.trim_start_matches("from ")
        ),
    })
}

/// ADR 0024: the parsers a launch passes, one line, absent for an engine
/// without a parser setting.
fn parsers(p: &Value) -> Option<String> {
    if !p.is_object() {
        return None;
    }
    let one = |c: &Value| match (c["name"].as_str(), c["source"].as_str()) {
        (Some(name), _) => clean(name),
        (None, Some("extra_args")) => "from extra_args".into(),
        (None, Some("host_fixed")) => "from host-fixed args".into(),
        (None, Some("on_host")) => "chosen on the host".into(),
        (None, Some("off")) => "off".into(),
        _ => "none".into(),
    };
    let family = p["family"]
        .as_str()
        .map(|f| format!(" (model family {})", clean(f)))
        .unwrap_or_default();
    Some(format!(
        "Parsers tool calls: {}, reasoning: {}{family}\n",
        one(&p["tool_call"]),
        one(&p["reasoning"])
    ))
}

fn engines(value: &Value) -> String {
    let rows: Vec<Vec<String>> = value["engines"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let host = e["host"]
                .as_str()
                .filter(|n| !n.is_empty())
                .or_else(|| e["host_id"].as_str())
                .unwrap_or("-");
            let state = if e["retiring"] == true {
                "retiring"
            } else if e["online"] == true {
                "online"
            } else {
                "offline"
            };
            vec![
                clean(host),
                text(&e["profile"]),
                text(&e["engine"]),
                version_cell(e),
                text(&e["custom"]),
                text(&e["deep_park"]),
                lmcache_cell(&e["lmcache"]),
                // ADR 0031 §6, §7, ADR 0038 §2: a custom engine's idle signal
                // and engine key; TensorRT-LLM's are `none`.
                text(&e["idle_signal"]),
                text(&e["engine_key"]),
                state.into(),
                text(&e["deployments"]),
            ]
        })
        .collect();
    table(
        &[
            "HOST",
            "PROFILE",
            "ENGINE",
            "VERSION",
            "CUSTOM",
            "DEEP PARK",
            "LMCACHE",
            "IDLE SIGNAL",
            "ENGINE KEY",
            "STATE",
            "DEPLOYMENTS",
        ],
        &rows,
    )
}

/// ADR 0033 §9: the registered LMCache version, or `off (<reason>)`; `-`
/// where a row carries no LMCache view (a server older than 0.1.7).
fn lmcache_cell(view: &Value) -> String {
    match view["state"].as_str() {
        Some("on") => text(&view["version"]),
        Some("off") => format!(
            "off ({})",
            clean(view["reason"].as_str().unwrap_or("unknown"))
        ),
        _ => "-".into(),
    }
}

/// ADR 0039 §1: a row's engine, with its TensorFold line when it states one
/// (`tensorfold (native)`, `tensorfold (python)`).
fn engine_cell(row: &Value) -> String {
    match row["line"].as_str() {
        Some(line) => format!("{} ({})", text(&row["engine"]), clean(line)),
        None => text(&row["engine"]),
    }
}

/// ADR 0039 §2, §3: each row's notes under the table, `note: <name>: <note>`
/// (the uncertified native version, the absent checksum list).
fn row_notes(rows: &Value, name: &str, notes: &str) -> String {
    let mut out = String::new();
    for row in rows.as_array().into_iter().flatten() {
        for note in row[notes].as_array().into_iter().flatten() {
            out.push_str(&format!("note: {}: {}\n", text(&row[name]), text(note)));
        }
    }
    out
}

/// ADR 0038 §2: the listed version, followed for TensorRT-LLM by the
/// companion versions its registration recorded, so a changed torch or
/// TensorRT shows in the listing.
fn version_cell(row: &Value) -> String {
    let version = text(&row["version"]);
    let companions: Vec<String> = row["companions"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, version)| format!("{} {}", clean(name), text(version)))
        .collect();
    if companions.is_empty() {
        version
    } else {
        format!("{version} ({})", companions.join(", "))
    }
}

fn local_engines(value: &Value) -> String {
    let rows: Vec<Vec<String>> = value["engines"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            vec![
                text(&e["profile"]),
                text(&e["source"]),
                engine_cell(e),
                version_cell(e),
                text(&e["custom"]),
                text(&e["deep_park"]),
                lmcache_cell(&e["lmcache"]),
                // ADR 0031 §6, §7, ADR 0038 §2: a custom engine's idle signal
                // and engine key; TensorRT-LLM's are `none`.
                text(&e["idle_signal"]),
                text(&e["engine_key"]),
                text(&e["published"]),
                text(&e["deployments"]),
            ]
        })
        .collect();
    let mut out = table(
        &[
            "PROFILE",
            "SOURCE",
            "ENGINE",
            "VERSION",
            "CUSTOM",
            "DEEP PARK",
            "LMCACHE",
            "IDLE SIGNAL",
            "ENGINE KEY",
            "PUBLISHED",
            "DEPLOYMENTS",
        ],
        &rows,
    );
    out.push_str(&row_notes(&value["engines"], "profile", "notes"));
    out
}

fn detected(value: &Value) -> String {
    let rows: Vec<Vec<String>> = value["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            vec![
                engine_cell(c),
                text(&c["version"]),
                text(&c["custom"]),
                text(&c["env"]),
                text(&c["source"]),
            ]
        })
        .collect();
    let mut out = table(
        &["ENGINE", "VERSION", "CUSTOM", "ENVIRONMENT", "SOURCE"],
        &rows,
    );
    // ADR 0039 §3: a detected native version that is not certified.
    for candidate in value["candidates"].as_array().into_iter().flatten() {
        if let Some(note) = candidate["note"].as_str() {
            out.push_str(&format!(
                "note: {}: {}\n",
                text(&candidate["env"]),
                clean(note)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // T44: display fingerprints remain literal terminal text; ESC cannot
    // turn an old or malformed version into a terminal control sequence.
    #[test]
    fn fingerprint_versions_are_literal_sanitized_table_cells() {
        let version = "1.1.0-dev+0f72a8695+loopfix café <build>";
        assert_eq!(version_cell(&json!({"version": version})), version);
        let shown = version_cell(&json!({"version": "\u{1b}[31mversion\nnext"}));
        assert!(!shown.contains('\u{1b}'));
        assert!(!shown.contains('\n'));
    }

    fn names() -> HostNames {
        host_names(&json!({"hosts": [
            {"host_id": "01HOSTA", "name": "gpu-a"},
            {"host_id": "01HOSTB", "name": ""},
        ]}))
    }

    // T34 / ADR 0008: the operator sees the safe source failure context.
    #[test]
    fn status_shows_source_failure_detail() {
        let detail =
            "creating store directory sources/.capyctl/partial: permission_denied (os error 13)";
        let value = json!({"name": "model", "model_sources": [{
            "host_id": "host", "state": "failed", "reason": "io_error", "detail": detail
        }]});
        let out = render(View::Status, &value, &HostNames::new());
        assert!(out.contains(&format!("io_error: {detail}")), "{out}");
    }

    // T46 (ADR 0035 §§1a, 5): each instance on several GPUs or under
    // `topology: auto` gets a line after the instances table, as status
    // JSON gives its `topology` (`multi_gpu_placement.rs` pins that JSON):
    // `TP auto (2) on gpu0, gpu1` for an `auto` instance placed at 2,
    // `TP auto` for one not placed, `TP 2 on ...` for a stated size, and
    // `TP auto (1) on gpu0` for an `auto` instance placed on one GPU. The
    // Collectives line follows when any instance's collectives are on
    // loopback, and only then.
    #[test]
    fn status_shows_each_instances_tensor_parallel_size_and_collectives() {
        let instance = |index: u32, topology: Value, loopback: bool| {
            let mut i = json!({"index": index, "host_id": "01HOSTA",
                "observed_state": "ready", "lifecycle": "active", "topology": topology});
            if loopback {
                i["collectives"] = json!("loopback");
            }
            i
        };
        let status = |instances: Vec<Value>| {
            render(
                View::Status,
                &json!({"name": "m", "observed_state": "ready", "revision": "1",
                    "instances": instances}),
                &names(),
            )
        };
        let tail = |out: &str| -> Vec<String> {
            out.lines()
                .skip_while(|line| !line.starts_with("Instance "))
                .map(str::to_owned)
                .collect()
        };
        let auto_two = json!({"requested": "auto", "tensor_parallel": 2,
            "devices": ["gpu0", "gpu1"]});
        let unplaced = json!({"requested": "auto"});
        let stated = json!({"requested": 2, "tensor_parallel": 2, "devices": ["gpu2", "gpu3"]});
        let auto_one = json!({"requested": "auto", "tensor_parallel": 1, "devices": ["gpu0"]});
        let out = status(vec![
            instance(0, auto_two, true),
            instance(1, unplaced.clone(), false),
            instance(2, stated, true),
            instance(3, auto_one.clone(), false),
        ]);
        assert_eq!(
            tail(&out),
            [
                "Instance 0  TP auto (2) on gpu0, gpu1",
                "Instance 1  TP auto",
                "Instance 2  TP 2 on gpu2, gpu3",
                "Instance 3  TP auto (1) on gpu0",
                "Collectives  loopback (the ranks' collective listeners are on this host's \
                 loopback, unauthenticated there)",
            ],
            "{out}"
        );
        let out = status(vec![
            instance(0, auto_one, false),
            instance(1, unplaced, false),
        ]);
        assert_eq!(
            tail(&out),
            ["Instance 0  TP auto (1) on gpu0", "Instance 1  TP auto"],
            "no instance on several GPUs, no collectives: {out}"
        );
    }

    // T46 (ADR 0035 §5): a deployment on one GPU without `auto` (status JSON
    // with no `topology` and no `collectives`) prints exactly what it printed
    // before: no TP line, no Collectives line.
    #[test]
    fn status_on_one_gpu_without_auto_is_unchanged() {
        let out = render(
            View::Status,
            &json!({"name": "chat", "kind": "model", "desired_state": "running",
                "observed_state": "ready", "ready_instances": 1, "desired_instances": 1,
                "revision": "3", "startup": {"bytes": 14_i64 << 30},
                "timeouts": {"initialize_ms": 600_000},
                "latest_operation": {"kind": "initialize", "state": "succeeded"},
                "instances": [{"index": 0, "host_id": "01HOSTA", "observed_state": "ready",
                    "lifecycle": "active",
                    "devices": [{"id": "gpu0", "sharing": "shared"}]}]}),
            &names(),
        );
        assert_eq!(
            out,
            "NAME   STATE   READY   REVISION   STARTUP    INITIALIZE   LAST OPERATION\n\
             chat   ready   1/1     3          14.0 GiB   600s         initialize succeeded\n\
             \n\
             INSTANCE   HOST    STATE   LIFECYCLE   DEVICES   LAST ERROR\n\
             0          gpu-a   ready   active      gpu0      -\n"
        );
    }

    // T10 (SPEC §6.4): keep observed loading distinct from stopped intent,
    // and explain the pending Stop even when the snapshot has no reason.
    #[test]
    fn status_explains_an_administrative_stop_deferred_during_loading() {
        let mut deployment = json!({
            "name": "chat", "desired_state": "stopped", "observed_state": "starting",
            "latest_operation": {"kind": "administrative_stop_deferred", "state": "pending"},
            "instances": []
        });
        let out = render(View::Status, &deployment, &HostNames::new());
        for expected in [
            "starting",
            "administrative_stop_deferred pending",
            "Desired     stopped",
            "recorded, verifiable process ownership",
            "not model readiness",
            "older hosts may defer until initialization settles",
            "charged until verified exit",
        ] {
            assert!(out.contains(expected), "{out}");
        }
        // An older snapshot may still report ready intent: do not invent a
        // stopped desired state that the server did not report.
        deployment["desired_state"] = json!("ready");
        let out = render(View::Status, &deployment, &HostNames::new());
        assert!(out.contains("Desired     ready"), "{out}");
        deployment["latest_operation"]["state"] = json!("succeeded");
        let out = render(View::Status, &deployment, &HostNames::new());
        assert!(!out.contains("cleanup waits"), "{out}");
    }

    #[test]
    fn columns_align_and_lines_carry_no_trailing_blanks() {
        let out = table(
            &["NAME", "STATE"],
            &[
                vec!["a-long-name".into(), "ready".into()],
                vec!["b".into(), "stopped".into()],
            ],
        );
        assert_eq!(
            out,
            "NAME          STATE\na-long-name   ready\nb             stopped\n"
        );
    }

    #[test]
    fn an_empty_result_prints_the_headers_only() {
        assert_eq!(
            render(View::Deployments, &json!([]), &HostNames::new()),
            "NAME   STATE   READY   REVISION   HOSTS\n"
        );
        let hosts = render(View::Hosts, &json!({"hosts": []}), &HostNames::new());
        assert_eq!(hosts.lines().count(), 1);
        assert!(hosts.starts_with("NAME   STATE   ELIGIBLE"));
        let detected = render(
            View::Detected,
            &json!({"candidates": []}),
            &HostNames::new(),
        );
        assert_eq!(
            detected,
            "ENGINE   VERSION   CUSTOM   ENVIRONMENT   SOURCE\n"
        );
    }

    #[test]
    fn host_ids_resolve_to_names_and_fall_back_to_the_id() {
        let names = names();
        assert_eq!(host_label("01HOSTA", &names), "gpu-a");
        // An empty name is no name.
        assert_eq!(host_label("01HOSTB", &names), "01HOSTB");
        assert_eq!(host_label("01HOSTC", &names), "01HOSTC");
        let out = render(
            View::Deployments,
            &json!([{"name": "chat", "kind": "model", "desired_state": "running",
                "observed_state": "ready", "ready_instances": 2, "desired_instances": 2,
                "revision": "3", "instances": [
                    {"index": 0, "host_id": "01HOSTA"},
                    {"index": 1, "host_id": "01HOSTC"},
                    {"index": 2, "host_id": "01HOSTA"}]}]),
            &names,
        );
        let row = out.lines().nth(1).unwrap();
        assert!(row.starts_with("chat   ready"), "{out}");
        assert!(row.ends_with("gpu-a,01HOSTC"), "{out}");
        assert!(row.contains("2/2"), "{out}");
        assert!(!out.contains("01HOSTA"), "{out}");
    }

    // Owner decision 2026-09-26: KIND (always "model") and DESIRED (operator
    // intent, not what is happening) are out of the table; STATE is the
    // store's already-derived `observed_state`, which must still say plainly
    // whether a deployment is stopped by intent, mid-transition, or failed,
    // with no DESIRED column to lean on.
    #[test]
    fn state_alone_distinguishes_stopped_failed_and_stopping_with_no_kind_or_desired_column() {
        let state = |observed: &str| {
            let out = render(
                View::Deployments,
                &json!([{"name": "d", "kind": "model", "desired_state": "ready",
                    "observed_state": observed, "ready_instances": 0, "desired_instances": 1,
                    "revision": "1", "instances": []}]),
                &HostNames::new(),
            );
            let row = out.lines().nth(1).unwrap().to_owned();
            row.split_whitespace().nth(1).unwrap().to_owned()
        };
        assert_eq!(state("stopped"), "stopped");
        assert_eq!(state("failed"), "failed");
        assert_eq!(state("stopping"), "stopping");
        assert_eq!(state("parked"), "parked");
        let out = render(
            View::Deployments,
            &json!([{"name": "d", "kind": "model", "desired_state": "ready",
                "observed_state": "ready", "ready_instances": 1, "desired_instances": 1,
                "revision": "1", "instances": []}]),
            &HostNames::new(),
        );
        assert!(!out.contains("KIND"), "{out}");
        assert!(!out.contains("DESIRED"), "{out}");
    }

    #[test]
    fn units_are_human() {
        assert_eq!(gib(0), "0.0 GiB");
        assert_eq!(gib(3 * (1 << 30) / 2), "1.5 GiB");
        assert_eq!(seconds(600_000), "600s");
        assert_eq!(seconds(1_500), "1.5s");
        let out = render(
            View::Hosts,
            &json!({"hosts": [{"host_id": "01HOSTA", "name": "gpu-a", "revoked": false,
                "online": true, "eligible": true, "binary_version": "0.1.0",
                "compatibility": "supported",
                "session": {"reconciled": true, "domains": [
                    {"available_bytes": 64_i64 << 30, "capacity_bytes": 128_i64 << 30}],
                    "profiles": [{"name": "vllm"}, {"name": "sglang"}]}}]}),
            &HostNames::new(),
        );
        assert!(out.contains("64.0 GiB / 128.0 GiB"), "{out}");
        assert!(out.contains("vllm,sglang"), "{out}");
        assert!(out
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("gpu-a   online   yes"));
    }

    // T07 (SPEC §7.2, ADR 0019; found live 2026-11-14): a discrete GPU's
    // memory and host RAM are separate columns, never one sum; a unified host
    // shows its single pool under GPU.
    #[test]
    fn hosts_show_gpu_memory_and_host_ram_separately() {
        let host = |name: &str, domains: Value| {
            json!({"host_id": name, "name": name, "revoked": false, "online": true,
                "eligible": true, "binary_version": "0.1.0", "compatibility": "supported",
                "session": {"reconciled": true, "domains": domains, "profiles": []}})
        };
        let out = render(
            View::Hosts,
            &json!({"hosts": [
                host("laptop", json!([
                    {"kind": "device", "available_bytes": 3_i64 << 30, "capacity_bytes": 16_i64 << 30},
                    {"kind": "system", "available_bytes": 40_i64 << 30, "capacity_bytes": 64_i64 << 30}])),
                host("gb10", json!([
                    {"kind": "system", "available_bytes": 96_i64 << 30, "capacity_bytes": 128_i64 << 30}])),
            ]}),
            &HostNames::new(),
        );
        let header = out.lines().next().unwrap();
        assert!(
            header.contains("GPU (FREE / TOTAL)") && header.contains("RAM (FREE / TOTAL)"),
            "{out}"
        );
        let laptop = out.lines().find(|l| l.starts_with("laptop")).unwrap();
        assert!(
            laptop.contains("3.0 GiB / 16.0 GiB") && laptop.contains("40.0 GiB / 64.0 GiB"),
            "{out}"
        );
        assert!(!out.contains("80.0 GiB"), "{out}");
        let gb10 = out.lines().find(|l| l.starts_with("gb10")).unwrap();
        assert!(
            gb10.contains("96.0 GiB / 128.0 GiB") && gb10.contains("unified"),
            "{out}"
        );
    }

    // SPEC §7.2 (found live 2026-10-09): a host's memory headroom warning is
    // shown below the hosts table, by host name; none without one.
    #[test]
    fn hosts_show_memory_warnings_below_the_table() {
        let host = |warnings: Value| {
            render(
                View::Hosts,
                &json!({"hosts": [{"host_id": "01HOSTA", "name": "gpu-a", "online": true,
                    "session": {"reconciled": true, "memory_warnings": warnings}}]}),
                &HostNames::new(),
            )
        };
        const WARNING: &str = "system memory has 118.2 GiB available, less than its 110.0 GiB \
             managed limit plus its 11.0 GiB free reserve (121.0 GiB): a deployment near the \
             limit cannot be admitted until 2.8 GiB more is free";
        let out = host(json!([WARNING]));
        assert!(
            out.ends_with(&format!("\nwarning: gpu-a: {WARNING}\n")),
            "{out}"
        );
        assert!(!host(Value::Null).contains("warning"));
    }

    // T45 (ADR 0033 §1): a host's profile whose LMCache drifted from its
    // registration is warned below the hosts table, by host and profile,
    // with the digest measured; a profile without drift, and a host without
    // any, add nothing. The profiles are the server's own `/hosts` view
    // serialized.
    #[test]
    fn hosts_warn_of_a_drifted_lmcache_below_the_table() {
        use capyctl_controller::agent_sessions::{InstallationView, LmcacheDriftView, ProfileView};
        let observed = format!("sha256:{}", "b".repeat(64));
        let profile = |name: &str, lmcache: Option<LmcacheDriftView>| {
            serde_json::to_value(ProfileView {
                name: name.into(),
                build_fingerprint: "vllm-0.32.0".into(),
                eligibility: "eligible".into(),
                installation: InstallationView {
                    version: "0.32.0".into(),
                    digest: format!("sha256:{}", "a".repeat(64)),
                    state: "measured".into(),
                    observed_digest: String::new(),
                    capabilities_missing: vec![],
                    lmcache,
                },
            })
            .unwrap()
        };
        let hosts = |profiles: Vec<Value>| {
            render(
                View::Hosts,
                &json!({"hosts": [{"host_id": "01HOSTA", "name": "gpu-a", "online": true,
                    "session": {"reconciled": true, "profiles": profiles}}]}),
                &HostNames::new(),
            )
        };
        let out = hosts(vec![
            profile(
                "vllm-lmcache",
                Some(LmcacheDriftView {
                    state: "drifted",
                    observed_digest: observed.clone(),
                }),
            ),
            profile("sglang", None),
        ]);
        assert!(
            out.ends_with(&format!(
                "\nwarning: gpu-a: LMCache of profile vllm-lmcache drifted from its \
                 registration: measured {observed}\n"
            )),
            "{out}"
        );
        assert_eq!(out.matches("warning").count(), 1, "{out}");
        let out = hosts(vec![profile("vllm-lmcache", None)]);
        assert!(!out.contains("warning"), "{out}");
    }

    // T45 (ADR 0033 §1): standalone status says, under the engine line, that
    // the LMCache in the engine's environment drifted from its registration,
    // with both digests; nothing while it has not. The installation object is
    // shaped as the embedded installation view emits it.
    #[test]
    fn status_warns_of_a_drifted_lmcache_under_the_engine_line() {
        let registered = format!("sha256:{}", "a".repeat(64));
        let observed = format!("sha256:{}", "b".repeat(64));
        let mut d = json!({"name": "m", "observed_state": "ready", "instances": [],
            "installation": {"profile": "local", "executable": "/opt/vllm/bin/vllm",
                "version": "0.32.0", "digest": format!("sha256:{}", "c".repeat(64)),
                "state": "measured", "capabilities_missing": []}});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("\nEngine  local 0.32.0 (/opt/vllm/bin/vllm)\n"),
            "{out}"
        );
        assert!(!out.contains("LMCache"), "{out}");
        d["installation"]["lmcache"] = json!({"state": "drifted", "digest": registered,
            "observed_digest": observed});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with(&format!(
                "\nEngine  local 0.32.0 (/opt/vllm/bin/vllm)\n\
                 LMCache drifted from its registration: registered {registered}, \
                 measured {observed}\n"
            )),
            "{out}"
        );
    }

    // T48 (ADR 0037 §13): each instance whose status carries
    // `engine_tracing` gets `engine tracing: on` or `off (<reason>)`, after
    // the instances table; an instance without it gets no line.
    #[test]
    fn status_shows_each_instances_engine_tracing() {
        let instance = |index: u32, tracing: Option<Value>| {
            let mut i = json!({"index": index, "host_id": "01HOSTA",
                "observed_state": "ready", "lifecycle": "active"});
            if let Some(tracing) = tracing {
                i["engine_tracing"] = tracing;
            }
            i
        };
        let d = json!({"name": "m", "observed_state": "ready", "instances": [
            instance(0, Some(json!({"state": "on"}))),
            instance(1, Some(json!({"state": "off", "reason": "retention_zero"}))),
            instance(2, None),
        ]});
        let out = render(View::Status, &d, &names());
        assert!(
            out.contains(
                "\nInstance 0  engine tracing: on\n\
                 Instance 1  engine tracing: off (retention_zero)\n"
            ),
            "{out}"
        );
        assert!(!out.contains("Instance 2  engine tracing"), "{out}");
        let none = json!({"name": "m", "observed_state": "ready",
            "instances": [instance(0, None)]});
        assert!(!render(View::Status, &none, &names()).contains("engine tracing"));
    }

    // T48 (ADR 0037 §13): status shows the role's tracing line when the
    // server reports one, and nothing when it does not (an older server).
    #[test]
    fn status_shows_the_roles_tracing() {
        let mut d = json!({"name": "m", "observed_state": "ready", "instances": []});
        assert!(!render(View::Status, &d, &names()).contains("tracing:"));
        d["tracing"] = json!({"on": false});
        assert!(render(View::Status, &d, &names()).contains("\ntracing: off\n"));
        d["tracing"] = json!({"on": true, "endpoint": "http://127.0.0.1:4318/v1/traces",
            "spans_dropped": 2, "last_export_error": "timeout"});
        let out = render(View::Status, &d, &names());
        assert!(
            out.contains(
                "\ntracing: on → http://127.0.0.1:4318/v1/traces, spans dropped 2, last export error: timeout\n"
            ),
            "{out}"
        );
    }

    // T48 (ADR 0037 §13): `hosts` shows each host role's tracing below the
    // table, from the `tracing` its latest report carried; none without it.
    #[test]
    fn hosts_show_each_hosts_tracing() {
        let out = render(
            View::Hosts,
            &json!({"hosts": [
                {"host_id": "01A", "name": "a", "tracing": {"on": true,
                    "endpoint": "http://127.0.0.1:4318/v1/traces", "spans_dropped": 0}},
                {"host_id": "01B", "name": "b", "tracing": {"on": false}},
                {"host_id": "01C", "name": "c", "tracing": null},
            ]}),
            &HostNames::new(),
        );
        assert!(
            out.contains("a: tracing: on → http://127.0.0.1:4318/v1/traces, spans dropped 0\n"),
            "{out}"
        );
        assert!(!out.contains("b: tracing"), "{out}");
        assert!(!out.contains("c: tracing"), "{out}");
    }

    #[test]
    fn host_states_are_named() {
        let row = |host: Value| {
            render(View::Hosts, &json!({"hosts": [host]}), &HostNames::new())
                .lines()
                .nth(1)
                .unwrap()
                .to_owned()
        };
        assert!(
            row(json!({"host_id": "01X", "name": null, "revoked": true}))
                .starts_with("01X    revoked")
        );
        assert!(row(json!({"host_id": "01X", "online": false})).contains("offline"));
        assert!(row(json!({"host_id": "01X", "online": true,
            "session": {"drain_pending": true}}))
        .contains("draining"));
    }

    // Owner decision 2026-10-01: status names the engine a deployment runs,
    // and a note when that engine is no longer registered.
    #[test]
    fn status_names_the_pinned_engine_and_a_note() {
        let d = json!({"name": "m", "observed_state": "ready", "instances": [],
            "installation": {"profile": "tensorfold", "version": "0.6.0",
                "executable": "/opt/tf060/bin/tensorfold", "state": "unregistered"},
            "engine_note": "pinned to an engine no longer registered as tensorfold; redeploy to use 0.6.1"});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("\nEngine  tensorfold 0.6.0 (/opt/tf060/bin/tensorfold)\nnote: pinned to an engine no longer registered as tensorfold; redeploy to use 0.6.1\n"),
            "{out}"
        );
    }

    // T14: ADR 0024. Status shows the parsers a launch passes and where they
    // came from; nothing when the engine has no parser setting.
    #[test]
    fn status_shows_the_chosen_parsers() {
        let base = json!({"name": "m", "observed_state": "ready", "instances": []});
        let mut d = base.clone();
        d["parsers"] = json!({"family": "qwen3_5",
            "tool_call": {"name": "qwen3_coder", "source": "model_family"},
            "reasoning": {"name": "qwen3", "source": "model_family"}});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with(
                "\nParsers tool calls: qwen3_coder, reasoning: qwen3 (model family qwen3_5)\n"
            ),
            "{out}"
        );
        d["parsers"] = json!({
            "tool_call": {"source": "extra_args"}, "reasoning": {"source": "off"}});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("\nParsers tool calls: from extra_args, reasoning: off\n"),
            "{out}"
        );
        d["parsers"] = json!({
            "tool_call": {"source": "on_host"}, "reasoning": {"source": "unknown_family"}});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("\nParsers tool calls: chosen on the host, reasoning: none\n"),
            "{out}"
        );
        let out = render(View::Status, &base, &HostNames::new());
        assert!(!out.contains("Parsers"), "{out}");
        d["installation"] = json!({"profile": "vllm", "version": "0.30.0",
            "executable": "/opt/vllm/bin/vllm"});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with(
                "\nEngine  vllm 0.30.0 (/opt/vllm/bin/vllm)\n\
                 Parsers tool calls: chosen on the host, reasoning: none\n"
            ),
            "{out}"
        );
    }

    // T43 (ADR 0030 §1): status names the API of a decisions deployment, under
    // the engine when there is one; a chat deployment, the default, adds
    // nothing.
    #[test]
    fn status_names_a_decisions_api() {
        let chat = json!({"name": "m", "observed_state": "ready", "instances": []});
        let out = render(View::Status, &chat, &HostNames::new());
        assert!(!out.contains("API"), "{out}");
        let mut d = chat.clone();
        d["api"] = json!("decisions");
        d["installation"] = json!({"profile": "llamacpp", "version": "0.7.0",
            "executable": "/opt/llama.cpp/bin/llama-server"});
        let out = render(View::Status, &d, &HostNames::new());
        let engine = out.find("Engine").expect("the engine line");
        let api = out.find("API").expect("the api line");
        assert!(api > engine && out[api..].contains("decisions"), "{out}");
    }

    // T47 (ADR 0036 §1, §2): status names an embeddings deployment's API with
    // its engine version's certification, and an instance's LMCache off
    // with the embeddings reason where other reasons show.
    #[test]
    fn status_names_an_embeddings_api_and_its_certification() {
        for certification in ["certified", "uncertified"] {
            let d = json!({"name": "m", "observed_state": "ready", "api": "embeddings",
                "certification": certification,
                "installation": {"profile": "vllm", "version": "0.32.0",
                    "executable": "/opt/vllm/bin/vllm"},
                "instances": [{"index": 0, "observed_state": "ready",
                    "lmcache": {"state": "off", "reason": "embeddings_unsupported",
                        "message": "LMCache does not serve embedding models"}}]});
            let out = render(View::Status, &d, &HostNames::new());
            assert!(
                out.contains(&format!("API     embeddings ({certification})\n")),
                "{out}"
            );
            assert!(
                out.contains("LMCache   instance 0 off: LMCache does not serve embedding models"),
                "{out}"
            );
        }
    }

    // T44 T17 (ADR 0031 §6, SPEC §10 amended 2026-10-21): status says how
    // many cancelled requests each instance still carries and what settles
    // them, the engine's idle signal or the next stop; nothing when none.
    #[test]
    fn status_shows_each_instances_cancelling_requests_and_what_settles_them() {
        let instance = |index: u32, cancelling: &str, settles: &str, at_stop: &str| {
            json!({"index": index, "observed_state": "ready", "lifecycle": "active",
                "requests": {"cancelling": cancelling, "cancelling_settles": settles,
                    "settle_at_stop": at_stop}})
        };
        let d = json!({"name": "basal", "observed_state": "ready", "instances": [
            instance(0, "2", "stop", "2"), instance(1, "0", "stop", "0"),
            instance(2, "1", "idle_signal", "0"), instance(3, "1", "idle_signal", "1"),
            instance(4, "3", "idle_signal", "1"), instance(5, "3", "idle_signal", "2")]});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.contains(
                "\nInstance 0  cancelling: 2 (settles at the next stop or restart: \
                 the engine reports no idle signal)\n\
                 Instance 2  cancelling: 1 (settles on the engine's idle signal)\n\
                 Instance 3  cancelling: 1 (settles at the next stop or restart: \
                 cancelled before the engine answered)\n\
                 Instance 4  cancelling: 3 (2 settle on the engine's idle signal; \
                 1 at the next stop or restart: cancelled before the engine answered)\n\
                 Instance 5  cancelling: 3 (1 settles on the engine's idle signal; \
                 2 at the next stop or restart: cancelled before the engine answered)\n"
            ),
            "{out}"
        );
        assert!(!out.contains("Instance 1  cancelling"), "{out}");
        let quiet = json!({"name": "basal", "observed_state": "ready",
            "instances": [instance(0, "0", "stop", "0")]});
        let out = render(View::Status, &quiet, &HostNames::new());
        assert!(!out.contains("cancelling"), "{out}");
    }

    // T14: ADR 0014 amendment A14. Status says when a hybrid model's state
    // cache limits the running requests; nothing otherwise.
    #[test]
    fn status_shows_a_running_limit_from_the_state_cache() {
        let mut d = json!({"name": "m", "observed_state": "ready", "instances": [],
            "context": {"tokens": 262144, "source": "fitted", "running_limit": 3}});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("\nRunning limited to 3 requests by the state cache\n"),
            "{out}"
        );
        d["context"]["running_limit"] = json!(1);
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("Running limited to 1 request by the state cache\n"),
            "{out}"
        );
        d["context"]
            .as_object_mut()
            .unwrap()
            .remove("running_limit");
        let out = render(View::Status, &d, &HostNames::new());
        assert!(!out.contains("Running limited"), "{out}");
    }

    // ADR 0023 §4 (amended 2026-10-03): status says how many requests a
    // TensorFold launch decodes together and where the count came from.
    #[test]
    fn status_shows_the_streams_a_tensorfold_launch_decodes_together() {
        let mut d = json!({"name": "m", "observed_state": "ready", "instances": [],
            "context": {"tokens": 32768, "source": "declared",
                "streams": {"count": 8, "source": "default"}}});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with("\nStreams up to 8 requests decoded together (CapyCTL default)\n"),
            "{out}"
        );
        d["context"]["streams"] = json!({"count": 1, "source": "extra_args",
            "reason": "TensorFold serves this model family (nemotron_h) one request at a time on CUDA"});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with(
                "Streams 1 request at a time (from extra_args): TensorFold serves this \
                 model family (nemotron_h) one request at a time on CUDA\n"
            ),
            "{out}"
        );
        d["context"]["streams"] = json!({"source": "host_fixed"});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(out.ends_with("Streams set by host-fixed args\n"), "{out}");
        d["context"].as_object_mut().unwrap().remove("streams");
        let out = render(View::Status, &d, &HostNames::new());
        assert!(!out.contains("Streams"), "{out}");
    }

    // T41 (ADR 0039 §3, §7): status shows a native TensorFold deployment's
    // uncertified notes, one line each, and nothing without them.
    #[test]
    fn status_shows_the_native_tensorfold_notes() {
        let mut d = json!({"name": "m", "observed_state": "ready", "instances": [],
        "notes": [
            "not certified: TensorFold native 1.0.3 is a custom setup; CapyCTL certifies TensorFold native 1.0.0 and 1.1.5",
            capyctl_config::tensorfold_native::CHECKPOINT_NOTE,
        ]});
        let out = render(View::Status, &d, &HostNames::new());
        assert!(
            out.ends_with(&format!(
                "note: not certified: TensorFold native 1.0.3 is a custom setup; CapyCTL \
                 certifies TensorFold native 1.0.0 and 1.1.5\nnote: {}\n",
                capyctl_config::tensorfold_native::CHECKPOINT_NOTE
            )),
            "{out}"
        );
        d.as_object_mut().unwrap().remove("notes");
        let out = render(View::Status, &d, &HostNames::new());
        assert!(!out.contains("note:"), "{out}");
    }

    // T02: status on a role with no engine names the command that adds one.
    #[test]
    fn status_on_a_role_with_no_engine_names_engine_add() {
        let out = render(
            View::Status,
            &json!({"name": "chat", "observed_state": "stopped", "instances": [],
                "engine": crate::client::NO_ENGINE}),
            &HostNames::new(),
        );
        assert!(
            out.ends_with("\nEngine  none: run `capyctl engine add <path>`\n"),
            "{out}"
        );
    }

    #[test]
    fn status_prints_the_deployment_then_its_instances() {
        let out = render(
            View::Status,
            &json!({"name": "chat", "kind": "model", "desired_state": "running",
                "observed_state": "failed", "ready_instances": 0, "desired_instances": 1,
                "revision": "1", "startup": {"bytes": 20_i64 << 30},
                "timeouts": {"initialize_ms": 900_000},
                "latest_operation": {"kind": "start", "state": "failed", "error_code": "activation_timeout"},
                "latency": {"tiers": []},
                "instances": [{"index": 0, "host_id": "01HOSTA", "observed_state": "failed",
                    "lifecycle": "stopped", "devices": ["GPU-0"],
                    "last_error": "engine exited\nwith code 1"}]}),
            &names(),
        );
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with("NAME   STATE"), "{out}");
        assert!(lines[1].contains("20.0 GiB"), "{out}");
        assert!(lines[1].contains("900s"), "{out}");
        assert!(
            lines[1].ends_with("start failed (activation_timeout)"),
            "{out}"
        );
        assert_eq!(lines[2], "");
        assert!(lines[3].starts_with("INSTANCE   HOST"), "{out}");
        assert!(lines[4].contains("gpu-a"), "{out}");
        assert!(lines[4].ends_with("engine exited with code 1"), "{out}");
        assert!(!out.contains("tiers"), "latency stays in the JSON");
    }

    // T16 (found live on a 16 GB laptop GPU, 2026-10-03): on a discrete GPU
    // STARTUP is the card's figure, with the host RAM beside it, not their
    // sum; a start waiting for memory says why under the table, and so does
    // a checkpoint the host could not measure.
    #[test]
    fn status_shows_the_cards_startup_and_why_a_start_waits() {
        let out = render(
            View::Status,
            &json!({"name": "fv", "kind": "model", "desired_state": "running",
                "observed_state": "queued", "ready_instances": 0, "desired_instances": 1,
                "revision": "1",
                "startup": {"bytes": 19_838_388_100_i64, "device_bytes": 15_543_420_804_i64,
                    "host_bytes": 4_294_967_296_i64},
                "checkpoint_digest": {"state": "pending", "provisional": true,
                    "diagnostic": "invalid_root"},
                "latest_operation": {"kind": "initialize", "state": "pending",
                    "reason": "gave up: resource or evidence check failed: insufficient resources"},
                "instances": []}),
            &names(),
        );
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[1].contains("14.5 GiB (+4.0 GiB RAM)"), "{out}");
        assert!(!out.contains("18.5 GiB"), "{out}");
        assert!(
            out.contains("Waiting     initialize pending: gave up: resource or evidence check failed: insufficient resources"),
            "{out}"
        );
        assert!(
            out.contains("Checkpoint  could not be measured (invalid_root)"),
            "{out}"
        );
    }

    // T16 (#219): a card whose startup charge is above its managed limit,
    // which no start is ever admitted on, says so under the table.
    #[test]
    fn status_says_when_a_start_can_never_fit_its_card() {
        let out = render(
            View::Status,
            &json!({"name": "fv", "kind": "model", "desired_state": "stopped",
                "observed_state": "stopped", "ready_instances": 0, "desired_instances": 1,
                "revision": "1",
                "startup": {"bytes": 20_643_119_104_i64, "device_bytes": 16_374_562_816_i64,
                    "host_bytes": 4_294_967_296_i64,
                    "over_limit": {"host": "01HOSTA", "domain": "gpu0",
                        "bytes": 16_374_562_816_i64, "limit_bytes": 15_783_165_952_i64}},
                "instances": []}),
            &names(),
        );
        assert!(
            out.contains(
                "Startup     a start on gpu0 of host gpu-a needs 15.2 GiB, above the 14.7 GiB \
                 it manages, so it cannot start there"
            ),
            "{out}"
        );
    }

    // Found live 2026-10-04: a declared `sha256:` fingerprint that was a weight
    // file's hash was refused `checkpoint_mismatch` with no word of what the
    // field holds. Status names the declared and measured digests and says
    // that the field is CapyCTL's checkpoint digest.
    #[test]
    fn status_explains_a_checkpoint_mismatch() {
        let declared = format!("sha256:{}", "a".repeat(64));
        let measured = format!("sha256:{}", "b".repeat(64));
        let out = render(
            View::Status,
            &json!({"name": "fv", "kind": "model", "desired_state": "running",
                "observed_state": "stopped", "ready_instances": 0, "desired_instances": 1,
                "revision": "1",
                "checkpoint_digest": {"state": "mismatch", "provisional": false,
                    "expected": declared, "digest": measured},
                "instances": []}),
            &names(),
        );
        assert!(out.contains(&format!("declared {declared}")), "{out}");
        assert!(out.contains(&format!("measured {measured}")), "{out}");
        assert!(out.contains("not a file hash"), "{out}");
    }

    // T16 (ADR 0014 amendment A19): a launch whose parked charge grew past
    // its host's bound says that its park is a stop, and once stopped, why;
    // one within the bound adds no line.
    #[test]
    fn status_says_when_parked_growth_turns_a_park_into_a_stop() {
        let status = |state: &str| {
            render(
                View::Status,
                &json!({"name": "q", "kind": "model", "desired_state": "running",
                    "observed_state": "ready", "ready_instances": 1, "desired_instances": 1,
                    "revision": "1",
                    "parked": {"bytes": 8_053_063_680_i64, "provenance": "measured",
                        "growth": [{"instance": 0, "generation": 3, "domain": "unified",
                            "first_bytes": 5_046_586_573_i64, "last_bytes": 10_307_921_510_i64,
                            "parks": 2, "limit_bytes": 5_046_586_573_i64, "state": state}]},
                    "instances": []}),
                &names(),
            )
        };
        let out = status("past_limit");
        assert!(
            out.contains("instance 0: the parked charge grew from 4.7 GiB to 9.6 GiB, limit +4.7 GiB; its next park stops it (parked_growth)"),
            "{out}"
        );
        assert!(status("stopped").contains("stopped instead of parked (parked_growth)"));
        assert!(!status("within_limit").contains("Parked "));
    }

    // T34 (ADR 0014 §7, amendment of 2026-10-08): a recorded digest says when
    // it was not measured in full: fetched, or declared and trusted by the
    // host's policy. A measured one adds nothing.
    #[test]
    fn status_shows_how_a_digest_was_recorded() {
        let status = |provenance: &str| {
            render(
                View::Status,
                &json!({"name": "fv", "kind": "model", "desired_state": "running",
                    "observed_state": "ready", "ready_instances": 1, "desired_instances": 1,
                    "revision": "1",
                    "checkpoint_digest": {"state": "recorded", "provisional": false,
                        "digest": format!("sha256:{}", "b".repeat(64)),
                        "provenance": provenance},
                    "instances": []}),
                &names(),
            )
        };
        assert!(status("fetched").contains("Checkpoint  digest fetched"));
        let trusted = status("declared_trusted");
        assert!(
            trusted.contains("declared and trusted by this host's policy"),
            "{trusted}"
        );
        assert!(trusted.contains("not measured"), "{trusted}");
        assert!(!status("measured").contains("Checkpoint"));
    }

    // T14 T26 (found live on a 16 GB card): an unusable checkpoint shows the
    // reason its weights do not resolve the revision, not "could not be
    // measured" and not a mismatch.
    #[test]
    fn status_explains_an_unusable_checkpoint() {
        let reason = "unsupported combination at `engine_config.memory.kv_cache`: the derived KV \
                      cache (request_bytes=21474836480 minus weight_bytes=17179869184 minus \
                      margin_bytes=8589934592) is not positive (derived_kv_cache_bytes=-4294967296)";
        let out = render(
            View::Status,
            &json!({"name": "fv", "kind": "model", "desired_state": "running",
                "observed_state": "stopped", "ready_instances": 0, "desired_instances": 1,
                "revision": "1",
                "checkpoint_digest": {"state": "unusable", "provisional": true,
                    "digest": format!("sha256:{}", "b".repeat(64)), "diagnostic": reason},
                "instances": []}),
            &names(),
        );
        assert!(
            out.contains(&format!(
                "Checkpoint  unusable: the memory does not resolve with the measured weights ({reason})"
            )),
            "{out}"
        );
        assert!(!out.contains("could not be measured"), "{out}");
        assert!(!out.contains("mismatch"), "{out}");
    }

    // T16: an instance whose launch failed shows the failure's code and
    // message in LAST ERROR (the shape `status deployment` returns after a
    // failed launch), not `-`.
    #[test]
    fn a_failed_launch_is_the_instance_last_error() {
        let failed = json!({"error_code": "launch_failed",
            "hint": "the engine exited before it was ready; check the deployment's engine_config",
            "kind": "initialize", "state": "failed",
            "reason": "launch failed: engine launch failed: the engine exited before readiness\nexit 1"});
        let out = render(
            View::Status,
            &json!({"name": "toy", "kind": "model", "desired_state": "ready",
                "observed_state": "failed", "ready_instances": 0, "desired_instances": 1,
                "revision": "1", "latest_operation": failed,
                "instances": [{"index": 0, "host_id": "01HOSTA", "observed_state": "failed",
                    "lifecycle": "active", "devices": [{"id": "gpu0", "sharing": "shared"}],
                    "last_error": null, "latest_operation": failed},
                    {"index": 1, "host_id": "01HOSTA", "observed_state": "ready",
                    "lifecycle": "active", "devices": [],
                    "latest_operation": {"kind": "initialize", "state": "succeeded"}}]}),
            &names(),
        );
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[4].ends_with(
                "launch_failed: launch failed: engine launch failed: the engine exited before readiness"
            ),
            "{out}"
        );
        assert!(lines[5].ends_with('-'), "{out}");
    }

    #[test]
    fn engine_views_name_hosts_and_flags() {
        let out = render(
            View::Engines,
            &json!({"engines": [{"host_id": "01HOSTA", "host": "gpu-a", "online": true,
                "profile": "vllm", "engine": "vllm", "version": "0.11.0", "custom": false,
                "deep_park": "enabled", "retiring": false, "deployments": ["chat"],
                "lmcache": {"state": "off", "reason": "engine_version_unsupported",
                    "detail": "LMCache needs vLLM 0.32.0 or newer"}}]}),
            &HostNames::new(),
        );
        // ADR 0033 §9: `LMCACHE` is the version or `off (<reason>)`.
        assert_eq!(
            out.lines().nth(1).unwrap(),
            "gpu-a   vllm      vllm     0.11.0    no       enabled     off (engine_version_unsupported)   -             -            online   chat"
        );
        let local = render(
            View::LocalEngines,
            &json!({"engines": [{"profile": "local-vllm", "source": "environment",
                "engine": "vllm", "version": "0.11.0", "custom": true,
                "deep_park": null, "published": "published", "deployments": [],
                "lmcache": {"state": "on", "version": "0.5.6", "drift": false}}]}),
            &HostNames::new(),
        );
        assert!(local
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("local-vllm   environment   vllm"));
        assert!(local
            .lines()
            .nth(1)
            .unwrap()
            .ends_with("yes      -           0.5.6     -             -            published   -"));
    }

    // T44 T37 (ADR 0031 §6, §7): a custom engine's row shows `CUSTOM yes`,
    // its idle signal (or `none`) and its engine key, locally and on the
    // server.
    #[test]
    fn engine_views_show_a_custom_engine_idle_signal_and_key() {
        let local = render(
            View::LocalEngines,
            &json!({"engines": [{"profile": "basal", "source": "custom-engines.yaml",
                "engine": "custom", "version": "2.2.0", "custom": true,
                "deep_park": "disabled", "idle_signal": "none", "engine_key": "none",
                "published": "published", "deployments": [],
                "lmcache": {"state": "off", "reason": "engine_unsupported",
                    "detail": "CapyCTL does not render options for a custom engine"}}]}),
            &HostNames::new(),
        );
        let row = local.lines().nth(1).unwrap();
        assert!(
            row.starts_with("basal     custom-engines.yaml   custom   2.2.0     yes      disabled    off (engine_unsupported)   none          none"),
            "{local}"
        );
        let server = render(
            View::Engines,
            &json!({"engines": [{"host_id": "01HOSTA", "host": "gpu-a", "online": true,
                "profile": "keyed", "engine": "custom", "version": "unversioned", "custom": true,
                "deep_park": "disabled", "idle_signal": "/metrics gauges running",
                "engine_key": "per-launch", "retiring": false, "deployments": []}]}),
            &HostNames::new(),
        );
        let row = server.lines().nth(1).unwrap();
        assert!(row.contains("/metrics gauges running"), "{server}");
        assert!(row.contains("per-launch"), "{server}");
        assert!(row.contains(" yes "), "{server}");
    }

    // T49 (ADR 0038 §2): a TensorRT-LLM row shows its companion versions
    // beside its own, `CUSTOM yes`, and `none` for its idle signal and engine
    // key, locally and on the server.
    #[test]
    fn engine_views_show_tensorrt_llm_companions() {
        let row = json!({"profile": "tensorrt-llm", "source": "engines.yaml",
            "host_id": "01HOSTA", "host": "gpu-a", "online": true, "retiring": false,
            "engine": "tensorrt-llm", "version": "1.2.1", "custom": true,
            "companions": {"mpi4py": "4.1.1", "torch": "2.9.1+cu130"},
            "deep_park": "disabled", "idle_signal": "none", "engine_key": "none",
            "published": "published", "deployments": []});
        for view in [View::LocalEngines, View::Engines] {
            let out = render(view, &json!({"engines": [row.clone()]}), &HostNames::new());
            let line = out.lines().nth(1).unwrap();
            assert!(
                line.contains("1.2.1 (mpi4py 4.1.1, torch 2.9.1+cu130)   yes"),
                "{out}"
            );
            assert!(line.contains("   none          none   "), "{out}");
        }
    }

    /// `status deployment --format json` of a Ready two-host vLLM group as
    /// the server's snapshot shapes it (ADR 0028 §15), with each member's
    /// host check warnings as the CLI adds them from the host inventory.
    fn two_member_group_status() -> Value {
        let member = |rank: u32, host: &str, role: &str, processes: u32| {
            json!({"host": host, "node_rank": rank, "role": role, "state": "launched",
                "processes": processes,
                "reservation": {"phase": "ready", "bytes": (40_i64 << 30).to_string()},
                "residency": "deep", "last_error": null, "warnings": []})
        };
        let mut worker = member(1, "01HOSTB", "worker", 1);
        worker["warnings"] = json!(["host_tuning_warning:compaction"]);
        json!({"name": "qwen3-30b-tp2", "kind": "model", "desired_state": "ready",
            "observed_state": "ready", "ready_instances": 1, "desired_instances": 1,
            "revision": "1", "startup": {"bytes": 40_i64 << 30, "provenance": "declared"},
            "timeouts": {"initialize_ms": 1_800_000},
            "latest_operation": {"id": "01J", "kind": "start", "state": "succeeded"},
            "instances": [{"index": 0, "host_id": null, "devices": null, "generation": "1",
                "observed_state": "ready", "revision": "1", "lifecycle": "active",
                "operator_stopped": false, "reservation_owner": null,
                "engine": "vllm", "topology": {"tensor_parallel": 2, "pipeline_parallel": 1},
                "rendezvous": "192.0.2.10:25000", "peer_transport": "unauthenticated",
                "plan_generation": "1",
                "members": [member(0, "01HOSTA", "head", 2), worker]}]})
    }

    fn group_names() -> HostNames {
        host_names(&json!({"hosts": [
            {"host_id": "01HOSTA", "name": "host-a"},
            {"host_id": "01HOSTB", "name": "host-b"},
        ]}))
    }

    // T21 T03 (ADR 0028 §13, §15): a group instance is marked unauthenticated
    // and lists every member by host name, with what each holds; the
    // instance's hosts are its members' (a group records no placed host).
    // docs/guide/several-machines.md shows exactly this view.
    #[test]
    fn status_marks_peer_transport_and_members() {
        let s = two_member_group_status();
        assert_eq!(s["instances"][0]["peer_transport"], "unauthenticated");
        assert_eq!(s["instances"][0]["members"].as_array().unwrap().len(), 2);
        assert_eq!(s["instances"][0]["members"][1]["role"], "worker");
        let text = render(View::Status, &s, &group_names());
        assert!(text.contains("peer transport unauthenticated"), "{text}");
        assert!(text.contains("RANK  HOST"), "{text}");
        assert_eq!(
            text,
            "\
NAME            STATE   READY   REVISION   STARTUP    INITIALIZE   LAST OPERATION
qwen3-30b-tp2   ready   1/1     1          40.0 GiB   1800s        start succeeded

INSTANCE   HOST            STATE   LIFECYCLE   DEVICES   LAST ERROR
0          host-a,host-b   ready   active      -         -

Group of instance 0: vllm, TP 2 x PP 1 on 2 hosts
  rendezvous     192.0.2.10:25000
  peer transport unauthenticated (keep group hosts on a private link)

  RANK  HOST    ROLE    STATE     PROCESSES  CHARGED         RESIDENCY  LAST ERROR
  0     host-a  head    launched  2          40.0 GiB ready  deep       -
  1     host-b  worker  launched  1          40.0 GiB ready  deep       -

  warnings  host-b: host_tuning_warning:compaction
"
        );
        let list = render(View::Deployments, &json!([s]), &group_names());
        assert!(
            list.lines().nth(1).unwrap().ends_with("host-a,host-b"),
            "{list}"
        );
    }

    // T32 (ADR 0028 §11, §15; Task 8 concern): a member whose host is
    // unreachable shows its host, rank and the charge it keeps, so the
    // operator sees why capacity is held; a parked member shows its parked
    // charge on its own host.
    #[test]
    fn status_shows_why_an_uncertain_member_holds_capacity() {
        let mut s = two_member_group_status();
        let member = &mut s["instances"][0]["members"][1];
        member["state"] = json!("uncertain");
        member["last_error"] = json!("group_member_uncertain");
        member["warnings"] = json!([]);
        s["instances"][0]["members"][0]["reservation"] =
            json!({"phase": "parked", "bytes": (2_i64 << 30).to_string()});
        let text = render(View::Status, &s, &group_names());
        assert!(
            text.contains("  0     host-a  head    launched   2          2.0 GiB parked  "),
            "{text}"
        );
        assert!(
            text.contains(
                "  1     host-b  worker  uncertain  1          40.0 GiB ready  deep       group_member_uncertain\n"
            ),
            "{text}"
        );
        assert!(
            text.ends_with(
                "\n  held      rank 1 on host-b keeps 40.0 GiB charged until its host proves it gone\n"
            ),
            "{text}"
        );
        assert!(!text.contains("warnings"), "{text}");
    }
}
