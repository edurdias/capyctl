//! SPEC §§10, 13.3 / ADR 0050. These routes are inside ADR 0040's principal,
//! origin and no-store layer. Neither management errors nor audit events echo input.
use crate::{
    error,
    ui_sessions::{self, Principal, SessionVerifier},
};
use axum::{
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use keystone_store::{
    inference_keys::{fingerprint, Actor, InferenceKeys, Refusal},
    Store,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// Only the composed router produces this credential after verifying the
/// local desktop grant and matching both method and key route.
#[derive(Clone, Copy)]
pub(crate) struct DesktopKeyManager(());
impl DesktopKeyManager {
    pub(crate) fn from_verified_scope(
        grant: &crate::desktop_grants::DesktopPrincipal,
    ) -> Option<Self> {
        (grant.scope() == keystone_store::desktop_grants::DesktopScope::Manage).then_some(Self(()))
    }
}
fn principal(request: &mut Request) -> Result<Principal, Box<Response>> {
    if request.uri().query().is_some() {
        return Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            false,
        )));
    }
    match (
        request.extensions_mut().remove::<Principal>(),
        request.extensions().get::<DesktopKeyManager>(),
    ) {
        (Some(p @ (Principal::Admin | Principal::Session(_))), _)
        | (Some(p @ Principal::Desktop(_)), Some(_)) => Ok(p),
        _ => Err(Box::new(error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            false,
        ))),
    }
}
pub(crate) fn router(state: Arc<SessionVerifier>) -> Router {
    Router::new()
        .route(
            "/management/v1/inference/keys",
            get(list).head(crate::method_denied).post(create),
        )
        .route(
            "/management/v1/inference/keys/{selector}/revoke",
            post(revoke),
        )
        .with_state(state)
}
fn refused(reason: Refusal) -> Response {
    let (status, code) = match reason {
        Refusal::InvalidName => (StatusCode::BAD_REQUEST, "inference_key_name_invalid"),
        Refusal::Duplicate => (StatusCode::CONFLICT, "inference_key_name_in_use"),
        Refusal::Limit => (StatusCode::CONFLICT, "inference_key_limit"),
        Refusal::Last => (StatusCode::CONFLICT, "inference_key_last"),
        Refusal::NotFound => (StatusCode::NOT_FOUND, "inference_key_not_found"),
        Refusal::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    };
    error(status, code, false)
}
// T63 / ADRs 0040, 0046: sign-out and grant revocation hold this same store
// lock while removing the credential. A body read must not extend its authority.
async fn write<T: IntoResponse + Send + 'static>(
    state: Arc<SessionVerifier>,
    principal: Principal,
    apply: impl FnOnce(&InferenceKeys, &Store, Actor) -> Result<T, Refusal> + Send + 'static,
) -> Response {
    tokio::task::spawn_blocking(move || {
        let result = {
            let Ok(store) = state.store.lock() else {
                return refused(Refusal::Internal);
            };
            let actor = match principal {
                Principal::Admin => Actor::Administrator,
                Principal::Session(session) if session.is_active() => Actor::BrowserSession,
                Principal::Desktop(grant) if grant.is_active() => Actor::DesktopGrant {
                    grant_id: grant.id().into(),
                    grant_name: keystone_domain::redact::redact_urls(grant.name()).into_owned(),
                },
                Principal::Session(_) | Principal::Desktop(_) => {
                    return error(StatusCode::UNAUTHORIZED, "unauthenticated", false)
                }
            };
            apply(&state.inference_keys, &store, actor)
        };
        match result {
            Ok(reply) => reply.into_response(),
            Err(reason) => refused(reason),
        }
    })
    .await
    .unwrap_or_else(|_| refused(Refusal::Internal))
}
async fn list(State(state): State<Arc<SessionVerifier>>, mut request: Request) -> Response {
    if let Err(response) = principal(&mut request) {
        return *response;
    }
    match state.inference_keys.list() {
        Ok(keys) => Json(json!({"api_version":"1","keys":keys})).into_response(),
        Err(reason) => refused(reason),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
}
async fn create(State(state): State<Arc<SessionVerifier>>, mut request: Request) -> Response {
    let principal = match principal(&mut request) {
        Ok(principal) => principal,
        Err(response) => return *response,
    };
    let Some(Create { name }) = ui_sessions::body(request)
        .await
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok())
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    };
    write(state, principal, move |keys, store, actor| {
        let secret = format!(
            "inference_{}",
            ui_sessions::random_token().map_err(|_| Refusal::Internal)?
        );
        let key = keys.create(
            store,
            &name,
            fingerprint(&secret),
            ui_sessions::now_ms(),
            actor,
        )?;
        Ok((
            StatusCode::CREATED,
            Json(json!({"api_version":"1","key":key,"secret":secret})),
        ))
    })
    .await
}
async fn revoke(
    State(state): State<Arc<SessionVerifier>>,
    Path(selector): Path<String>,
    mut request: Request,
) -> Response {
    let principal = match principal(&mut request) {
        Ok(principal) => principal,
        Err(response) => return *response,
    };
    if !ui_sessions::body(request).await.is_ok_and(|bytes| {
        bytes.is_empty()
            || serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes)
                .is_ok_and(|m| m.is_empty())
    }) {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    }
    write(state, principal, move |keys, store, actor| {
        let key = keys.revoke(store, &selector, ui_sessions::now_ms(), actor)?;
        Ok(Json(json!({"api_version":"1","key":key,"revoked":true})))
    })
    .await
}
