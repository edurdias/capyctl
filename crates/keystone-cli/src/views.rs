//! ADR 0021: the text form of every command result, built only from the JSON
//! result the command already returns (so text never shows what JSON does
//! not carry) plus the parsed command for names the result lacks.

use serde_json::Value;

use crate::detail::{record, Detail};
use crate::grammar::{Command, InitTarget, LifecycleAction, Resource};
use crate::table::{self, gib, HostNames, View};

pub struct Context<'a> {
    pub names: &'a HostNames,
    /// The `name` of the deployment file `deploy` read, when known.
    pub deployment_name: Option<String>,
}

/// Every command is named here on purpose: adding one to the grammar fails
/// the build until it is routed to a view or to the generic text.
pub fn render(command: &Command, value: &Value, context: &Context) -> String {
    match command {
        Command::List { .. }
        | Command::Status { .. }
        | Command::EngineList
        | Command::EngineDetect { .. } => match View::of(command) {
            Some(view) => table::render(view, value, context.names),
            None => generic(command, value),
        },
        Command::Doctor { .. } | Command::Start(_) | Command::ConfigShow { .. } => {
            generic(command, value)
        }
        Command::Deploy { .. } => deploy(value, context),
        Command::Lifecycle { action, deployment } => {
            lifecycle(*action, deployment, None, value, context)
        }
        Command::InstanceLifecycle {
            action,
            deployment,
            instance,
        } => lifecycle(*action, deployment, Some(*instance), value, context),
        Command::Delete { deployment, .. } => delete(deployment, value),
        Command::Init(target) => init(*target, value),
        Command::Invite { .. } => invite(value),
        Command::OpenUi { .. } => open_ui(value),
        Command::DesktopStatus => desktop_status(value),
        Command::DesktopWatch { .. } => crate::desktop_watch::text_record(value),
        Command::DesktopRead { watch: true, .. } => crate::desktop_watch::text_record(value),
        Command::DesktopRead { .. } => desktop_status(value),
        Command::DesktopAuthorize { .. }
        | Command::DesktopGrants
        | Command::DesktopRevoke { .. } => crate::desktop_grants::text(command, value),
        Command::Harness(_, _) => crate::harness::render(value),
        Command::InferenceKeys(action) => crate::inference_keys::render(action, value),
        Command::Join { .. } => Detail::new("Joined the server")
            .row("Host ID", s(&value["host_id"]))
            .render(),
        Command::Validate { .. } => validate(value),
        Command::ValidateDrafters { .. } => record("Drafter catalog valid", value),
        Command::ShowDrafters { .. } => show_drafters(value),
        Command::CompareDrafters { .. } => compare_drafters(value),
        Command::GenerateDeployment { .. } => {
            keystone_config::yaml_emit::to_block_yaml(&value["deployment"])
        }
        Command::EngineAdd { .. } | Command::EngineAddCustom { .. } => engine_add(value),
        Command::EngineRemove { .. } => engine_remove(value),
        // SPEC §15.3, ADR 0044: enumerate every plan field, including null
        // (unknown) values and nested downloads, invocations and warnings.
        Command::EngineInstall { confirm, .. } => {
            let mut detail = Detail::new(if confirm.is_some() {
                "Engine installation operation"
            } else {
                "Engine installation preview (read-only)"
            });
            if let Some(fields) = value.as_object() {
                for (key, value) in fields {
                    detail = detail.row(
                        crate::output::terminal_text(key.as_str()).as_ref(),
                        crate::output::terminal_text(value.to_string()).into_owned(),
                    );
                }
            }
            detail.render()
        }
        // ADR 0044 §§4–5: retain the complete receipt, diagnostics and explicit
        // registration handoff. Installed never implies registered or approved.
        Command::EngineInstallStatus { .. }
        | Command::EngineInstallCancel { .. }
        | Command::EngineInstalls { .. }
        | Command::EngineUninstall { .. } => installer_record(&command.label(), value),
        Command::Drain { host, .. } => drain(host.as_deref(), value),
        Command::Revoke { host } => revoke(host, value),
        Command::PruneSources { .. } => prune(value),
        Command::Inspect { resource, id, .. } => {
            let kind = match resource {
                Resource::Host => "Host",
                Resource::Deployment => "Deployment",
                Resource::Config => "Configuration",
            };
            let name = value["name"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| id.clone())
                .unwrap_or_default();
            record(format!("{kind} {name}").trim_end(), value)
        }
        // The `--version` line first, so a script reading one line reads the
        // same thing from either; line 2 stays `commit: ...` (checked by
        // `scripts/verify-packaging.sh`); prerelease/dev builds add a third line
        // so non-release builds are visibly distinguished (#383).
        Command::Version => {
            let mut out = format!(
                "keystone {}\ncommit: {}\n",
                s(&value["version"]),
                value["commit"]
                    .as_str()
                    .unwrap_or("not recorded in this build")
            );
            if value["prerelease"].as_bool() == Some(true) {
                out.push_str("build: prerelease (not a published release)\n");
            }
            out
        }
        Command::EngineFlags { .. } => engine_flags(value),
        Command::Preflight { .. } => crate::preflight::render(value),
    }
}

// ADR 0046 / T59: render only the projection, never fetch host names.
fn desktop_status(value: &Value) -> String {
    let mut text = format!(
        "Keystone {} · {} · installation {} · collected {} ms\n",
        s(&value["controller"]["role"]),
        s(&value["controller"]["version"]),
        s(&value["controller"]["installation_id"]),
        value["collected_at_ms"]
    );
    if let Some(hosts) = value["hosts"].as_array() {
        for host in hosts {
            text.push_str(&format!(
                "\n{}: {} · new starts: {}\n",
                s(&host["name"]),
                s(&host["connectivity"]),
                if host["eligible_for_start"] == true {
                    "eligible".to_owned()
                } else {
                    s(&host["start_refusal_code"])
                }
            ));
            if let Some(domains) = host["domains"].as_array() {
                for domain in domains {
                    let bytes = |key: &str| {
                        domain[key]
                            .as_u64()
                            .map(|n| format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64))
                            .unwrap_or_else(|| "unavailable".into())
                    };
                    text.push_str(&format!(
                        "  {} ({}): {} in use / {} capacity · {} free · {} reserved",
                        s(&domain["id"]),
                        s(&domain["kind"]),
                        bytes("in_use_bytes"),
                        bytes("capacity_bytes"),
                        bytes("free_bytes"),
                        bytes("reserved_bytes")
                    ));
                    let outside = &domain["outside_use"];
                    let outside = if outside["status"] == "available" {
                        outside["bytes"]
                            .as_u64()
                            .map(|n| format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64))
                    } else {
                        None
                    };
                    text.push_str(&format!(
                        " · {} outside use",
                        outside.unwrap_or_else(|| "unavailable".into())
                    ));
                    match domain["observation"]["age_ms"].as_i64() {
                        Some(age) => text.push_str(&format!(
                            " · {} ms old ({})\n",
                            age,
                            s(&domain["observation"]["source"])
                        )),
                        None => text.push_str(" · observation unavailable\n"),
                    }
                }
            }
        }
    }
    let deployments = value["deployments"].as_array();
    if deployments.is_none_or(Vec::is_empty) {
        text.push_str("\nNo deployments yet — Open UI to add one.\n");
    } else if let Some(deployments) = deployments {
        for deployment in deployments {
            text.push_str(&format!(
                "\n{}: {}\n",
                s(&deployment["name"]),
                s(&deployment["state"])
            ));
            text.push_str(&format!(
                "  Engine: {} · API: {}\n",
                s(&deployment["engine_kind"]),
                s(&deployment["api"])
            ));
            if let Some(operation) = deployment["operation"].as_object() {
                text.push_str(&format!(
                    "  Operation: {} ({}) · accepted {}\n",
                    s(&operation["kind"]),
                    s(&operation["state"]),
                    operation["started_at_ms"]
                        .as_i64()
                        .map(|time| format!("{time} ms"))
                        .unwrap_or_else(|| "unavailable".into())
                ));
            }
            if let Some(problem) = deployment["last_problem"].as_object() {
                text.push_str(&format!(
                    "  {}: {} {}\n",
                    s(&problem["code"]),
                    s(&problem["reason"]),
                    s(&problem["action"])
                ));
            }
            if let Some(actions) = deployment["actions"].as_array() {
                let known_state = matches!(
                    deployment["state"].as_str(),
                    Some(
                        "ready"
                            | "parked"
                            | "stopped"
                            | "failed"
                            | "starting"
                            | "waking"
                            | "queued"
                            | "parking"
                            | "stopping"
                            | "uncertain"
                            | "reconciling"
                    )
                );
                let allowed: Vec<_> = actions
                    .iter()
                    .filter(|a| {
                        known_state
                            && a["allowed"] == true
                            && a["action"]
                                .as_str()
                                .is_some_and(crate::desktop_watch::supported_action)
                            && value["capabilities"]["actions"]
                                .as_array()
                                .is_some_and(|verbs| verbs.contains(&a["action"]))
                    })
                    .map(|a| {
                        if a["action"] == "start" && deployment["state"] == "parked" {
                            "wake".to_owned()
                        } else {
                            s(&a["action"])
                        }
                    })
                    .collect();
                text.push_str(&format!("  Actions: {}\n", allowed.join(", ")));
            }
            if let Some(instances) = deployment["instances"].as_array() {
                for instance in instances {
                    text.push_str(&format!(
                        "  Instance {} · {} · {}\n",
                        instance["index"],
                        if instance["host"].is_string() {
                            table::text(&instance["host"])
                        } else {
                            "unplaced".to_owned()
                        },
                        s(&instance["state"])
                    ));
                }
            }
        }
    }
    text
}

// SPEC §17 / T51: missing measurements and baselines are unknown, never
// silently omitted or replaced by zero in the default text view.
fn measurement_detail(value: &Value) -> Detail {
    let unknown = |value: &Value| {
        if value.is_null() {
            "unknown".to_owned()
        } else {
            s(value)
        }
    };
    let mut detail = Detail::new(format!("Measurement {}", s(&value["id"])))
        .row("Entry", s(&value["entry"]))
        .row("Scope", unknown(&value["scope"]))
        .row("Baseline", unknown(&value["baseline"]));
    for (key, label) in [
        ("decode_tps", "Decode tokens/s"),
        ("aggregate_tps", "Aggregate tokens/s"),
        ("ttft_s", "Time to first token (s)"),
        ("peak_memory_gib", "Peak memory (GiB)"),
    ] {
        detail = detail.row(label, unknown(&value["metrics"][key]));
    }
    detail
        .row("Quality evidence", unknown(&value["quality"]))
        .row("Source", unknown(&value["source"]))
}

fn show_drafters(value: &Value) -> String {
    let mut text = record(
        "Drafter catalog (advisory only)",
        &serde_json::json!({
            "schema_version": value["schema_version"],
            "kind": value["kind"],
            "entries": value["entries"],
        }),
    );
    for measurement in value["measurements"].as_array().into_iter().flatten() {
        text.push('\n');
        text.push_str(&measurement_detail(measurement).render());
    }
    text
}

fn compare_drafters(value: &Value) -> String {
    let mut text = "Measured comparisons (not recommendations)\n".to_owned();
    for row in value.as_array().into_iter().flatten() {
        let mut detail = measurement_detail(row)
            .row("Target", s(&row["target"]))
            .row(
                "Drafter",
                row["drafter"].as_object().map_or_else(
                    || "none (builtin or serial)".to_owned(),
                    |_| s(&row["drafter"]),
                ),
            )
            .row("Engine", s(&row["engine"]))
            .row("Engine build", s(&row["engine_build"]))
            .row("Method", s(&row["method"]))
            .row("Outcome", s(&row["outcome"]))
            .row("Reason", s(&row["reason"]))
            .row("Launch settings", s(&row["entry_launch_settings"]))
            .row("Lineage evidence", s(&row["lineage_evidence"]))
            .row(
                "Baseline lineage evidence",
                s(&row["baseline_lineage_evidence"]),
            )
            .row(
                "Baseline quality evidence",
                row["baseline_quality"].as_str().unwrap_or("unknown"),
            )
            .row(
                "Baseline source",
                row["baseline_source"].as_str().unwrap_or("unknown"),
            )
            .row("Availability", s(&row["availability"]))
            .row("Unavailable reason", s(&row["unavailable_reason"]));
        if let Some(disclaimer) = row["quality_disclaimer"].as_str() {
            detail = detail.note(disclaimer);
        }
        text.push('\n');
        text.push_str(&detail.render());
    }
    text
}

/// Commands without a purpose-built sentence: the name and every field.
fn generic(command: &Command, value: &Value) -> String {
    let name = format!("{command:?}");
    let name = name
        .split([' ', '(', '{'])
        .next()
        .unwrap_or("command")
        .to_lowercase();
    record(&format!("{name} done"), value)
}

/// ADR 0040 §5 / KTD6; ADR 0021: generate the QR only for the text view.
fn open_ui(value: &Value) -> String {
    let url = s(&value["url"]);
    let code = qrcode::QrCode::new(url.as_bytes()).expect("validated sign-in URL fits a QR code");
    let qr = code
        .render::<qrcode::render::unicode::Dense1x2>()
        .dark_color(qrcode::render::unicode::Dense1x2::Light)
        .light_color(qrcode::render::unicode::Dense1x2::Dark)
        .build();
    let mut text = format!("{url}\n\n{qr}\n\nThis one-time link expires in 10 minutes.\n");
    if value["loopback_only"] == true {
        text.push_str(
            "A phone needs the off-box setting: remote: true and a reachable management bind \
             (for example your Tailscale address).\n",
        );
    }
    text
}

/// ADR 0021: `engine flags` as two tables, options then environment, each
/// row with its class (and approval kind) and reason.
fn engine_flags(value: &Value) -> String {
    let rows = |key: &str| -> Vec<Vec<String>> {
        value[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                let name = match row["match"].as_str() {
                    Some("prefix") => format!("{}*", s(&row["name"])),
                    _ => s(&row["name"]),
                };
                let class = match row["approval"].as_str() {
                    Some(kind) => format!("{} ({kind})", s(&row["class"])),
                    None => s(&row["class"]),
                };
                vec![name, class, s(&row["reason"])]
            })
            .collect()
    };
    let version = match value["version"].as_str() {
        Some(version) => format!(" {version}"),
        None => String::new(),
    };
    format!(
        "{}{version} options\n{}\nOther options: {}.\n\nEngine environment\n{}\nOther names: {}.\n",
        s(&value["engine"]),
        table::table(&["OPTION", "CLASS", "REASON"], &rows("flags")),
        s(&value["unlisted"]["flags"]),
        table::table(&["NAME", "CLASS", "REASON"], &rows("env")),
        s(&value["unlisted"]["env"]),
    )
}

/// A scalar as text; empty for null or absent.
fn s(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn opt(value: &Value) -> Option<String> {
    Some(s(value)).filter(|text| !text.is_empty())
}

fn verb(action: LifecycleAction) -> (&'static str, &'static str) {
    match action {
        LifecycleAction::Start => ("Start", "Started"),
        LifecycleAction::Park => ("Park", "Parked"),
        LifecycleAction::Stop => ("Stop", "Stopped"),
        LifecycleAction::Preinitialize => ("Preinitialize", "Preinitialized"),
    }
}

fn state_rows(detail: Detail, d: &Value, context: &Context) -> Detail {
    detail
        .row("Ready", table::ready(d))
        .row("Hosts", table::instance_hosts(d, context.names))
        .row("Operation", table::operation(&d["latest_operation"]))
}

fn deploy(value: &Value, context: &Context) -> String {
    let d = &value["deployment"];
    if d.is_object() {
        let name = opt(&d["name"])
            .or_else(|| context.deployment_name.clone())
            .unwrap_or_default();
        let mut text = Detail::new(format!("Deployed {name}: {}", s(&d["observed_state"])))
            .row("Revision", s(&d["revision"]))
            .row("Hosts", table::instance_hosts(d, context.names))
            .row("Ready", table::ready(d))
            .row_opt(
                "Startup",
                d["startup"]["bytes"]
                    .is_i64()
                    .then(|| table::startup(&d["startup"])),
            )
            .row_opt(
                "Context",
                d["context"]["tokens"]
                    .as_i64()
                    .map(|t| format!("{t} tokens")),
            )
            .row("Operation", table::operation(&d["latest_operation"]))
            .render();
        // ADR 0035 §1, §1a: the GPUs and the per-GPU charge, and under
        // `topology: auto` the candidate table and the size chosen now.
        text.push_str(&topology(&d["topology"]));
        // ADR 0034 §§3a, 4: `deploy` warns of an uncertified LMCache run and
        // of a pool short of one full context or shrunk to the room left.
        for warning in d["instances"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(table::lmcache_warnings)
        {
            text.push_str(&format!("warning: {warning}\n"));
        }
        return text;
    }
    let name = context
        .deployment_name
        .as_deref()
        .map(|n| format!(" {n}"))
        .unwrap_or_default();
    let summary = match (value["joined"].as_bool(), opt(&value["revision"])) {
        (Some(true), Some(rev)) => format!("Deployment{name} revision {rev} already accepted"),
        (_, Some(rev)) if rev != "1" => format!("Deployment{name} updated (revision {rev})"),
        (_, Some(rev)) => format!("Deployment{name} created (revision {rev})"),
        (Some(true), None) => format!("Deployment{name} already accepted"),
        (_, None) => format!("Deployment{name} created"),
    };
    let digest = match value["checkpoint_digest"].as_str() {
        Some("pending") => Some("being measured".to_owned()),
        other => other.map(str::to_owned),
    };
    Detail::new(summary)
        .row("Deployment ID", s(&value["deployment_id"]))
        .row("Operation", s(&value["operation_id"]))
        .row_opt("Checkpoint digest", digest)
        .render()
}

fn lifecycle(
    action: LifecycleAction,
    deployment: &str,
    instance: Option<u32>,
    value: &Value,
    context: &Context,
) -> String {
    let (request, done) = verb(action);
    let subject = match instance {
        Some(i) => format!("instance {i} of {deployment}"),
        None => deployment.to_owned(),
    };
    let d = &value["deployment"];
    if d.is_object() {
        return state_rows(
            Detail::new(format!("{done} {subject}: {}", s(&d["observed_state"]))),
            d,
            context,
        )
        .render();
    }
    let operation = opt(&value["operation_id"]).or_else(|| opt(&value["receipt"]["operation_id"]));
    let summary = if value["joined"] == true {
        format!(
            "Joined the {} already in progress for {subject}",
            request.to_lowercase()
        )
    } else {
        format!("{request} requested for {subject}")
    };
    Detail::new(summary)
        .row_opt("Operation", operation)
        .render()
}

fn delete(deployment: &str, value: &Value) -> String {
    let done = value["deleted"] == true;
    let summary = if done {
        format!("Deleted {deployment}")
    } else {
        format!("Delete requested for {deployment}")
    };
    Detail::new(summary)
        .row_opt("Operation", opt(&value["operation_id"]))
        .render()
}

fn init(target: InitTarget, value: &Value) -> String {
    let detail = Detail::new(format!("Wrote {}", s(&value["config"])))
        .row("State directory", s(&value["state_dir"]));
    match target {
        InitTarget::Host => detail.row("Runtime directory", s(&value["runtime_dir"])),
        InitTarget::Server => detail,
    }
    .render()
}

fn invite(value: &Value) -> String {
    Detail::new(format!(
        "Invitation for {} written to {}",
        s(&value["host_name"]),
        s(&value["invitation_file"])
    ))
    .note("Keep it private; it can be used once.")
    .render()
}

fn validate(value: &Value) -> String {
    let mut detail = Detail::new(format!(
        "{} is a valid {} document",
        s(&value["file"]),
        s(&value["kind"])
    ))
    .row_opt(
        "Resolved against",
        resolved_against(&value["resolved_against"]),
    );
    detail = detail.row_opt("Memory fit", opt(&value["effective"]["memory_fit"]));
    // ADR 0039 §3, §7: the uncertified version and checkpoint notes.
    for note in value["notes"].as_array().into_iter().flatten() {
        detail = detail.note(s(note));
    }
    let mut text = detail.render();
    text.push_str(&resource_phases(value));
    // #219: a deployment the resolved card can never start is visible
    // before its start; the host is named as the document names it.
    if let Some(note) =
        table::startup_over_limit(&value["effective"]["startup"], &table::HostNames::new())
    {
        text.push_str(&format!("\nStartup\n  {note}\n"));
    }
    text.push_str(&topology(&value["effective"]["topology"]));
    // SPEC §15.3: without a host, say what was not checked.
    if value["resolved_against"].is_null() || value["effective"]["memory_fit"].is_string() {
        if let Some(items) = value["requires_server"]
            .as_array()
            .filter(|items| !items.is_empty())
        {
            text.push_str("\nNot checked\n");
            for item in items {
                text.push_str(&format!("  {}\n", s(item)));
            }
        }
    }
    text
}

/// The host a deployment was resolved on; a group's hosts, the head first.
fn resolved_against(value: &Value) -> Option<String> {
    match value.as_array() {
        Some(hosts) => Some(hosts.iter().map(s).collect::<Vec<_>>().join(", ")),
        None => opt(value),
    }
}

/// The five phases of a deployment's resources: resolved on a host, by
/// domain; offline, the short form's figures (the host names the domains).
fn resource_phases(value: &Value) -> String {
    const PHASES: [&str; 5] = ["cold", "ready", "parking", "parked", "wake"];
    let line = |phase: &str| -> Option<String> {
        if let Some(resolved) = value["effective"]["resources"][phase].as_object() {
            let parts: Vec<String> = resolved
                .get("allocations")?
                .as_array()?
                .iter()
                .map(|a| {
                    format!(
                        "{} {}",
                        s(&a["domain"]),
                        gib(a["bytes"].as_i64().unwrap_or(0))
                    )
                })
                .collect();
            return Some(parts.join(", "));
        }
        let short = value["resources"][phase].as_object()?;
        Some(format!(
            "gpu {}, ram {}",
            s(&short["gpu"]),
            s(&short["ram"])
        ))
    };
    let lines: Vec<String> = PHASES
        .iter()
        .filter_map(|phase| line(phase).map(|l| format!("  {phase:<9}{l}\n")))
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("\nResources\n{}", lines.concat())
}

/// ADR 0035 §1, §1a: a deployment on several GPUs of one host, or under
/// `topology: auto`: its GPUs in rank order, what each GPU and the host's RAM
/// are charged, and for `auto` each candidate size's per-GPU charge and the
/// size the host would choose now (or why none). Empty otherwise.
fn topology(view: &Value) -> String {
    if !view.is_object() {
        return String::new();
    }
    let peak = |charges: &Value| {
        ["cold", "ready", "parking", "parked", "wake"]
            .iter()
            .filter_map(|phase| charges[*phase].as_i64())
            .max()
            .unwrap_or(0)
    };
    let charge = |charges: &Value| {
        format!(
            "ready {}, peak {}",
            gib(charges["ready"].as_i64().unwrap_or(0)),
            gib(peak(charges))
        )
    };
    let mut out = String::from("\nTopology\n");
    let size = match view["requested"].as_str() {
        Some(auto) => format!("{auto} ({})", s(&view["tensor_parallel"])),
        None => s(&view["tensor_parallel"]),
    };
    out.push_str(&format!("  {:<12}{size}\n", "TP"));
    if let Some(gpus) = view["gpus"].as_array().filter(|g| !g.is_empty()) {
        let gpus: Vec<String> = gpus.iter().map(s).collect();
        out.push_str(&format!("  {:<12}{}\n", "GPUs", gpus.join(", ")));
    }
    out.push_str(&format!(
        "  {:<12}{}\n",
        "Per GPU",
        charge(&view["per_gpu"])
    ));
    if view["system"]["ready"].as_i64().is_some_and(|b| b > 0) {
        out.push_str(&format!(
            "  {:<12}{}\n",
            "Host RAM",
            charge(&view["system"])
        ));
    }
    if let Some(rows) = view["candidates"]["candidates"].as_array() {
        let rows: Vec<String> = rows
            .iter()
            .map(|row| {
                format!(
                    "TP {}: {} per GPU",
                    s(&row["tensor_parallel"]),
                    gib(peak(&row["device"]))
                )
            })
            .collect();
        out.push_str(&format!("  {:<12}{}\n", "Candidates", rows.join("; ")));
        for excluded in view["candidates"]["excluded"]
            .as_array()
            .into_iter()
            .flatten()
        {
            out.push_str(&format!(
                "  {:<12}TP {}: {}\n",
                "",
                s(&excluded["tensor_parallel"]),
                s(&excluded["reason"])
            ));
        }
        match opt(&view["chosen"]) {
            Some(n) => out.push_str(&format!("  {:<12}TP {n} on this host now\n", "Chosen")),
            None => out.push_str(&format!("  {:<12}{}\n", "Chosen", s(&view["note"]))),
        }
    }
    out
}

fn published(value: &Value) -> String {
    match value["published"].as_str() {
        Some("published") => "yes".into(),
        Some("role_not_running") => "when keystone starts".into(),
        Some(other) => other.replace('_', " "),
        None => String::new(),
    }
}

fn engines_file(value: &Value) -> String {
    match opt(&value["revision"]) {
        Some(rev) => format!("{} (revision {rev})", s(&value["engines_file"])),
        None => s(&value["engines_file"]),
    }
}

/// A list of strings joined with `separator`; empty for anything else.
fn words(value: &Value, separator: &str) -> String {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(separator)
        })
        .unwrap_or_default()
}

fn engine_add(value: &Value) -> String {
    Detail::new(format!(
        "Registered {} ({} {})",
        s(&value["profile"]),
        s(&value["engine"]),
        s(&value["version"])
    ))
    .row("Executable", s(&value["executable"]))
    // ADR 0031 §8: a custom engine's command, API, environment and identity.
    .row("Arguments", words(&value["args"], " "))
    .row("API", s(&value["api"]))
    // ADR 0041 §2: an extraction engine's declared field types.
    .row("Field types", words(&value["field_types"], ", "))
    .row("Inputs", words(&value["inputs"], ", "))
    .row("Environment", words(&value["environment"], ", "))
    .row("Pinned root", s(&value["root"]))
    .row("Interpreter", s(&value["interpreter"]))
    .row("Installation", s(&value["installation"]))
    .row("Idle signal", s(&value["idle_signal"]))
    .row("Engine key", s(&value["engine_key"]))
    .row("Deep park", s(&value["deep_park"]))
    // Spec §3: shown only when allowed, so a default registration reads as before.
    .row(
        "Remote code",
        if value["trust_remote_code"] == true {
            "allowed"
        } else {
            ""
        },
    )
    .row("CUDA", s(&value["cuda_home"]))
    .row("Engines file", engines_file(value))
    .row("Published", published(value))
    .render()
}

fn engine_remove(value: &Value) -> String {
    Detail::new(format!("Removed {}", s(&value["removed"])))
        .row("Engines file", engines_file(value))
        .row("Published", published(value))
        .render()
}

fn drain(host: Option<&str>, value: &Value) -> String {
    let host = opt(&value["host"])
        .or(host.map(str::to_owned))
        .unwrap_or_else(|| "this machine".into());
    // Without --wait the result lists `operations`; with it, the settled `deployments`.
    let stops = value["operations"]
        .as_array()
        .or(value["deployments"].as_array())
        .map_or(0, Vec::len);
    let stop_state = opt(&value["stops"])
        .or_else(|| (value["drained"] == true && stops > 0).then(|| "verified".to_owned()));
    let summary = if value["drained"] == true {
        format!("Drained {host}")
    } else {
        format!("Drain requested for {host}")
    };
    Detail::new(summary)
        .row_opt("Host state", opt(&value["host_state"]))
        .row_opt(
            "Stops",
            stop_state.map(|state| format!("{state} ({stops})")),
        )
        .render()
}

fn revoke(host: &str, value: &Value) -> String {
    let name = opt(&value["name"]).unwrap_or_else(|| host.to_owned());
    Detail::new(format!("Revoked {name}"))
        .row("Host ID", s(&value["host_id"]))
        .row("Engines", s(&value["engines"]))
        .note(format!(
            "To bring it back: keystone invite host {name} --recover --output FILE, then keystone join host --join-file FILE --recover on the host."
        ))
        .render()
}

fn prune(value: &Value) -> String {
    let removed = value["removed"].as_array().cloned().unwrap_or_default();
    let bytes = value["removed_bytes"].as_i64().unwrap_or(0);
    let applied = value["applied"] == true;
    let copies = if removed.len() == 1 { "copy" } else { "copies" };
    let summary = match (removed.is_empty(), applied) {
        (true, _) => "Nothing to remove".to_owned(),
        (false, true) => format!(
            "Removed {} unused model {copies} ({})",
            removed.len(),
            gib(bytes)
        ),
        (false, false) => format!(
            "Would remove {} unused model {copies} ({}); run again with --apply to remove {}",
            removed.len(),
            gib(bytes),
            if removed.len() == 1 { "it" } else { "them" }
        ),
    };
    let mut out = Detail::new(summary)
        .row("Model store", s(&value["model_store"]))
        .render();
    if !removed.is_empty() {
        let rows: Vec<(String, String)> = removed
            .iter()
            .map(|r| {
                (
                    s(&r["key"]),
                    r["bytes"].as_i64().map(gib).unwrap_or_default(),
                )
            })
            .collect();
        let width = rows
            .iter()
            .map(|(k, _)| k.chars().count())
            .max()
            .unwrap_or(0);
        out.push('\n');
        for (key, size) in rows {
            out.push_str(&format!(
                "  {key}{}   {size}\n",
                " ".repeat(width - key.chars().count())
            ));
        }
    }
    out
}
fn installer_record(title: &str, value: &Value) -> String {
    let mut detail = Detail::new(crate::output::terminal_text(title).into_owned());
    // ADR 0044 §§3–5: unknown/null coverage, receipts and the registration
    // handoff must remain visible in text just as in the complete JSON result.
    if let Some(fields) = value.as_object() {
        for (key, value) in fields {
            if key == "log_tail" {
                continue;
            }
            detail = detail.row(
                crate::output::terminal_text(key.as_str()).as_ref(),
                crate::output::terminal_text(value.to_string()).into_owned(),
            );
        }
    } else {
        detail = detail.row(
            "result",
            crate::output::terminal_text(value.to_string()).into_owned(),
        );
    }
    let mut output = detail.render();
    if let Some(tail) = value["log_tail"].as_str() {
        output.push_str("\nBuild log tail (redacted):\n");
        output.push_str(crate::output::terminal_text(tail).as_ref());
        if !output.ends_with('\n') {
            output.push('\n');
        }
    }
    output
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::grammar::{InitTarget, LifecycleAction};
    use serde_json::json;
    use std::path::PathBuf;

    fn ctx(name: Option<&str>) -> (HostNames, Option<String>) {
        let mut names = HostNames::new();
        names.insert("h1".into(), "gpu-box".into());
        (names, name.map(str::to_owned))
    }

    fn run(command: Command, value: serde_json::Value, name: Option<&str>) -> String {
        let (names, deployment_name) = ctx(name);
        render(
            &command,
            &value,
            &Context {
                names: &names,
                deployment_name,
            },
        )
    }

    fn deploy(wait: bool) -> Command {
        Command::Deploy {
            file: Some(PathBuf::from("my-model.yaml")),
            activate: true,
            wait,
            revision: None,
            hf_endpoint: None,
            engine_env: vec![],
        }
    }

    fn deployment() -> serde_json::Value {
        json!({
            "name": "my-model", "observed_state": "ready", "revision": "1",
            "ready_instances": 1, "desired_instances": 1,
            "startup": {"bytes": 18_467_520_512i64}, "context": {"tokens": 26752},
            "latest_operation": {"kind": "initialize", "state": "succeeded"},
            "instances": [{"host_id": "h1", "index": 0}]
        })
    }

    // T02 (ADR 0021)
    #[test]
    fn deploy_without_wait_names_the_deployment_and_operation() {
        let receipt = json!({"api_version": "1", "deployment_id": "01D", "joined": false,
            "operation_id": "01OP", "revision": "1", "checkpoint_digest": "pending",
            "notice": "the checkpoint digest of my-model is being measured"});
        assert_eq!(
            run(deploy(false), receipt, Some("my-model")),
            "Deployment my-model created (revision 1)\n\n  Deployment ID       01D\n  Operation           01OP\n  Checkpoint digest   being measured\n"
        );
    }

    // T02 (ADR 0021)
    #[test]
    fn deploy_with_wait_prints_the_state_not_the_record() {
        let value = json!({"deployment": deployment(), "receipt": {"operation_id": "01OP", "revision": "1"}});
        assert_eq!(
            run(deploy(true), value, Some("my-model")),
            "Deployed my-model: ready\n\n  Revision    1\n  Hosts       gpu-box\n  Ready       1/1\n  Startup     17.2 GiB\n  Context     26752 tokens\n  Operation   initialize succeeded\n"
        );
    }

    // T02 (ADR 0021): asynchronous lifecycle requests, joined or new.
    #[test]
    fn lifecycle_requests_and_joins() {
        let park = Command::Lifecycle {
            action: LifecycleAction::Park,
            deployment: "my-model".into(),
        };
        assert_eq!(
            run(
                park.clone(),
                json!({"operation_id": "01OP", "joined": false}),
                None
            ),
            "Park requested for my-model\n\n  Operation   01OP\n"
        );
        assert_eq!(
            run(park, json!({"operation_id": "01OP", "joined": true}), None),
            "Joined the park already in progress for my-model\n\n  Operation   01OP\n"
        );
    }

    // T02 (ADR 0021): with --wait the result holds the deployment.
    #[test]
    fn lifecycle_with_wait_reports_the_outcome() {
        let stop = Command::InstanceLifecycle {
            action: LifecycleAction::Stop,
            deployment: "my-model".into(),
            instance: 0,
        };
        let mut d = deployment();
        d["observed_state"] = json!("stopped");
        assert_eq!(
            run(stop, json!({"deployment": d, "receipt": {"operation_id": "01OP"}}), None),
            "Stopped instance 0 of my-model: stopped\n\n  Ready       1/1\n  Hosts       gpu-box\n  Operation   initialize succeeded\n"
        );
    }

    // T02 T04 (ADR 0021)
    #[test]
    fn enrolment_commands() {
        assert_eq!(
            run(
                Command::Init(InitTarget::Host),
                json!({"config": "host.yaml", "initialized": true, "state_dir": "/s", "runtime_dir": "/s/runtime"}),
                None
            ),
            "Wrote host.yaml\n\n  State directory     /s\n  Runtime directory   /s/runtime\n"
        );
        assert_eq!(
            run(Command::Invite { name: "gpu-box".into(), recover: false }, json!({"host_name": "gpu-box", "invitation_file": "gpu-box.join"}), None),
            "Invitation for gpu-box written to gpu-box.join\n\nKeep it private; it can be used once.\n"
        );
        assert_eq!(
            run(
                Command::Join {
                    join_file: "gpu-box.join".into(),
                    recover: false
                },
                json!({"enrolled": true, "host_id": "01H"}),
                None
            ),
            "Joined the server\n\n  Host ID   01H\n"
        );
    }

    // T02 (ADR 0018, ADR 0021)
    #[test]
    fn engine_add_and_remove() {
        let add = Command::EngineAdd {
            path: None,
            name: None,
            deep_park: None,
            drift: crate::grammar::DriftChoice::default(),
            args: vec![],
            approved_options: vec![],
            approved_paths: vec![],
            env: vec![],
            approved_env: vec![],
            allow_remote_code: false,
        };
        let value = json!({"profile": "vllm", "engine": "vllm", "version": "0.29.0", "executable": "/v/bin/vllm",
            "deep_park": "enabled", "cuda_home": "/usr/local/cuda", "engines_file": "/c/engines.yaml",
            "revision": 1, "published": "role_not_running"});
        assert_eq!(
            run(add, value, None),
            "Registered vllm (vllm 0.29.0)\n\n  Executable     /v/bin/vllm\n  Deep park      enabled\n  CUDA           /usr/local/cuda\n  Engines file   /c/engines.yaml (revision 1)\n  Published      when keystone starts\n"
        );
        let remove = Command::EngineRemove {
            name: "vllm".into(),
            drain: false,
            yes: true,
        };
        assert_eq!(
            run(
                remove,
                json!({"engines_file": "/c/engines.yaml", "published": "published", "removed": "vllm", "revision": 3}),
                None
            ),
            "Removed vllm\n\n  Engines file   /c/engines.yaml (revision 3)\n  Published      yes\n"
        );
    }

    // Review focus 3: absent fields print nothing and never panic.
    #[test]
    fn absent_fields_are_left_out() {
        let park = Command::Lifecycle {
            action: LifecycleAction::Start,
            deployment: "m".into(),
        };
        assert_eq!(run(park, json!({}), None), "Start requested for m\n");
        assert_eq!(run(deploy(false), json!({}), None), "Deployment created\n");
    }

    // T02 (ADR 0021): inspect keeps every field; no text output starts with `{`.
    #[test]
    fn inspect_and_fallback_never_print_json() {
        let inspect = Command::Inspect {
            resource: crate::grammar::Resource::Deployment,
            id: Some("my-model".into()),
            effective: false,
        };
        let text = run(inspect, deployment(), None);
        assert!(text.starts_with("Deployment my-model\n\n"), "{text}");
        assert!(
            text.lines()
                .any(|l| l.trim_start().starts_with("Observed State") && l.ends_with(" ready")),
            "{text}"
        );
        let validate = Command::Validate {
            file: "d.yaml".into(),
            hosts: vec![],
            sets: vec![],
        };
        assert_eq!(
            run(
                validate,
                json!({"file": "d.yaml", "kind": "deployment", "valid": true, "resolved_against": null}),
                None
            ),
            "d.yaml is a valid deployment document\n"
        );
    }

    // T02 (ADR 0021): the match in `render` is exhaustive, so a new command
    // cannot fall through unnoticed; every command renders text, never JSON.
    #[test]
    fn every_command_renders_text() {
        use crate::grammar::{ListResource, Role};
        let all = vec![
            Command::Start(Role::Server),
            Command::Init(InitTarget::Server),
            Command::Invite {
                name: "h".into(),
                recover: false,
            },
            Command::Join {
                join_file: "j".into(),
                recover: false,
            },
            Command::List {
                resource: ListResource::Hosts,
            },
            Command::Inspect {
                resource: crate::grammar::Resource::Host,
                id: None,
                effective: false,
            },
            Command::Doctor { host: "h".into() },
            deploy(false),
            Command::Status {
                deployment: "d".into(),
                watch: false,
            },
            Command::Lifecycle {
                action: LifecycleAction::Park,
                deployment: "d".into(),
            },
            Command::InstanceLifecycle {
                action: LifecycleAction::Park,
                deployment: "d".into(),
                instance: 0,
            },
            Command::Delete {
                deployment: "d".into(),
                stop: true,
            },
            Command::Validate {
                file: "f".into(),
                hosts: vec![],
                sets: vec![],
            },
            Command::ShowDrafters {
                file: "catalog.yaml".into(),
            },
            Command::ValidateDrafters {
                file: "catalog.yaml".into(),
            },
            Command::CompareDrafters {
                file: "catalog.yaml".into(),
                scope: None,
            },
            Command::GenerateDeployment {
                catalog: "catalog.yaml".into(),
                entry: "plain".into(),
                hosts: vec!["policy.yaml".into()],
            },
            Command::ConfigShow {
                role: None,
                sets: vec![],
            },
            Command::Drain {
                host: None,
                wait: false,
            },
            Command::Revoke { host: "h".into() },
            Command::PruneSources {
                host_config: "h.yaml".into(),
                apply: false,
                referenced_file: None,
            },
            Command::EngineDetect { paths: vec![] },
            Command::EngineAdd {
                path: None,
                name: None,
                deep_park: None,
                drift: crate::grammar::DriftChoice::default(),
                args: vec![],
                approved_options: vec![],
                approved_paths: vec![],
                env: vec![],
                approved_env: vec![],
                allow_remote_code: false,
            },
            Command::EngineList,
            Command::EngineRemove {
                name: "v".into(),
                drain: false,
                yes: true,
            },
        ];
        for command in all {
            let name = format!("{command:?}");
            let text = run(command, json!({}), None);
            assert!(!text.starts_with('{'), "{name}: {text}");
        }
    }

    // T02 (ADR 0021): review fixes, joined without a revision and a nameless record.
    #[test]
    fn deploy_edge_cases() {
        assert_eq!(
            run(deploy(false), json!({"joined": true}), Some("my-model")),
            "Deployment my-model already accepted\n"
        );
        let mut d = deployment();
        d["name"] = json!(null);
        let text = run(deploy(true), json!({"deployment": d}), Some("my-model"));
        assert!(text.starts_with("Deployed my-model: ready\n"), "{text}");
    }

    /// Five phases charging `ready` everywhere but the parked phase.
    fn phases(ready: i64) -> serde_json::Value {
        json!({"cold": ready, "ready": ready, "parking": ready, "parked": 0, "wake": ready})
    }

    /// The topology view `deploy`, `validate config` and status share
    /// (`keystone_config::effective::topology_view`): 30 GiB of weights on two
    /// 40 GiB cards under `topology: auto`, as resolved on its host.
    fn auto_view(chosen: serde_json::Value) -> serde_json::Value {
        const GIB: i64 = 1 << 30;
        let mut view = json!({
            "tensor_parallel": 1, "gpus": ["gpu0"],
            "per_gpu": phases(41_070_624_746), "system": phases(4 * GIB),
            "requested": "auto",
            "candidates": {"weights_measured": true,
                "candidates": [
                    {"tensor_parallel": 1, "device": phases(41_070_624_746),
                     "system": phases(4 * GIB)},
                    {"tensor_parallel": 2, "device": phases(35_433_480_129),
                     "system": phases(7 * GIB)}],
                "excluded": [{"tensor_parallel": 3, "reason": "insufficient_gpus"}]},
            "chosen": chosen,
        });
        if view["chosen"].is_null() {
            view["note"] = json!("no size is chosen until the checkpoint is measured");
        }
        view
    }

    /// A text block: each line followed by a newline.
    fn block(lines: &[&str]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    /// The Topology block of [`auto_view`] choosing one GPU.
    fn auto_block() -> String {
        block(&[
            "",
            "Topology",
            "  TP          auto (1)",
            "  GPUs        gpu0",
            "  Per GPU     ready 38.2 GiB, peak 38.2 GiB",
            "  Host RAM    ready 4.0 GiB, peak 4.0 GiB",
            "  Candidates  TP 1: 38.2 GiB per GPU; TP 2: 33.0 GiB per GPU",
            "              TP 3: insufficient_gpus",
            "  Chosen      TP 1 on this host now",
        ])
    }

    // T46 (ADR 0035 §§1, 1a): `deploy` prints a Topology block after the
    // deployment's rows: the size (`auto (N)` under `topology: auto`), the
    // GPUs in rank order, each GPU's and host RAM's charge, and under `auto`
    // each candidate's per-GPU charge, the sizes left out and the size this
    // host would choose now (or why none yet). A deployment on one GPU
    // without `auto` prints none (`deploy_with_wait_prints_the_state_not_the_record`).
    #[test]
    fn deploy_prints_the_topology_block() {
        let rows = block(&[
            "Deployed my-model: ready",
            "",
            "  Revision    1",
            "  Hosts       gpu-box",
            "  Ready       1/1",
            "  Startup     17.2 GiB",
            "  Context     26752 tokens",
            "  Operation   initialize succeeded",
        ]);
        let with = |view: serde_json::Value| {
            let mut d = deployment();
            d["topology"] = view;
            run(deploy(true), json!({"deployment": d}), Some("my-model"))
        };
        assert_eq!(with(auto_view(json!(1))), format!("{rows}{}", auto_block()));
        assert!(with(auto_view(serde_json::Value::Null))
            .ends_with("  Chosen      no size is chosen until the checkpoint is measured\n"));
        let explicit = json!({"tensor_parallel": 2, "gpus": ["gpu0", "gpu1"],
            "per_gpu": phases(35_433_480_129), "system": phases(7 << 30)});
        assert_eq!(
            with(explicit),
            format!(
                "{rows}{}",
                block(&[
                    "",
                    "Topology",
                    "  TP          2",
                    "  GPUs        gpu0, gpu1",
                    "  Per GPU     ready 33.0 GiB, peak 33.0 GiB",
                    "  Host RAM    ready 7.0 GiB, peak 7.0 GiB",
                ])
            )
        );
    }

    // T46 (ADR 0035 §§1, 1a): `validate config --host` prints the same
    // Topology block after the resources; without a topology view (one GPU,
    // no `auto`) it prints none.
    #[test]
    fn validate_prints_the_topology_block() {
        let mut value = json!({"file": "auto.yaml", "kind": "deployment",
            "resolved_against": "gpu-box", "effective": {}});
        let plain = validate(&value);
        assert_eq!(
            plain,
            block(&[
                "auto.yaml is a valid deployment document",
                "",
                "  Resolved against   gpu-box",
            ])
        );
        value["effective"]["topology"] = auto_view(json!(1));
        assert_eq!(validate(&value), format!("{plain}{}", auto_block()));
    }

    // T41 (ADR 0039 §3, §7): validate prints a native TensorFold
    // deployment's uncertified notes after the rows.
    #[test]
    fn validate_prints_the_native_tensorfold_notes() {
        let value = json!({"file": "tf.yaml", "kind": "deployment",
            "resolved_against": "host-a", "effective": {},
            "notes": [keystone_config::tensorfold_native::CHECKPOINT_NOTE]});
        assert_eq!(
            validate(&value),
            block(&[
                "tf.yaml is a valid deployment document",
                "",
                "  Resolved against   host-a",
                "",
                keystone_config::tensorfold_native::CHECKPOINT_NOTE,
            ])
        );
    }

    // T02 (ADR 0021): the results `delete` and `drain --wait` really return.
    #[test]
    fn delete_and_settled_drain_shapes() {
        let delete = || Command::Delete {
            deployment: "my-model".into(),
            stop: true,
        };
        assert_eq!(
            run(
                delete(),
                json!({"operation_id": "01OP", "deployment_id": "01D", "revision": "1", "joined": false, "deleted": true}),
                None
            ),
            "Deleted my-model\n\n  Operation   01OP\n"
        );
        assert_eq!(
            run(
                delete(),
                json!({"deleted": false, "cleanup": "pending", "deployment_id": "01D", "operations": []}),
                None
            ),
            "Delete requested for my-model\n"
        );
        let drain = Command::Drain {
            host: None,
            wait: true,
        };
        assert_eq!(
            run(
                drain,
                json!({"host": "gpu-box", "host_state": "online", "drained": true, "deployments": [{"operation_id": "01OP", "state": "succeeded"}], "refused": []}),
                None
            ),
            "Drained gpu-box\n\n  Host state   online\n  Stops        verified (1)\n"
        );
    }

    // T02 (ADR 0021): drain, revoke and prune summaries.
    #[test]
    fn host_maintenance_commands() {
        assert_eq!(
            run(Command::Revoke { host: "gpu-box".into() }, json!({"host_id": "01H", "name": "gpu-box", "revoked": true, "newly_revoked": true, "engines": "retained"}), None),
            "Revoked gpu-box\n\n  Host ID   01H\n  Engines   retained\n\nTo bring it back: keystone invite host gpu-box --recover --output FILE, then keystone join host --join-file FILE --recover on the host.\n"
        );
        assert_eq!(
            run(
                Command::Drain {
                    host: Some("gpu-box".into()),
                    wait: false
                },
                json!({"host": "gpu-box", "host_state": "offline", "drained": false, "stops": "pending", "operations": [{"deployment_id": "01D", "instance": 0, "operation_id": "01OP"}]}),
                None
            ),
            "Drain requested for gpu-box\n\n  Host state   offline\n  Stops        pending (1)\n"
        );
        assert_eq!(
            run(Command::PruneSources { host_config: "h.yaml".into(), apply: false, referenced_file: None }, json!({"model_store": "/m", "applied": false, "removed": [{"key": "sources/hf/a", "bytes": 1073741824}], "removed_bytes": 1073741824, "kept": [], "skipped": []}), None),
            "Would remove 1 unused model copy (1.0 GiB); run again with --apply to remove it\n\n  Model store   /m\n\n  sources/hf/a   1.0 GiB\n"
        );
    }

    #[test]
    fn installer_views_escape_upstream_controls_but_keep_line_breaks() {
        let value = json!({
            "command":{"program":"git\u{9b}31m"},
            "message":"message\u{9b}31m",
            "log_tail":"first\n\u{1b}]0;title\u{7}\rrewritten\tcell\u{9b}31m\nlast\n",
        });
        for command in [
            Command::EngineInstallStatus {
                operation: "operation\u{9b}".into(),
                host: None,
            },
            Command::EngineInstall {
                file: "engine.yaml".into(),
                preview: true,
                host: None,
                confirm: None,
                yes: false,
                python_version: None,
                python_executable: None,
            },
        ] {
            let text = run(command, value.clone(), None);
            assert!(text
                .chars()
                .all(|character| character == '\n' || !character.is_control()));
            assert!(text.contains("message\\u{9b}31m"), "{text}");
            assert!(text.contains("git\\u{9b}31m"), "{text}");
        }
        let text = installer_record("operation", &value);
        assert!(text.contains("first\n\\u{1b}]0;title\\u{7}\\rrewritten\\tcell\\u{9b}31m\nlast\n"));
    }

    #[test]
    fn version_marks_prerelease_without_altering_the_first_two_lines() {
        let release = run(
            Command::Version,
            json!({"name": "keystone", "version": "0.3.0", "commit": "abc1234", "prerelease": false}),
            None,
        );
        assert_eq!(release, "keystone 0.3.0\ncommit: abc1234\n");

        let dev = run(
            Command::Version,
            json!({"name": "keystone", "version": "0.3.0-dev", "commit": null, "prerelease": true}),
            None,
        );
        assert_eq!(
            dev,
            "keystone 0.3.0-dev\ncommit: not recorded in this build\nbuild: prerelease (not a published release)\n"
        );
    }
}
