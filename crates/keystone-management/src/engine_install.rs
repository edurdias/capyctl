//! SPEC §14 / ADR 0044 §§3–5: one authenticated installation control surface.
use crate::host_admin::{self, Failure, HostAdminSource, Operation};
use axum::{
    body::to_bytes,
    extract::{Path, Query, Request, State},
    http::header,
    response::Response,
    routing::{get, post},
    Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

type Source = Arc<dyn HostAdminSource>;

pub(crate) fn routes() -> Router<Source> {
    Router::new()
        .route(
            "/management/v1/hosts/{host}/engine-installs/inputs",
            post(upload),
        )
        .route(
            "/management/v1/hosts/{host}/engine-installs/preview",
            post(preview),
        )
        .route(
            "/management/v1/hosts/{host}/engine-installs",
            get(list).post(start),
        )
        .route(
            "/management/v1/hosts/{host}/engine-installs/{id}/uninstall/preview",
            post(uninstall_preview),
        )
        .route(
            "/management/v1/hosts/{host}/engine-installs/{id}/uninstall",
            post(uninstall),
        )
        .route("/management/v1/operations/{id}", get(status))
        .route("/management/v1/operations/{id}/cancel", post(cancel))
}

fn invalid() -> Failure {
    Failure {
        code: "invalid_request".into(),
        message: "Invalid engine installation request".into(),
    }
}

async fn body(request: Request) -> Result<Value, Failure> {
    if request.uri().query().is_some() {
        return Err(invalid());
    }
    let is_json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
        });
    if !is_json {
        return Err(Failure {
            code: "unsupported_media_type".into(),
            message: "JSON content type required".into(),
        });
    }
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        to_bytes(request.into_body(), host_admin::MAX_BODY_BYTES),
    )
    .await
    .map_err(|_| Failure {
        code: "deadline_exceeded".into(),
        message: "Request body deadline exceeded".into(),
    })?
    .map_err(|_| Failure {
        code: "body_too_large".into(),
        message: "Request body exceeds 64 KiB".into(),
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if !value.is_object() {
        return Err(invalid());
    }
    Ok(value)
}

async fn dispatch(
    source: Source,
    principal: crate::ui_sessions::Principal,
    host: String,
    request: Request,
    action: &str,
    id: Option<String>,
) -> Response {
    let mut value = match body(request).await {
        Ok(value) => value,
        Err(failure) => return failure.response(),
    };
    // Never accept store usage, accounting evidence or a different operation
    // through a caller-controlled body (ADR 0044 §5).
    if value.get("action").is_some_and(|v| v != action)
        || value.get("usage").is_some()
        || value.get("usage_json").is_some()
        || value.get("accounting").is_some()
    {
        return invalid().response();
    }
    if matches!(action, "start" | "uninstall") {
        let Some(digest) = value["digest"]
            .as_str()
            .and_then(keystone_config::engine_install::normalize_confirmation_digest)
        else {
            return Failure {
                code: "confirmation_required".into(),
                message: "Supply the complete SHA-256 confirmation digest from the preview".into(),
            }
            .response();
        };
        if let std::borrow::Cow::Owned(digest) = digest {
            value["digest"] = json!(digest);
        }
    }
    value["action"] = json!(action);
    if let Some(id) = id {
        if value.get("operation_id").is_some_and(|v| v != &id) {
            return invalid().response();
        }
        value["operation_id"] = json!(id);
    }
    host_admin::execute(source, principal, host, Operation::EngineInstall(value)).await
}

macro_rules! input_route {
    ($name:ident, $action:literal) => {
        async fn $name(
            State(source): State<Source>,
            Path(host): Path<String>,
            axum::Extension(principal): axum::Extension<crate::ui_sessions::Principal>,
            request: Request,
        ) -> Response {
            dispatch(source, principal, host, request, $action, None).await
        }
    };
}
input_route!(upload, "upload");
input_route!(preview, "preview");
input_route!(start, "start");

async fn empty(request: Request) -> bool {
    tokio::time::timeout(Duration::from_secs(5), to_bytes(request.into_body(), 1))
        .await
        .is_ok_and(|result| result.is_ok_and(|bytes| bytes.is_empty()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallListQuery {
    after_operation_id: Option<String>,
    limit: Option<u32>,
}

async fn list(
    State(source): State<Source>,
    Path(host): Path<String>,
    query: Result<Query<InstallListQuery>, axum::extract::rejection::QueryRejection>,
    axum::Extension(principal): axum::Extension<crate::ui_sessions::Principal>,
    request: Request,
) -> Response {
    let Ok(Query(query)) = query else {
        return invalid().response();
    };
    if !empty(request).await {
        return invalid().response();
    }
    let mut body = json!({"action":"list"});
    if let Some(after) = query.after_operation_id {
        body["after_operation_id"] = json!(after);
    }
    if let Some(limit) = query.limit {
        body["limit"] = json!(limit);
    }
    host_admin::execute(source, principal, host, Operation::EngineInstall(body)).await
}

async fn uninstall_preview(
    State(source): State<Source>,
    Path((host, id)): Path<(String, String)>,
    axum::Extension(principal): axum::Extension<crate::ui_sessions::Principal>,
    request: Request,
) -> Response {
    dispatch(
        source,
        principal,
        host,
        request,
        "uninstall_preview",
        Some(id),
    )
    .await
}
async fn uninstall(
    State(source): State<Source>,
    Path((host, id)): Path<(String, String)>,
    axum::Extension(principal): axum::Extension<crate::ui_sessions::Principal>,
    request: Request,
) -> Response {
    dispatch(source, principal, host, request, "uninstall", Some(id)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedHost {
    host: String,
}

async fn inspect(
    source: Source,
    principal: crate::ui_sessions::Principal,
    id: String,
    host: String,
    request: Request,
    action: &str,
) -> Response {
    if host.is_empty() || !empty(request).await {
        return invalid().response();
    }
    host_admin::execute(
        source,
        principal,
        host,
        Operation::EngineInstall(json!({"action":action,"operation_id":id})),
    )
    .await
}
async fn status(
    State(source): State<Source>,
    Path(id): Path<String>,
    query: Result<Query<SelectedHost>, axum::extract::rejection::QueryRejection>,
    axum::Extension(principal): axum::Extension<crate::ui_sessions::Principal>,
    request: Request,
) -> Response {
    let Ok(Query(query)) = query else {
        return invalid().response();
    };
    inspect(source, principal, id, query.host, request, "status").await
}
async fn cancel(
    State(source): State<Source>,
    Path(id): Path<String>,
    query: Result<Query<SelectedHost>, axum::extract::rejection::QueryRejection>,
    axum::Extension(principal): axum::Extension<crate::ui_sessions::Principal>,
    request: Request,
) -> Response {
    let Ok(Query(query)) = query else {
        return invalid().response();
    };
    inspect(source, principal, id, query.host, request, "cancel").await
}
