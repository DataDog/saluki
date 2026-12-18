use std::sync::{Arc, Mutex};

use saluki_api::{
    extract::State,
    response::IntoResponse,
    routing::{get, Router},
    APIHandler, StatusCode,
};
use saluki_common::collections::FastHashMap;
use serde::Serialize;

use super::RegistryState;

#[derive(Serialize)]
struct SimpleComponentState {
    live: bool,
    ready: bool,
}

/// State used for the healthy registry API handler.
#[derive(Clone)]
pub struct HealthRegistryState {
    inner: Arc<Mutex<RegistryState>>,
}

impl HealthRegistryState {
    fn get_response(&self, check_ready: bool) -> (StatusCode, String) {
        // We specifically do this all here because we want to ensure the state is locked for both determining if the
        // ready/live state is passing/failing, as well as serializing that same state data to JSON, to avoid
        // inconsistencies between the two.

        let health_state = {
            let inner = self.inner.lock().unwrap();
            let mut health_state = FastHashMap::default();

            for component_state in &inner.component_state {
                let simple_state = SimpleComponentState {
                    live: component_state.is_live(),
                    ready: component_state.is_ready(),
                };
                health_state.insert(component_state.name.to_string(), simple_state);
            }

            health_state
        };

        // Run through the collected component health states to determine our overall passing/failing status
        // depending on what endpoint this is being called for.
        let passing = health_state
            .values()
            .all(|health| if check_ready { health.ready } else { health.live });
        let status = if passing {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };

        let rendered = serde_json::to_string(&health_state).unwrap();

        (status, rendered)
    }

    fn get_ready_response(&self) -> (StatusCode, String) {
        self.get_response(true)
    }

    fn get_live_response(&self) -> (StatusCode, String) {
        self.get_response(false)
    }
}

/// An API handler for reporting the health of all components.
///
/// This handler exposes two main routes -- `/ready` and `/live` -- which return the overall readiness and
/// liveness of all registered components, respectively. Each route will return a successful response (200 OK) if all
/// components are ready/live, or a failure response (503 Service Unavailable) if any (or all) of the components aren't
/// ready/live, respectively.
///
/// In both cases, the response body will be a JSON object with all registered components, each with their individual
/// readiness and liveness status, as well as the response latency (in seconds) for the component to respond to the
/// latest liveness probe.
pub struct HealthAPIHandler {
    state: HealthRegistryState,
}

impl HealthAPIHandler {
    pub(super) fn from_state(inner: Arc<Mutex<RegistryState>>) -> Self {
        Self {
            state: HealthRegistryState { inner },
        }
    }

    #[expect(clippy::unused_async, reason = "axum handlers are async")]
    async fn ready_handler(State(state): State<HealthRegistryState>) -> impl IntoResponse {
        state.get_ready_response()
    }

    #[expect(clippy::unused_async, reason = "axum handlers are async")]
    async fn live_handler(State(state): State<HealthRegistryState>) -> impl IntoResponse {
        state.get_live_response()
    }
}

impl APIHandler for HealthAPIHandler {
    type State = HealthRegistryState;

    fn generate_initial_state(&self) -> Self::State {
        self.state.clone()
    }

    fn generate_routes(&self) -> Router<Self::State> {
        Router::new()
            .route("/ready", get(Self::ready_handler))
            .route("/live", get(Self::live_handler))
    }
}
