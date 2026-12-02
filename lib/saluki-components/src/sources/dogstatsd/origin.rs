use std::sync::Arc;

use saluki_core::data_model::{
    origin::{OriginTagCardinality, OriginTagsResolver, RawOrigin},
    tags::SharedTagSet,
};
use saluki_env::{
    workload::{origin::ResolvedOrigin, EntityId},
    WorkloadProvider,
};
use saluki_io::deser::codec::dogstatsd::{EventPacket, MetricPacket, ServiceCheckPacket};
use tracing::trace;

use super::{replay::CapturedTaggerHandle, tags::WellKnownTags};

const REPLAY_PROCESS_ID_MARKER: u32 = 1u32 << 31;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ProcessOrigin {
    Pinned(Option<EntityId>),
    Unpinned(u32),
    Replay(u32),
}

impl ProcessOrigin {
    pub(super) fn container_entity_id(&self) -> Option<&EntityId> {
        match self {
            Self::Pinned(entity_id) => entity_id.as_ref(),
            Self::Unpinned(_) | Self::Replay(_) => None,
        }
    }
}

pub(super) fn mark_replay_process_id(process_id: u32) -> u32 {
    process_id | REPLAY_PROCESS_ID_MARKER
}

fn captured_process_id_from_replay(process_id: u32) -> Option<u32> {
    if process_id & REPLAY_PROCESS_ID_MARKER != 0 {
        Some(process_id & !REPLAY_PROCESS_ID_MARKER)
    } else {
        None
    }
}

/// Origin enrichment configuration.
///
/// Origin enrichment controls the when and how of enriching metrics ingested via DogStatsD based on various sources of
/// "origin" information, such as specific metric tags or UDS socket credentials. Enrichment involves adding additional
/// metric tags that describe the origin of the metric, such as the Kubernetes pod or container.
#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct OriginEnrichmentConfiguration {
    /// Whether or not to enable UDS origin detection: the container of the process that sent a UDS packet, found from
    /// the socket credentials, is an origin.
    pub origin_detection_uds: bool,

    /// Whether or not a client-provided entity ID should take precedence over automatically detected origin metadata.
    ///
    /// When a client-provided entity ID is specified, and an origin process ID has automatically been detected, setting
    /// this to `true` will cause the origin process ID to be ignored. This only applies when
    /// `origin_detection_unified` is `false`.
    pub entity_id_precedence: bool,

    /// The cardinality of tags to enrich metrics with, when the payload doesn't specify one itself.
    pub tag_cardinality: OriginTagCardinality,

    /// Whether or not to use the unified origin detection behavior.
    ///
    /// When set to `true`, all detected entity IDs -- UDS Origin Detection, `dd.internal.entity_id`, container ID from
    /// DogStatsD payload -- will be used for querying tags to enrich with. When set to `false`, the original precedence
    /// behavior will be used, which enriches with the entity ID detected via Origin Detection first, and then
    /// potentially again with either the client-provided entity ID (`dd.internal.entity_id`) or the container ID from
    /// the DogStatsD payload, with the client-provided entity ID taking precedence. An entity ID detected via Origin
    /// Detection is only used when no client-provided entity ID was present, or when `entity_id_precedence` is
    /// `false`.
    pub origin_detection_unified: bool,

    /// Whether or not to opt out of origin detection for DogStatsD metrics.
    ///
    /// When set to `true`, and the metric explicitly denotes a cardinality of `"none"`, origin enrichment will be
    /// skipped. This is only applicable to DogStatsD metrics when unified origin detection behavior isn't enabled.
    pub origin_detection_optout: bool,

    /// Whether or not to parse client-provided origin fields from DogStatsD payloads.
    ///
    /// When enabled, the `c:` (Local Data), `e:` (External Data), and `card:` (Cardinality) protocol fields are
    /// parsed and used for origin enrichment.
    pub origin_detection_client: bool,
}

#[cfg(test)]
impl OriginEnrichmentConfiguration {
    /// Creates a fixture configuration with UDS origin detection disabled, for tests that exercise enrichment behavior
    /// rather than configuration.
    pub(super) fn for_test() -> Self {
        Self {
            origin_detection_uds: false,
            entity_id_precedence: false,
            tag_cardinality: OriginTagCardinality::Low,
            origin_detection_unified: false,
            origin_detection_optout: true,
            origin_detection_client: false,
        }
    }
}

#[derive(Clone)]
pub(super) struct DogStatsDOriginTagResolver {
    config: OriginEnrichmentConfiguration,
    workload_provider: Arc<dyn WorkloadProvider + Send + Sync>,
    captured_tagger: CapturedTaggerHandle,
}

impl DogStatsDOriginTagResolver {
    pub fn new(
        config: OriginEnrichmentConfiguration, workload_provider: Arc<dyn WorkloadProvider + Send + Sync>,
        captured_tagger: CapturedTaggerHandle,
    ) -> Self {
        Self {
            config,
            workload_provider,
            captured_tagger,
        }
    }

    fn collect_origin_tags_with_process_entity(
        &self, origin: &ResolvedOrigin, process_entity_id: Option<&EntityId>,
    ) -> SharedTagSet {
        let mut collected_tags = SharedTagSet::default();

        // Examine the various possible entity ID values, and based on their state, use one or more of them to grab any
        // enriched tags attached to the entities. We evalulate a number of possible entity IDs:
        //
        // - sender entity (resolved from UDS socket credentials when the packet is received)
        // - Local Data-based container ID (extracted from special "container ID" extension in DogStatsD protocol; also known as Local Data)
        // - Local Data-based pod UID (extracted from `dd.internal.entity_id` tag)
        // - External Data-based container ID (derived from pod UID and container name in External Data)
        // - External Data-based pod UID (raw pod UID from External Data)
        //
        // A traffic capture records the sender's process ID even with UDS origin detection disabled, so the process
        // entity is used only when UDS origin detection is enabled.
        let maybe_process_entity_id = process_entity_id.filter(|_| self.config.origin_detection_uds);
        let maybe_local_container_id = origin.local_data();
        let maybe_local_pod_uid = origin.pod_uid();
        let maybe_external_container_id = origin.resolved_external_data().map(|red| red.container_entity_id());
        let maybe_external_pod_uid = origin.resolved_external_data().map(|red| red.pod_entity_id());

        let tag_cardinality = origin.cardinality().unwrap_or(self.config.tag_cardinality);

        if !self.config.origin_detection_unified {
            if self.config.origin_detection_optout && tag_cardinality == OriginTagCardinality::None {
                trace!("Skipping origin enrichment for DogStatsD metric with cardinality 'none'.");
                return collected_tags;
            }

            // If we discovered an entity ID from socket credentials, and no client-provided entity ID was provided (or
            // it was, but entity ID precedence is disabled), then try to get tags for the detected entity ID.
            if let Some(entity_id) = maybe_process_entity_id {
                if maybe_local_pod_uid.is_none() || !self.config.entity_id_precedence {
                    if let Some(tags) = self.workload_provider.get_tags_for_entity(entity_id, tag_cardinality) {
                        collected_tags.extend_from_shared(&tags);
                    } else {
                        trace!(
                            ?entity_id,
                            cardinality = tag_cardinality.as_str(),
                            "No tags found for entity."
                        );
                    }
                }
            }

            // If we have a client-provided entity ID, try to get tags for the entity based on those. A client-provided
            // entity ID takes precedence over the container ID.
            let maybe_entity_id = maybe_local_pod_uid.or(maybe_local_container_id);
            if let Some(entity_id) = maybe_entity_id {
                if let Some(tags) = self.workload_provider.get_tags_for_entity(entity_id, tag_cardinality) {
                    collected_tags.extend_from_shared(&tags);
                } else {
                    trace!(
                        ?entity_id,
                        cardinality = tag_cardinality.as_str(),
                        "No tags found for entity."
                    );
                }
            }
        } else {
            if tag_cardinality == OriginTagCardinality::None {
                trace!("Skipping origin enrichment for metric with cardinality 'none'.");
                return collected_tags;
            }

            // Evaluate all available entity IDs in order of priority: Local Data-based container ID, sender entity,
            // External Data-based container ID, Local Data-based pod UID, and External Data-based pod UID.
            //
            // As soon as the first set of tags for an entity ID is found, we skip the remaining entity IDs.
            let maybe_entity_ids = &[
                maybe_local_container_id,
                maybe_process_entity_id,
                maybe_external_container_id,
                maybe_local_pod_uid,
                maybe_external_pod_uid,
            ];
            for entity_id in maybe_entity_ids.iter().flatten() {
                if let Some(tags) = self.workload_provider.get_tags_for_entity(entity_id, tag_cardinality) {
                    if !tags.is_empty() {
                        collected_tags.extend_from_shared(&tags);
                        break;
                    }
                } else {
                    trace!(
                        ?entity_id,
                        cardinality = tag_cardinality.as_str(),
                        "No tags found for entity."
                    );
                }
            }
        }

        collected_tags
    }

    fn collect_origin_tags(&self, origin: &ResolvedOrigin) -> SharedTagSet {
        self.collect_origin_tags_with_process_entity(origin, origin.process_id())
    }

    pub(super) fn resolve_origin_tags_with_process_origin(
        &self, mut origin: RawOrigin<'_>, process_origin: Option<&ProcessOrigin>,
    ) -> SharedTagSet {
        match process_origin {
            Some(ProcessOrigin::Replay(process_id)) => {
                origin.set_process_id(mark_replay_process_id(*process_id));
                self.resolve_origin_tags(origin)
            }
            Some(ProcessOrigin::Unpinned(process_id)) => {
                origin.set_process_id(*process_id);
                self.resolve_origin_tags(origin)
            }
            Some(ProcessOrigin::Pinned(process_entity_id)) => {
                let resolved_origin = self
                    .workload_provider
                    .get_resolved_origin(origin.clone())
                    .unwrap_or_else(|| ResolvedOrigin::from_parts(origin.cardinality(), None, None, None, None));
                self.collect_origin_tags_with_process_entity(&resolved_origin, process_entity_id.as_ref())
            }
            None => self.resolve_origin_tags(origin),
        }
    }
}

impl OriginTagsResolver for DogStatsDOriginTagResolver {
    fn resolve_origin_tags(&self, origin: RawOrigin<'_>) -> SharedTagSet {
        // Replay traffic is tagged by setting the marker bit on the origin process ID. It bypasses the live enrichment
        // pipeline entirely: the captured `TaggerState` already contains fully-resolved tags per entity, so the
        // resolver's entity-ID-walking logic has nothing to add.
        if let Some(captured_process_id) = origin.process_id().and_then(captured_process_id_from_replay) {
            if let Some(store) = self.captured_tagger.current() {
                let cardinality = origin.cardinality().unwrap_or(self.config.tag_cardinality);
                return store
                    .lookup(captured_process_id as i32, cardinality)
                    .unwrap_or_default();
            }
            trace!(?origin, "Replay-flagged origin but no captured tagger available.");
            return SharedTagSet::default();
        }

        match self.workload_provider.get_resolved_origin(origin.clone()) {
            Some(resolved_origin) => self.collect_origin_tags(&resolved_origin),
            None => {
                trace!(?origin, "No resolved origin found for origin.");
                SharedTagSet::default()
            }
        }
    }
}

/// Builds an `RawOrigin` object from the given metric packet.
pub fn origin_from_metric_packet<'packet, 'tags>(
    packet: &'tags MetricPacket<'packet>, well_known_tags: &'tags WellKnownTags<'tags>,
) -> RawOrigin<'tags>
where
    'packet: 'tags,
{
    let cardinality = packet.cardinality.or(well_known_tags.cardinality);

    let mut origin = RawOrigin::default();
    origin.set_pod_uid(well_known_tags.pod_uid);
    origin.set_local_data(packet.local_data);
    origin.set_external_data(packet.external_data);
    origin.set_cardinality(cardinality);
    origin
}

/// Builds an `RawOrigin` object from the given event packet.
pub fn origin_from_event_packet<'packet, 'tags>(
    packet: &'tags EventPacket<'packet>, well_known_tags: &'tags WellKnownTags<'tags>,
) -> RawOrigin<'tags>
where
    'packet: 'tags,
{
    let cardinality = packet.cardinality.or(well_known_tags.cardinality);

    let mut origin = RawOrigin::default();
    origin.set_pod_uid(well_known_tags.pod_uid);
    origin.set_local_data(packet.local_data);
    origin.set_external_data(packet.external_data);
    origin.set_cardinality(cardinality);
    origin
}

/// Builds an `RawOrigin` object from the given service check packet.
pub fn origin_from_service_check_packet<'packet, 'tags>(
    packet: &'tags ServiceCheckPacket<'packet>, well_known_tags: &'tags WellKnownTags<'tags>,
) -> RawOrigin<'tags>
where
    'packet: 'tags,
{
    let cardinality = packet.cardinality.or(well_known_tags.cardinality);

    let mut origin = RawOrigin::default();
    origin.set_pod_uid(well_known_tags.pod_uid);
    origin.set_local_data(packet.local_data);
    origin.set_external_data(packet.external_data);
    origin.set_cardinality(cardinality);
    origin
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use saluki_core::data_model::{
        event::{metric::MetricValues, service_check::CheckStatus},
        tags::{RawTags, TagSet},
    };
    use saluki_env::workload::{origin::ResolvedExternalData, providers::TestWorkloadProvider, EntityId};
    use stringtheory::MetaString;

    use super::*;

    static EID_PID: EntityId = EntityId::ContainerPid(12345);
    static EID_LOCAL_CID: EntityId = EntityId::Container(MetaString::from_static("local-cid"));
    static EID_EXTERNAL_CID_VALID: EntityId = EntityId::Container(MetaString::from_static("external-cid"));
    static EID_EXTERNAL_CID_INVALID: EntityId = EntityId::Container(MetaString::from_static("invalid-external-cid"));
    static EID_LOCAL_POD: EntityId = EntityId::PodUid(MetaString::from_static("local-pod-uid"));
    static EID_EXTERNAL_POD: EntityId = EntityId::PodUid(MetaString::from_static("external-pod-uid"));

    fn single_tag(tag: &str) -> SharedTagSet {
        let mut tag_set = TagSet::default();
        tag_set.insert_tag(tag);
        tag_set.into_shared()
    }

    fn tags_for_entity(entity_id: &EntityId) -> SharedTagSet {
        if entity_id == &EID_PID {
            single_tag("tag_source:pid")
        } else if entity_id == &EID_LOCAL_CID {
            single_tag("tag_source:local-cid")
        } else if entity_id == &EID_EXTERNAL_CID_VALID {
            single_tag("tag_source:external-cid")
        } else if entity_id == &EID_LOCAL_POD {
            single_tag("tag_source:local-pod")
        } else if entity_id == &EID_EXTERNAL_POD {
            single_tag("tag_source:external-pod")
        } else {
            SharedTagSet::default()
        }
    }

    fn origin(
        maybe_process_id: Option<&EntityId>, maybe_local_container_id: Option<&EntityId>,
        maybe_local_pod_uid: Option<&EntityId>, maybe_external_data: Option<&ResolvedExternalData>,
    ) -> ResolvedOrigin {
        ResolvedOrigin::from_parts(
            None,
            maybe_process_id.cloned(),
            maybe_local_container_id.cloned(),
            maybe_local_pod_uid.cloned(),
            maybe_external_data.cloned(),
        )
    }

    fn build_tags_resolver_with_default_tags(config: OriginEnrichmentConfiguration) -> DogStatsDOriginTagResolver {
        let mut workload_provider = TestWorkloadProvider::new();
        workload_provider.add_entity_shared_tags(EID_PID.clone(), tags_for_entity(&EID_PID));
        workload_provider.add_entity_shared_tags(EID_LOCAL_CID.clone(), tags_for_entity(&EID_LOCAL_CID));
        workload_provider
            .add_entity_shared_tags(EID_EXTERNAL_CID_VALID.clone(), tags_for_entity(&EID_EXTERNAL_CID_VALID));
        workload_provider.add_entity_shared_tags(EID_LOCAL_POD.clone(), tags_for_entity(&EID_LOCAL_POD));
        workload_provider.add_entity_shared_tags(EID_EXTERNAL_POD.clone(), tags_for_entity(&EID_EXTERNAL_POD));

        let erased_workload_provider = Arc::new(workload_provider);

        DogStatsDOriginTagResolver::new(config, erased_workload_provider, CapturedTaggerHandle::new())
    }

    #[test]
    fn metric_cardinality_precedence() {
        // Tests that the cardinality specified in a metric packet (`|card:high`, etc) takes precedence over the cardinality
        // specified via the deprecated `dd.internal.card` tag.
        let raw_tags_input = "dd.internal.card:high";
        let raw_tags = RawTags::new(raw_tags_input, usize::MAX, usize::MAX);

        let well_known_tags = WellKnownTags::from_raw_tags(&raw_tags);
        assert_eq!(well_known_tags.cardinality, Some(OriginTagCardinality::High));

        let packet_with_card = MetricPacket {
            metric_name: "test_metric",
            tags: raw_tags.clone(),
            values: MetricValues::counter(1.0),
            num_points: 1,
            timestamp: None,
            local_data: None,
            external_data: None,
            cardinality: Some(OriginTagCardinality::Low),
            unit: None,
        };

        let packet_without_card = MetricPacket {
            metric_name: "test_metric",
            tags: raw_tags.clone(),
            values: MetricValues::counter(1.0),
            num_points: 1,
            timestamp: None,
            local_data: None,
            external_data: None,
            cardinality: None,
            unit: None,
        };

        let with_card_origin = origin_from_metric_packet(&packet_with_card, &well_known_tags);
        assert_ne!(packet_with_card.cardinality, well_known_tags.cardinality);
        assert_eq!(with_card_origin.cardinality(), packet_with_card.cardinality);

        let without_card_origin = origin_from_metric_packet(&packet_without_card, &well_known_tags);
        assert_ne!(packet_without_card.cardinality, well_known_tags.cardinality);
        assert_eq!(without_card_origin.cardinality(), well_known_tags.cardinality);
    }

    #[test]
    fn event_cardinality_precedence() {
        // Tests that the cardinality specified in an event packet (`|card:high`, etc) takes precedence over the cardinality
        // specified via the deprecated `dd.internal.card` tag.
        let raw_tags_input = "dd.internal.card:low";
        let raw_tags = RawTags::new(raw_tags_input, usize::MAX, usize::MAX);

        let well_known_tags = WellKnownTags::from_raw_tags(&raw_tags);
        assert_eq!(well_known_tags.cardinality, Some(OriginTagCardinality::Low));

        let packet_with_card = EventPacket {
            title: MetaString::empty(),
            text: MetaString::empty(),
            timestamp: None,
            hostname: None,
            aggregation_key: None,
            priority: None,
            alert_type: None,
            source_type_name: None,
            tags: raw_tags.clone(),
            local_data: None,
            external_data: None,
            cardinality: Some(OriginTagCardinality::Orchestrator),
        };

        let packet_without_card = EventPacket {
            title: MetaString::empty(),
            text: MetaString::empty(),
            timestamp: None,
            hostname: None,
            aggregation_key: None,
            priority: None,
            alert_type: None,
            source_type_name: None,
            tags: raw_tags.clone(),
            local_data: None,
            external_data: None,
            cardinality: None,
        };

        let with_card_origin = origin_from_event_packet(&packet_with_card, &well_known_tags);
        assert_ne!(packet_with_card.cardinality, well_known_tags.cardinality);
        assert_eq!(with_card_origin.cardinality(), packet_with_card.cardinality);

        let without_card_origin = origin_from_event_packet(&packet_without_card, &well_known_tags);
        assert_ne!(packet_without_card.cardinality, well_known_tags.cardinality);
        assert_eq!(without_card_origin.cardinality(), well_known_tags.cardinality);
    }

    #[test]
    fn service_check_cardinality_precedence() {
        // Tests that the cardinality specified in an event packet (`|card:high`, etc) takes precedence over the cardinality
        // specified via the deprecated `dd.internal.card` tag.
        let raw_tags_input = "dd.internal.card:orchestrator";
        let raw_tags = RawTags::new(raw_tags_input, usize::MAX, usize::MAX);

        let well_known_tags = WellKnownTags::from_raw_tags(&raw_tags);
        assert_eq!(well_known_tags.cardinality, Some(OriginTagCardinality::Orchestrator));

        let packet_with_card = ServiceCheckPacket {
            name: MetaString::empty(),
            status: CheckStatus::Ok,
            timestamp: None,
            hostname: None,
            message: None,
            tags: raw_tags.clone(),
            local_data: None,
            external_data: None,
            cardinality: Some(OriginTagCardinality::Low),
        };

        let packet_without_card = ServiceCheckPacket {
            name: MetaString::empty(),
            status: CheckStatus::Ok,
            timestamp: None,
            hostname: None,
            message: None,
            tags: raw_tags.clone(),
            local_data: None,
            external_data: None,
            cardinality: None,
        };

        let with_card_origin = origin_from_service_check_packet(&packet_with_card, &well_known_tags);
        assert_ne!(packet_with_card.cardinality, well_known_tags.cardinality);
        assert_eq!(with_card_origin.cardinality(), packet_with_card.cardinality);

        let without_card_origin = origin_from_service_check_packet(&packet_without_card, &well_known_tags);
        assert_ne!(packet_without_card.cardinality, well_known_tags.cardinality);
        assert_eq!(without_card_origin.cardinality(), well_known_tags.cardinality);
    }

    #[test]
    fn origin_detection_legacy_precedence() {
        let mut pid_plus_local_pod_tags = tags_for_entity(&EID_PID);
        pid_plus_local_pod_tags.extend_from_shared(&tags_for_entity(&EID_LOCAL_POD));

        let mut pid_plus_local_cid_tags = tags_for_entity(&EID_PID);
        pid_plus_local_cid_tags.extend_from_shared(&tags_for_entity(&EID_LOCAL_CID));

        let cases = [
            // We only have the process ID, so entity ID precedence should be irrelevant.
            (
                false,
                origin(Some(&EID_PID), None, None, None),
                tags_for_entity(&EID_PID),
            ),
            (
                true,
                origin(Some(&EID_PID), None, None, None),
                tags_for_entity(&EID_PID),
            ),
            // We have both the process ID and local pod UID, but entity ID precedence is disabled, so we get the
            // process ID and local pod UID tags.
            (
                false,
                origin(Some(&EID_PID), None, Some(&EID_LOCAL_POD), None),
                pid_plus_local_pod_tags.clone(),
            ),
            // We have both the process ID and local pod UID, but entity ID precedence is enabled, so we should only get
            // the local pod UID tags.
            (
                true,
                origin(Some(&EID_PID), None, Some(&EID_LOCAL_POD), None),
                tags_for_entity(&EID_LOCAL_POD),
            ),
            // We have the process ID, local container ID, and local pod UID, but entity ID precedence is disabled, so
            // we should get the process ID and local pod UID tags.
            (
                false,
                origin(Some(&EID_PID), Some(&EID_LOCAL_CID), Some(&EID_LOCAL_POD), None),
                pid_plus_local_pod_tags,
            ),
            // We have the process ID, local container ID, and local pod UID, but entity ID precedence is enabled, so we
            // should only get the local pod UID tags.
            (
                true,
                origin(Some(&EID_PID), Some(&EID_LOCAL_CID), Some(&EID_LOCAL_POD), None),
                tags_for_entity(&EID_LOCAL_POD),
            ),
            // We only have the process ID and local container ID, so entity ID precedence should be irrelevant, and so
            // we should get the process ID and local container ID tags.
            (
                false,
                origin(Some(&EID_PID), Some(&EID_LOCAL_CID), None, None),
                pid_plus_local_cid_tags.clone(),
            ),
            (
                true,
                origin(Some(&EID_PID), Some(&EID_LOCAL_CID), None, None),
                pid_plus_local_cid_tags,
            ),
        ];

        for (entity_id_precedence, resolved_origin, expected_tags) in cases {
            let tag_resolver_config = OriginEnrichmentConfiguration {
                origin_detection_uds: true,
                entity_id_precedence,
                tag_cardinality: OriginTagCardinality::High,
                origin_detection_unified: false,
                origin_detection_optout: false,
                origin_detection_client: false,
            };

            let origin_tags_resolver = build_tags_resolver_with_default_tags(tag_resolver_config);

            let actual_tags = origin_tags_resolver.collect_origin_tags(&resolved_origin);
            assert_eq!(
                actual_tags, expected_tags,
                "failed to resolve the expected tags for origin {:?}",
                resolved_origin
            );
        }
    }

    #[test]
    fn origin_detection_unified_precedence() {
        // We craft a "valid" and "invalid" variant for External Data, where the invalid one has a container ID with no tags
        // assigned to it, which lets us exercise the tags resolver logic for when we have a pod UID through External Data,
        // but not a container ID (or a container ID with no tags attached).
        //
        // We have to do it this way because we pass both External Data-based entity IDs through `ResolvedExternalData` when
        // creating `ResolvedOrigin`, so we can't pass them separately.
        let ext_data_valid = ResolvedExternalData::new(EID_EXTERNAL_POD.clone(), EID_EXTERNAL_CID_VALID.clone());
        let ext_data_invalid = ResolvedExternalData::new(EID_EXTERNAL_POD.clone(), EID_EXTERNAL_CID_INVALID.clone());

        let tag_resolver_config = OriginEnrichmentConfiguration {
            origin_detection_uds: true,
            entity_id_precedence: false,
            tag_cardinality: OriginTagCardinality::High,
            origin_detection_unified: true,
            origin_detection_optout: false,
            origin_detection_client: false,
        };

        let origin_tags_resolver = build_tags_resolver_with_default_tags(tag_resolver_config);

        // We craft our test cases to ensure that we always take the tags of the highest precedence entity ID available,
        // and don't take any other tags.
        let cases = [
            // Cases where we're only setting a single entity ID. This is the happy path.
            (origin(Some(&EID_PID), None, None, None), tags_for_entity(&EID_PID)),
            (
                origin(None, Some(&EID_LOCAL_CID), None, None),
                tags_for_entity(&EID_LOCAL_CID),
            ),
            (
                origin(None, None, Some(&EID_LOCAL_POD), None),
                tags_for_entity(&EID_LOCAL_POD),
            ),
            (
                origin(None, None, None, Some(&ext_data_valid)),
                tags_for_entity(&EID_EXTERNAL_CID_VALID),
            ),
            (
                origin(None, None, None, Some(&ext_data_invalid)),
                tags_for_entity(&EID_EXTERNAL_POD),
            ),
            // Cases where we have multiple entity IDs to choose from. We work our way backwards here.
            (
                origin(
                    Some(&EID_PID),
                    Some(&EID_LOCAL_CID),
                    Some(&EID_LOCAL_POD),
                    Some(&ext_data_valid),
                ),
                tags_for_entity(&EID_LOCAL_CID),
            ),
            (
                origin(Some(&EID_PID), None, Some(&EID_LOCAL_POD), Some(&ext_data_valid)),
                tags_for_entity(&EID_PID),
            ),
            (
                origin(None, None, Some(&EID_LOCAL_POD), Some(&ext_data_valid)),
                tags_for_entity(&EID_EXTERNAL_CID_VALID),
            ),
            (
                origin(None, None, Some(&EID_LOCAL_POD), Some(&ext_data_invalid)),
                tags_for_entity(&EID_LOCAL_POD),
            ),
            (
                origin(None, None, None, Some(&ext_data_invalid)),
                tags_for_entity(&EID_EXTERNAL_POD),
            ),
        ];

        for (resolved_origin, expected_tags) in cases {
            let actual_tags = origin_tags_resolver.collect_origin_tags(&resolved_origin);
            assert_eq!(
                actual_tags, expected_tags,
                "failed to resolve the expected tags for origin {:?}",
                resolved_origin
            );
        }
    }

    #[test]
    fn origin_detection_disabled_ignores_only_the_process_origin() {
        // With UDS origin detection disabled, the Agent does not use the sender's process as an origin, and still uses
        // the origin fields that the client sends.
        for unified in [false, true] {
            // The client's origin fields are parsed only with client origin detection on.
            let tag_resolver_config = OriginEnrichmentConfiguration {
                origin_detection_unified: unified,
                origin_detection_client: true,
                ..OriginEnrichmentConfiguration::for_test()
            };
            assert!(!tag_resolver_config.origin_detection_uds);
            let origin_tags_resolver = build_tags_resolver_with_default_tags(tag_resolver_config);

            let process_only = origin(Some(&EID_PID), None, None, None);
            let actual_tags = origin_tags_resolver.collect_origin_tags(&process_only);
            assert!(actual_tags.is_empty(), "unified={unified}: {actual_tags:?}");

            for (resolved_origin, expected_tags) in [
                (
                    origin(Some(&EID_PID), Some(&EID_LOCAL_CID), None, None),
                    tags_for_entity(&EID_LOCAL_CID),
                ),
                (
                    origin(Some(&EID_PID), None, Some(&EID_LOCAL_POD), None),
                    tags_for_entity(&EID_LOCAL_POD),
                ),
            ] {
                let actual_tags = origin_tags_resolver.collect_origin_tags(&resolved_origin);
                assert_eq!(
                    actual_tags, expected_tags,
                    "unified={unified}: failed to resolve the expected tags for origin {:?}",
                    resolved_origin
                );
            }
        }

        // Only the unified scheme uses External Data.
        let unified_resolver = build_tags_resolver_with_default_tags(OriginEnrichmentConfiguration {
            origin_detection_unified: true,
            origin_detection_client: true,
            ..OriginEnrichmentConfiguration::for_test()
        });
        let ext_data = ResolvedExternalData::new(EID_EXTERNAL_POD.clone(), EID_EXTERNAL_CID_VALID.clone());
        let external_only = origin(Some(&EID_PID), None, None, Some(&ext_data));
        assert_eq!(
            unified_resolver.collect_origin_tags(&external_only),
            tags_for_entity(&EID_EXTERNAL_CID_VALID)
        );
    }

    #[test]
    fn resolve_origin_tags_dispatches_to_captured_store_when_replay_flag_set() {
        use datadog_protos::agent::{Entity as ProtoEntity, TaggerState};

        // Build a captured store with a single entity keyed by PID 7777.
        let mut entities = HashMap::new();
        entities.insert(
            "container_id://captured-container".to_string(),
            ProtoEntity {
                low_cardinality_tags: vec!["env:captured".into(), "service:replayed".into()],
                ..Default::default()
            },
        );
        let mut pid_map = HashMap::new();
        pid_map.insert(7777, "container_id://captured-container".to_string());
        let state = TaggerState {
            state: entities,
            pid_map,
            duration: 0,
        };
        let captured_tagger = CapturedTaggerHandle::new();
        captured_tagger.set_current(Some(super::super::replay::CapturedTaggerStore::from_tagger_state(
            state,
        )));

        // Build a resolver whose live workload provider is empty; if the replay path is wired wrong, we'd get
        // no tags. If it's wired right, we get the captured tags.
        let config = OriginEnrichmentConfiguration {
            origin_detection_uds: true,
            tag_cardinality: OriginTagCardinality::Low,
            ..OriginEnrichmentConfiguration::for_test()
        };
        let live = Arc::new(TestWorkloadProvider::new());
        let resolver = DogStatsDOriginTagResolver::new(config, live, captured_tagger);

        let mut origin = RawOrigin::default();
        origin.set_process_id(mark_replay_process_id(7777));
        origin.set_cardinality(OriginTagCardinality::Low);

        let tags = resolver.resolve_origin_tags(origin);
        let tag_strs: Vec<String> = tags.into_iter().map(|t| t.as_str().to_string()).collect();
        assert!(tag_strs.contains(&"env:captured".to_string()));
        assert!(tag_strs.contains(&"service:replayed".to_string()));
    }

    #[test]
    fn resolve_origin_tags_returns_empty_when_replay_flag_set_but_no_captured_store() {
        // If the replay flag is set but no captured store is current, the resolver returns an empty tag set
        // (no fallback to the live tagger). This guards against accidentally serving live tags for replay packets.
        let config = OriginEnrichmentConfiguration {
            origin_detection_uds: true,
            tag_cardinality: OriginTagCardinality::Low,
            ..OriginEnrichmentConfiguration::for_test()
        };
        let live = Arc::new(TestWorkloadProvider::new());
        let resolver = DogStatsDOriginTagResolver::new(config, live, CapturedTaggerHandle::new());

        let mut origin = RawOrigin::default();
        origin.set_process_id(mark_replay_process_id(7777));

        let tags = resolver.resolve_origin_tags(origin);
        assert!(
            tags.is_empty(),
            "replay path with no captured store must return empty tags"
        );
    }

    #[test]
    fn resolve_origin_tags_live_path_resolves_tags_via_workload_provider() {
        // Exercises the real, non-replay production entry point: `resolve_origin_tags` asks the workload provider to
        // resolve the raw origin, then walks the resolved entity IDs to collect tags. Every other test either drives
        // the internal `collect_origin_tags` directly or takes the replay bypass, so this is the only coverage of the
        // live `get_resolved_origin` -> `collect_origin_tags` path through the trait method.
        let config = OriginEnrichmentConfiguration {
            origin_detection_uds: true,
            tag_cardinality: OriginTagCardinality::High,
            ..OriginEnrichmentConfiguration::for_test()
        };

        let mut workload_provider = TestWorkloadProvider::new();
        workload_provider.add_entity_shared_tags(EntityId::ContainerPid(4242), single_tag("tag_source:live-pid"));
        let resolver =
            DogStatsDOriginTagResolver::new(config, Arc::new(workload_provider), CapturedTaggerHandle::new());

        // A plain process ID (no replay marker bit) resolves to `EntityId::ContainerPid(4242)` via the live path.
        let mut origin = RawOrigin::default();
        origin.set_process_id(4242);

        let tags = resolver.resolve_origin_tags(origin);
        assert_eq!(tags, single_tag("tag_source:live-pid"));
    }

    #[test]
    fn resolve_origin_tags_uses_pinned_process_entity() {
        let pinned_entity = EntityId::Container(MetaString::from_static("original-container"));
        let config = OriginEnrichmentConfiguration {
            origin_detection_uds: true,
            tag_cardinality: OriginTagCardinality::High,
            ..OriginEnrichmentConfiguration::for_test()
        };
        let workload_provider =
            TestWorkloadProvider::with_entity(pinned_entity.clone(), &["tag_source:pinned-container"]);
        let resolver =
            DogStatsDOriginTagResolver::new(config, Arc::new(workload_provider), CapturedTaggerHandle::new());
        let process_origin = ProcessOrigin::Pinned(Some(pinned_entity));

        let tags = resolver.resolve_origin_tags_with_process_origin(RawOrigin::default(), Some(&process_origin));

        assert_eq!(tags, single_tag("tag_source:pinned-container"));
    }

    #[test]
    fn resolve_origin_tags_live_path_returns_empty_when_origin_unresolved() {
        // When the workload provider can't resolve the origin (here, an empty origin resolves to `None`), the live
        // path returns an empty tag set rather than falling through to anything else.
        let config = OriginEnrichmentConfiguration {
            origin_detection_uds: true,
            tag_cardinality: OriginTagCardinality::High,
            ..OriginEnrichmentConfiguration::for_test()
        };
        let resolver = DogStatsDOriginTagResolver::new(
            config,
            Arc::new(TestWorkloadProvider::new()),
            CapturedTaggerHandle::new(),
        );

        let tags = resolver.resolve_origin_tags(RawOrigin::default());
        assert!(tags.is_empty(), "unresolved origin must produce no tags");
    }
}
