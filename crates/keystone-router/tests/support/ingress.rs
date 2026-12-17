use std::sync::Arc;

use keystone_agent::ingress::{EngineAccess, Ingress, IngressScope};
use keystone_config::effective::DeploymentApi;

/// Synthetic per-launch credential, accepted only by this test's host ingress.
pub fn gate_key() -> String {
    "01".repeat(32)
}

/// A real authenticated host forwarding boundary, not a remote-lane stub.
pub struct HostIngress {
    pub endpoint: String,
    ingress: Arc<Ingress>,
    scope: IngressScope,
    task: tokio::task::JoinHandle<()>,
}

impl HostIngress {
    pub async fn start(
        engine_endpoint: &str,
        deployment: &str,
        served: &str,
        generation: i64,
        api: DeploymentApi,
    ) -> Self {
        let target = engine_endpoint
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .unwrap();
        let ingress = Ingress::traced(keystone_trace::Tracing::off()).unwrap();
        let scope = IngressScope {
            host_id: "host-a".into(),
            deployment_id: deployment.into(),
            binding_id: "binding-1".into(),
            incarnation: "incarnation-1".into(),
            member_id: "head".into(),
            generation,
            revision: 1,
            instance_index: 0,
        };
        ingress
            .register(scope.clone(), target, served.into(), [1; 32], [2; 32])
            .unwrap();
        ingress
            .bind_handle(&scope, "launch-1", EngineAccess::builtin().with_api(api))
            .unwrap();
        ingress.open(&scope).unwrap();
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", socket.local_addr().unwrap());
        let router = ingress.clone().router();
        let task = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        let path = match api {
            DeploymentApi::Chat => "/v1/chat/completions",
            DeploymentApi::Decisions | DeploymentApi::Extractions => "/v1/systemone",
            DeploymentApi::Embeddings => "/v1/embeddings",
            DeploymentApi::Videos => "/v1/videos",
        };
        // Prove this is an authenticated boundary before exercising the router's
        // valid credential. A missing credential must not reach the engine.
        let refused = reqwest::Client::new()
            .post(format!("{endpoint}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), axum::http::StatusCode::FORBIDDEN);
        Self {
            endpoint,
            ingress,
            scope,
            task,
        }
    }

    pub fn current_requests(&self) -> usize {
        self.ingress.current_requests(&self.scope).unwrap()
    }
}

impl Drop for HostIngress {
    fn drop(&mut self) {
        self.task.abort();
    }
}
