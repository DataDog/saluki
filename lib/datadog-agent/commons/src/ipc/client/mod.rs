//! Helpers for interacting with the Datadog Agent.

use std::time::Duration;

use backon::{Backoff, BackoffBuilder as _, ExponentialBuilder, Retryable as _};
use datadog_protos::agent::v1::{
    RefreshRemoteAgentRequest, RegisterRemoteAgentRequest, RegisterRemoteAgentResponse, ReportRemoteAgentEventRequest,
    ReportRemoteAgentEventResponse,
};
use datadog_protos::agent::{
    AgentClient, AgentSecureClient, AutodiscoveryStreamResponse, ConfigEvent, ConfigStreamRequest, EntityId,
    FetchEntityRequest, HostTagReply, HostTagRequest, HostnameRequest, RemoteAgentClient as RemoteAgentServiceClient,
    StreamTagsRequest, StreamTagsResponse, TagCardinality, WorkloadmetaEventType, WorkloadmetaFilter, WorkloadmetaKind,
    WorkloadmetaSource, WorkloadmetaStreamRequest, WorkloadmetaStreamResponse,
};
use datadog_protos::remote_config::{ClientGetConfigsRequest, ClientGetConfigsResponse};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::net::client::http::HttpsCapableConnectorBuilder;
use saluki_metadata::AppDetails;
use tonic::{
    service::interceptor::InterceptedService,
    transport::{Channel, Endpoint},
    Code, Request, Response, Status,
};
use tracing::warn;

use crate::ipc::{config::RemoteAgentClientConfiguration, session::SessionId, tls::build_ipc_client_ipc_tls_config};

mod agent_version;
pub use self::agent_version::{fetch_agent_version, RunningAgentVersion};

mod bearer_auth;
use self::bearer_auth::BearerAuthInterceptor;

mod streaming;
pub use self::streaming::StreamingResponse;

// The Core Agent can start its IPC server just after this process starts, so the first retries come quickly. The
// retries wait at least 20 seconds in total, so a slow Core Agent has time to start.
fn connect_retry_backoff() -> impl Backoff {
    ExponentialBuilder::new()
        .with_min_delay(Duration::from_millis(100))
        .with_max_delay(Duration::from_secs(2))
        .with_max_times(14)
        .build()
        // The backoff multiplies delays as `f32`, which puts a few stray nanoseconds in the retry log.
        .map(|delay| Duration::from_millis((delay.as_secs_f64() * 1000.0).round() as u64))
}

/// Formats an application name for the Agent's configuration-update stream and Remote Configuration requests.
///
/// Converts the full name to lowercase and replaces spaces and underscores with hyphens.
pub fn client_name(app_details: &AppDetails) -> String {
    app_details
        .full_name()
        .replace(" ", "-")
        .replace("_", "-")
        .to_lowercase()
}

/// A client for interacting with the Datadog Agent's internal gRPC-based API.
#[derive(Clone)]
pub struct RemoteAgentClient {
    client: AgentClient<InterceptedService<Channel, BearerAuthInterceptor>>,
    secure_client: AgentSecureClient<InterceptedService<Channel, BearerAuthInterceptor>>,
    remote_agent_client: RemoteAgentServiceClient<InterceptedService<Channel, BearerAuthInterceptor>>,
}

impl RemoteAgentClient {
    /// Connects to the Core Agent's gRPC IPC endpoint using the given client configuration.
    ///
    /// # Errors
    ///
    /// If the connection can't be established, the authentication token or IPC certificate can't be read, or the
    /// initial health-check RPC fails, an error will be returned. Each of these is retried first.
    pub async fn connect(config: &RemoteAgentClientConfiguration) -> Result<Self, GenericError> {
        // TODO: We need to write a Tower middleware service that allows applying a backoff between failed calls,
        // specifically so that we can throttle reconnection attempts.
        //
        // When the remote Agent endpoint is not available -- Agent isn't running, etc -- the gRPC client will
        // essentially freewheel, trying to reconnect as quickly as possible, which spams the logs, wastes resources, so
        // on and so forth. We would want to essentially apply a backoff like any other client would for the RPC calls
        // themselves, but use it with the _connector_ instead.
        //
        // We could potentially just use a retry middleware, but Tonic does have its own reconnection logic, so we'd
        // have to test it out to make sure it behaves sensibly.
        let service_builder = || async {
            let auth_interceptor = BearerAuthInterceptor::from_file(config.auth.auth_token_file_path()).await?;
            let ipc_cert_file_path = config.auth.ipc_cert_file_path();
            let client_tls_config = build_ipc_client_ipc_tls_config(ipc_cert_file_path).await?;
            let connector_builder = HttpsCapableConnectorBuilder::default();
            #[cfg(target_os = "linux")]
            let connector_builder = if let Some(addr) = config.vsock_addr() {
                connector_builder.with_vsock_addr(addr)
            } else {
                connector_builder
            };
            let https_connector = connector_builder.build(client_tls_config)?;
            let endpoint = config.endpoint();
            let channel = Endpoint::from(endpoint.clone())
                .connect_timeout(Duration::from_secs(2))
                .connect_with_connector(https_connector)
                .await
                .with_error_context(|| format!("Failed to connect to Datadog Agent API at '{}'.", endpoint))?;

            let service = InterceptedService::new(channel, auth_interceptor);

            // Health check inside the retried region. A transient partition can let the TCP connect succeed but break
            // this first RPC stream, so retrying here keeps a boot-time blip from failing client construction.
            let mut secure_client =
                AgentSecureClient::new(service.clone()).max_decoding_message_size(config.grpc_max_message_size);
            try_query_agent_api(&mut secure_client).await?;

            Ok::<_, GenericError>(service)
        };

        let service = service_builder
            .retry(connect_retry_backoff())
            .notify(|e, delay| {
                warn!(error = %e, "Failed to create Datadog Agent API client. Retrying in {:?}...", delay);
            })
            .await
            .error_context("Failed to create Datadog Agent API client.")?;

        let client = AgentClient::new(service.clone()).max_decoding_message_size(config.grpc_max_message_size);
        let secure_client =
            AgentSecureClient::new(service.clone()).max_decoding_message_size(config.grpc_max_message_size);
        let remote_agent_client =
            RemoteAgentServiceClient::new(service).max_decoding_message_size(config.grpc_max_message_size);

        Ok(Self {
            client,
            secure_client,
            remote_agent_client,
        })
    }

    /// Gets the detected hostname from the Agent.
    ///
    /// # Errors
    ///
    /// If there is an error querying the Agent API, an error will be returned.
    pub async fn get_hostname(&mut self) -> Result<String, GenericError> {
        let response = self
            .client
            .get_hostname(HostnameRequest {})
            .await
            .map(|r| r.into_inner())?;

        Ok(response.hostname)
    }

    /// Gets a stream of tagger entities at the given cardinality, optionally limited to a set of entity ID prefixes.
    ///
    /// When `prefixes` is given, the server only sends events for entities whose ID carries one of those prefixes,
    /// which avoids paying the serialization and bandwidth cost of entities that the caller has no use for. Passing
    /// `None` applies no filtering, and the server sends events for every prefix it knows about.
    ///
    /// If there is an error with the initial request, or an error occurs while streaming, the next message in the
    /// stream will be `Some(Err(status))`, where the status indicates the underlying error.
    pub fn get_tagger_stream(
        &mut self, cardinality: TagCardinality, prefixes: Option<Vec<String>>,
    ) -> StreamingResponse<StreamTagsResponse> {
        let mut client = self.secure_client.clone();
        StreamingResponse::from_response_future(async move {
            client
                .tagger_stream_entities(StreamTagsRequest {
                    cardinality: cardinality.into(),
                    prefixes: prefixes.unwrap_or_default(),
                    ..Default::default()
                })
                .await
        })
    }

    /// Gets a stream of all workloadmeta entities.
    ///
    /// If there is an error with the initial request, or an error occurs while streaming, the next message in the
    /// stream will be `Some(Err(status))`, where the status indicates the underlying error.
    pub fn get_workloadmeta_stream(&mut self) -> StreamingResponse<WorkloadmetaStreamResponse> {
        let mut client = self.secure_client.clone();
        StreamingResponse::from_response_future(async move {
            client
                .workloadmeta_stream_entities(WorkloadmetaStreamRequest {
                    filter: Some(WorkloadmetaFilter {
                        kinds: vec![
                            WorkloadmetaKind::Container.into(),
                            WorkloadmetaKind::KubernetesPod.into(),
                            WorkloadmetaKind::EcsTask.into(),
                        ],
                        source: WorkloadmetaSource::All.into(),
                        event_type: WorkloadmetaEventType::EventTypeAll.into(),
                    }),
                })
                .await
        })
    }

    /// Registers a Remote Agent with the Agent.
    ///
    /// `pid` is the OS process ID. `process_instance_id` identifies the process lifetime across RAR sessions, so a
    /// restarted process must send a new ID even if it has the same PID.
    ///
    /// # Errors
    ///
    /// If there is an error sending the request to the Agent API, an error will be returned.
    pub async fn register_remote_agent(
        &mut self, pid: u32, process_instance_id: &str, display_name: &str, flavor: &str, api_endpoint: &str,
        services: Vec<String>,
    ) -> Result<Response<RegisterRemoteAgentResponse>, GenericError> {
        let mut client = self.remote_agent_client.clone();
        let response = client
            .register_remote_agent(RegisterRemoteAgentRequest {
                pid: pid.to_string(),
                process_instance_id: process_instance_id.to_string(),
                flavor: flavor.to_string(),
                display_name: display_name.to_string(),
                api_endpoint_uri: api_endpoint.to_string(),
                services,
            })
            .await?;
        Ok(response)
    }

    /// Refreshes the given remote agent session with the Agent.
    ///
    /// # Errors
    ///
    /// If there is an error sending the request to the Agent API, an error will be returned.
    pub async fn refresh_remote_agent(&mut self, session_id: &SessionId) -> Result<Response<()>, GenericError> {
        let mut client = self.remote_agent_client.clone();
        let response = client
            .refresh_remote_agent(RefreshRemoteAgentRequest {
                session_id: session_id.to_string(),
            })
            .await?
            .map(|_| ());
        Ok(response)
    }

    /// Reports one or more operational events for a remote agent session to the Agent.
    ///
    /// # Errors
    ///
    /// If there is an error sending the request to the Agent API, an error will be returned.
    pub async fn report_remote_agent_event(
        &mut self, request: ReportRemoteAgentEventRequest,
    ) -> Result<Response<ReportRemoteAgentEventResponse>, GenericError> {
        let mut client = self.remote_agent_client.clone();
        let response = client.report_remote_agent_event(request).await?;
        Ok(response)
    }

    /// Gets the host tags from the Agent.
    ///
    /// # Errors
    ///
    /// If there is an error querying the Agent API, an error will be returned.
    pub async fn get_host_tags(&self) -> Result<Response<HostTagReply>, GenericError> {
        let mut client = self.secure_client.clone();
        let response = client.get_host_tags(HostTagRequest {}).await?;
        Ok(response)
    }

    /// Polls the Agent for the Remote Configuration assigned to a client.
    ///
    /// # Errors
    ///
    /// Returns the gRPC status unchanged, so that callers can distinguish `Unimplemented`, which the Agent returns when
    /// Remote Configuration is disabled, from other failures.
    pub async fn client_get_configs(
        &self, request: ClientGetConfigsRequest,
    ) -> Result<ClientGetConfigsResponse, Status> {
        let mut client = self.secure_client.clone();
        let response = client.client_get_configs(request).await?;
        Ok(response.into_inner())
    }

    /// Gets a stream of autodiscovery config updates.
    ///
    /// If there is an error with the initial request, or an error occurs while streaming, the next message in the
    /// stream will be `Some(Err(status))`, where the status indicates the underlying error.
    pub fn get_autodiscovery_stream(&mut self) -> StreamingResponse<AutodiscoveryStreamResponse> {
        let mut client = self.secure_client.clone();
        StreamingResponse::from_response_future(async move { client.autodiscovery_stream_config(()).await })
    }

    /// Gets a stream of config events.
    ///
    /// If there is an error with the initial request, or an error occurs while streaming, the next message in the
    /// stream will be `Some(Err(status))`, where the status indicates the underlying error.
    pub fn stream_config_events(&mut self, session_id: &SessionId) -> StreamingResponse<ConfigEvent> {
        let mut client = self.secure_client.clone();
        let mut request = Request::new(ConfigStreamRequest {
            name: client_name(saluki_metadata::get_app_details()),
        });

        request
            .metadata_mut()
            .insert("session_id", session_id.to_grpc_header_value());

        StreamingResponse::from_response_future(async move { client.stream_config_events(request).await })
    }
}

async fn try_query_agent_api(
    client: &mut AgentSecureClient<InterceptedService<Channel, BearerAuthInterceptor>>,
) -> Result<(), GenericError> {
    let noop_fetch_request = FetchEntityRequest {
        id: Some(EntityId {
            prefix: "container_id".to_string(),
            uid: "nonexistent".to_string(),
        }),
        cardinality: TagCardinality::High.into(),
    };
    match client.tagger_fetch_entity(noop_fetch_request).await {
        Ok(_) => Ok(()),
        Err(e) => match e.code() {
            Code::Unauthenticated => Err(generic_error!(
                "Failed to authenticate to Datadog Agent API. Check that the configured authentication token is correct."
            )),
            _ => Err(e.into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use saluki_metadata::{AppDetails, Version};

    use super::{client_name, connect_retry_backoff};

    #[test]
    fn client_name_is_the_lowercased_hyphenated_full_name() {
        let details = AppDetails::new("Agent Data_Plane", "data-plane", "adp", Version::new("1.0.0", 1, 0, 0));
        assert_eq!(client_name(&details), "agent-data-plane");
    }

    #[test]
    fn connect_retry_delays_double_from_100ms_up_to_2s() {
        let mut expected = [100, 200, 400, 800, 1600].map(Duration::from_millis).to_vec();
        expected.extend([Duration::from_secs(2); 9]);
        assert_eq!(connect_retry_backoff().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn connect_retry_delays_wait_at_least_20s_in_total() {
        let delays = connect_retry_backoff().collect::<Vec<_>>();
        let total = delays.iter().sum::<Duration>();
        let last = *delays.last().expect("should have at least one retry");

        assert!(total >= Duration::from_secs(20), "total retry delay is {total:?}");
        assert!(
            total - last < Duration::from_secs(20),
            "one retry fewer still waits {:?}",
            total - last
        );
    }
}
