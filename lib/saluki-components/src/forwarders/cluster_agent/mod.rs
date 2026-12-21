//! Cluster Agent forwarder.

use async_trait::async_trait;
use http::{
    header::AUTHORIZATION,
    uri::{Authority, PathAndQuery, Scheme},
    HeaderName, HeaderValue, Request, Uri,
};
use saluki_common::buf::FrozenChunkedBytesBuffer;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder, UsageExpr};
use saluki_core::{
    components::{forwarders::*, BuildContext},
    data_model::payload::PayloadType,
    observability::ComponentMetricsExt as _,
};
use saluki_error::{generic_error, GenericError};
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::select;
use tracing::debug;

use crate::common::datadog::{
    config::ForwarderConfiguration,
    endpoints::{endpoint_base_path, EndpointResolution, ResolvedEndpoint, SingleDestination},
    io::{EndpointRequestMapper, EndpointRequestMapperFactory, LiveForwarderConfiguration, TransactionForwarder},
    telemetry::ComponentTelemetry,
    transaction::{Metadata, Transaction, TransactionBody},
    DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
};

const CLUSTER_AGENT_SERIES_PATH: &str = "/series";

static DD_API_KEY_HEADER: HeaderName = HeaderName::from_static("dd-api-key");

/// Cluster Agent forwarder configuration.
///
/// This forwarder sends encoded metric series payloads to the Cluster Agent `/series` endpoint using bearer-token
/// authorization. It intentionally does not use Datadog intake endpoint configuration or `DD-Api-Key` auth.
pub struct ClusterAgentForwarderConfiguration {
    forwarder_config: ForwarderConfiguration,
    auth_header_value: HeaderValue,
}

impl ClusterAgentForwarderConfiguration {
    /// Creates a new `ClusterAgentForwarderConfiguration` that sends to the given Cluster Agent endpoint with a bearer
    /// token, using the remaining settings of `forwarder`.
    ///
    /// The Cluster Agent is the only destination this forwarder sends to: the endpoints of `forwarder`, the alternate
    /// metrics intakes, and dual shipping do not apply to it, it accepts only V2 series payloads, and it is not told
    /// to allow arbitrary tag values. Because the destination is part of construction, no later step can overwrite it.
    ///
    /// # Errors
    ///
    /// Returns an error if the bearer token cannot be represented in an HTTP header.
    pub fn new(
        forwarder: ForwarderConfiguration, endpoint_url: String, auth_token: String,
    ) -> Result<Self, GenericError> {
        let auth_header_value = bearer_auth_header_value(&auth_token)?;
        let destination = SingleDestination {
            url: endpoint_url,
            api_key: auth_token,
            accepts_v3_series: false,
            resolution: EndpointResolution::Datadog,
        };
        let mut forwarder_config = forwarder.for_single_destination(&destination);
        forwarder_config.allow_arbitrary_tags = false;

        Ok(Self {
            forwarder_config,
            auth_header_value,
        })
    }
}

#[async_trait]
impl ForwarderBuilder for ClusterAgentForwarderConfiguration {
    fn input_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Forwarder + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
        let endpoint_request_mapper_factory = cluster_agent_request_mapper_factory(self.auth_header_value.clone());
        let forwarder = TransactionForwarder::from_config_with_endpoint_request_mapper(
            context.component_context().clone(),
            self.forwarder_config.clone(),
            // Nothing about this forwarder changes at runtime: the bearer token is not a configured API key, so
            // nothing refreshes it, and a rejected token is not worth retrying on the chance that the Agent
            // re-resolves a secret.
            LiveForwarderConfiguration::default(),
            get_cluster_agent_endpoint_name,
            telemetry.clone(),
            metrics_builder,
            endpoint_request_mapper_factory,
        )?;

        Ok(Box::new(ClusterAgentForwarder { forwarder }))
    }
}

impl MemoryBounds for ClusterAgentForwarderConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<ClusterAgentForwarder>("component struct")
            .with_array::<Transaction<FrozenChunkedBytesBuffer>>("requests channel", 8);

        builder.firm().with_expr(UsageExpr::sum(
            "in-flight requests",
            UsageExpr::config(
                "forwarder_retry_queue_payloads_max_size",
                self.forwarder_config.retry.queue_max_size_bytes as usize,
            ),
            UsageExpr::product(
                "high priority queue",
                UsageExpr::config(
                    "forwarder_high_prio_buffer_size",
                    self.forwarder_config.endpoint_buffer_size,
                ),
                UsageExpr::constant("maximum compressed payload size", DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT),
            ),
        ));
    }
}

/// Cluster Agent forwarder.
pub struct ClusterAgentForwarder {
    forwarder: TransactionForwarder<FrozenChunkedBytesBuffer>,
}

#[async_trait]
impl Forwarder for ClusterAgentForwarder {
    async fn run(mut self: Box<Self>, mut context: ForwarderContext) -> Result<(), GenericError> {
        let Self { forwarder } = *self;

        let mut health = context.take_health_handle();
        // This call spawns supervised children of this component. When this run-future returns, the children stop, and
        // their drain has a time limit.
        let forwarder = forwarder.spawn();

        health.mark_ready();
        debug!("Cluster Agent forwarder started.");

        loop {
            select! {
                _ = health.live() => continue,
                maybe_payload = context.payloads().next() => match maybe_payload {
                    Some(payload) => if let Some(http_payload) = payload.try_into_http_payload() {
                        let (payload_meta, request) = http_payload.into_parts();
                        let transaction_meta = Metadata::from_event_and_data_point_count(
                            payload_meta.event_count(),
                            payload_meta.data_point_count(),
                        );
                        let transaction = Transaction::from_original(transaction_meta, request);

                        forwarder.send_transaction(transaction).await?;
                    }
                    None => break,
                },
            }
        }

        // Starts the drain. This component does not finish until the drain is done. The shutdown timeout of the
        // component bounds this wait.
        forwarder.shutdown();

        debug!("Cluster Agent forwarder stopped.");

        Ok(())
    }
}

fn bearer_auth_header_value(auth_token: &str) -> Result<HeaderValue, GenericError> {
    let raw_value = format!("Bearer {auth_token}");
    HeaderValue::from_str(&raw_value)
        .map_err(|_| generic_error!("cluster_agent.auth_token contains characters that are invalid in HTTP headers."))
}

fn cluster_agent_request_mapper_factory<B>(auth_header_value: HeaderValue) -> EndpointRequestMapperFactory<B>
where
    B: 'static,
{
    std::sync::Arc::new(move |endpoint| cluster_agent_request_mapper(endpoint, auth_header_value.clone()))
}

fn cluster_agent_request_mapper<B>(
    endpoint: ResolvedEndpoint, auth_header_value: HeaderValue,
) -> EndpointRequestMapper<B> {
    let new_uri_authority = Authority::try_from(endpoint.endpoint().authority())
        .expect("should not fail to construct new endpoint authority");
    let new_uri_scheme =
        Scheme::try_from(endpoint.endpoint().scheme()).expect("should not fail to construct new endpoint scheme");
    // Append the series path to the base path of the endpoint, as the Datadog Agent does.
    let new_uri_path_and_query = PathAndQuery::try_from(format!(
        "{}{}",
        endpoint_base_path(endpoint.endpoint()),
        CLUSTER_AGENT_SERIES_PATH
    ))
    .expect("should not fail to construct Cluster Agent path");

    std::sync::Arc::new(move |mut request: Request<TransactionBody<B>>| {
        let new_uri = Uri::builder()
            .scheme(new_uri_scheme.clone())
            .authority(new_uri_authority.clone())
            .path_and_query(new_uri_path_and_query.clone())
            .build()
            .expect("should not fail to construct Cluster Agent URI");
        *request.uri_mut() = new_uri;
        request.headers_mut().remove(&DD_API_KEY_HEADER);
        request.headers_mut().insert(AUTHORIZATION, auth_header_value.clone());

        request
    })
}

fn get_cluster_agent_endpoint_name(_uri: &Uri) -> Option<MetaString> {
    Some(MetaString::from_static("cluster_agent_series"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use http::Method;

    use super::*;
    use crate::common::datadog::{
        config::OpwMetricsSettings,
        endpoints::{EndpointConfiguration, EndpointRoute},
        protocol::V3SeriesMode,
        test_util::forwarder_configuration,
    };

    #[test]
    fn request_mapper_preserves_cluster_agent_series_identity_and_sets_bearer_auth() {
        let auth_header_value = bearer_auth_header_value("secret-token").expect("auth header should be valid");
        let endpoint = ResolvedEndpoint::from_raw_endpoint("https://cluster-agent.example.com:5005", "secret-token")
            .expect("endpoint should resolve");
        let mapper = cluster_agent_request_mapper::<()>(endpoint, auth_header_value);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v2/series")
            .header("dd-api-key", "primary-api-key")
            .body(TransactionBody::<()>::Rehydrated(None))
            .expect("request should build");

        let input_endpoint_name = get_cluster_agent_endpoint_name(request.uri());
        let request = mapper(request);
        let mapped_endpoint_name = get_cluster_agent_endpoint_name(request.uri());

        assert_eq!(input_endpoint_name.as_deref(), Some("cluster_agent_series"));
        assert_eq!(mapped_endpoint_name.as_deref(), Some("cluster_agent_series"));
        assert_eq!(
            request.uri().to_string(),
            "https://cluster-agent.example.com:5005/series"
        );
        assert_eq!(request.headers().get(AUTHORIZATION).unwrap(), "Bearer secret-token");
        assert!(request.headers().get("dd-api-key").is_none());
    }

    #[test]
    fn request_mapper_keeps_cluster_agent_base_path() {
        // A base path on `cluster_agent.url` is kept, as the Datadog Agent does. A trailing slash gives a single `/`.
        let cases = [
            (
                "https://cluster-agent.example.com:5005/",
                "https://cluster-agent.example.com:5005/series",
            ),
            (
                "https://cluster-agent.example.com:5005/prefix",
                "https://cluster-agent.example.com:5005/prefix/series",
            ),
            (
                "https://cluster-agent.example.com:5005/prefix/",
                "https://cluster-agent.example.com:5005/prefix/series",
            ),
        ];

        for (raw_endpoint, expected_uri) in cases {
            let auth_header_value = bearer_auth_header_value("secret-token").expect("auth header should be valid");
            let endpoint =
                ResolvedEndpoint::from_raw_endpoint(raw_endpoint, "secret-token").expect("endpoint should resolve");
            let mapper = cluster_agent_request_mapper::<()>(endpoint, auth_header_value);
            let request = Request::builder()
                .method(Method::POST)
                .uri("/api/v2/series")
                .body(TransactionBody::<()>::Rehydrated(None))
                .expect("request should build");

            let request = mapper(request);
            assert_eq!(request.uri().to_string(), expected_uri, "{raw_endpoint}");
        }
    }

    #[test]
    fn bearer_auth_header_rejects_invalid_token() {
        assert!(bearer_auth_header_value("bad\ntoken").is_err());
    }

    #[tokio::test]
    async fn configuration_uses_only_cluster_agent_endpoint() {
        // Every configured Datadog intake setting here conflicts with the Cluster Agent destination:
        // a different API key and primary endpoint, an additional endpoint, an alternate metrics intake,
        // V3 series routing, and arbitrary tags. None of them may reach the built forwarder.
        let mut forwarder = forwarder_configuration();
        forwarder.endpoint = EndpointConfiguration::new(
            "primary-api-key".to_string(),
            "https://app.datadoghq.com".to_string(),
            HashMap::from([(
                "https://additional.example.com".to_string(),
                vec!["additional-api-key".to_string()],
            )]),
        );
        forwarder.opw_metrics.observability_pipelines_worker = OpwMetricsSettings {
            enabled: true,
            url: "https://opw.example.com".to_string(),
            use_v3_series: true,
        };
        forwarder.use_v3_api.series.enabled = V3SeriesMode::Enabled;
        forwarder.use_v3_api.series.endpoints =
            HashMap::from([("https://app.datadoghq.com".to_string(), V3SeriesMode::Enabled)]);
        forwarder.allow_arbitrary_tags = true;

        let config = ClusterAgentForwarderConfiguration::new(
            forwarder,
            "https://cluster-agent.example.com".to_string(),
            "secret-token".to_string(),
        )
        .expect("Cluster Agent forwarder configuration should parse");
        let endpoints = config
            .forwarder_config
            .build_routable_endpoints()
            .expect("endpoint should resolve");

        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].route(), EndpointRoute::Primary);
        assert_eq!(
            endpoints[0].endpoint().endpoint().as_str(),
            "https://cluster-agent.example.com/"
        );
        assert_eq!(&*endpoints[0].endpoint().api_key(), "secret-token");
        assert_eq!(
            V3SeriesMode::Disabled,
            config.forwarder_config.use_v3_api.series.enabled
        );
        assert!(config.forwarder_config.use_v3_api.series.endpoints.is_empty());
        assert_eq!(None, config.forwarder_config.opw_metrics_v3_series_override());
        assert!(!config.forwarder_config.allow_arbitrary_tags);
    }
}
