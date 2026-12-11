//! The protocols that the mock intake can decode over gRPC, by name.
//!
//! A case turns protocols on by name, with `with: {grpc: {methods: [...]}}` on its `datadog-intake` participant. The
//! participant gives the names to the intake in `INTAKE_GRPC_METHODS`, and the intake registers the method of each one
//! before it starts listening. A name that is not in the table below stops the intake at startup, with the names that
//! are, so a mistake in a case fails the case at once and does not leave a protocol quietly ignored.
//!
//! # Adding a protocol
//!
//! A protocol is a folder, and everything that reads its payloads lives in it:
//!
//! 1. Make `src/grpc/<name>/`. Its `mod.rs` implements [`Method`](super::method::Method), with the protobuf messages of
//!    the gRPC method as its types. The decoder that interprets the messages, its tests, and any fixtures go in the
//!    same folder. If the message types are not already in a crate, put their `.proto` files in a `proto/` folder
//!    there, and list them in the `build.rs` of the intake.
//! 2. Declare `mod <name>;` in `grpc.rs`, where the folder is, and give the module a `register` function that adds the
//!    method to the state and takes the intake's [`MetricsState`], which is where what it decodes goes. Then add
//!    `("<name>", <name>::register)` to [`PROTOCOLS`] below.
//! 3. Name it in a case: `with: {grpc: {methods: [<name>]}}`.
//!
//! The protocols so far are `stateful_metrics`, for the metrics of the stateful encoding.

use saluki_error::{generic_error, GenericError};

use super::{stateful_metrics, GrpcIntakeState};
use crate::app::MetricsState;

/// Adds the method of one protocol to the state.
type Register = fn(GrpcIntakeState, &MetricsState) -> GrpcIntakeState;

/// The protocols that the intake knows, by name.
const PROTOCOLS: &[(&str, Register)] = &[("stateful_metrics", stateful_metrics::register)];

/// Registers the methods of the protocols called `names`, in the state.
///
/// # Errors
///
/// If a name is not the name of a protocol, an error that lists the names that are.
pub fn register(
    state: GrpcIntakeState, names: &[String], metrics: &MetricsState,
) -> Result<GrpcIntakeState, GenericError> {
    register_from(PROTOCOLS, state, names, metrics)
}

fn register_from(
    protocols: &[(&str, Register)], state: GrpcIntakeState, names: &[String], metrics: &MetricsState,
) -> Result<GrpcIntakeState, GenericError> {
    names.iter().try_fold(state, |state, name| {
        match protocols.iter().find(|(known, _)| *known == name.as_str()) {
            Some((_, register)) => Ok(register(state, metrics)),
            None => {
                let known: Vec<_> = protocols.iter().map(|(known, _)| *known).collect();
                let known = if known.is_empty() {
                    "none yet".to_string()
                } else {
                    known.join(", ")
                };
                Err(generic_error!(
                    "Unknown gRPC protocol '{name}'. The protocols are: {known}."
                ))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        super::method::{Headers, Method, TypedCall},
        *,
    };
    use crate::app::RequestStates;

    #[derive(Clone, PartialEq, prost::Message)]
    struct Ping {}

    struct First;
    struct Second;
    struct Idle;

    impl TypedCall<Ping, Ping> for Idle {
        fn on_message(&mut self, request: Ping) -> Result<Vec<Ping>, tonic::Status> {
            Ok(vec![request])
        }
    }

    macro_rules! method {
        ($name:ident, $path:literal) => {
            impl Method for $name {
                const PATH: &'static str = $path;
                type Request = Ping;
                type Response = Ping;
                type Call = Idle;

                fn start(&self, _: &Headers) -> Idle {
                    Idle
                }
            }
        };
    }

    method!(First, "/example.First/Call");
    method!(Second, "/example.Second/Call");

    fn add_first(state: GrpcIntakeState, _: &MetricsState) -> GrpcIntakeState {
        state.with_method(First)
    }

    fn add_second(state: GrpcIntakeState, _: &MetricsState) -> GrpcIntakeState {
        state.with_method(Second)
    }

    const TABLE: &[(&str, Register)] = &[("first", add_first), ("second", add_second)];

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn paths(state: &GrpcIntakeState) -> Vec<String> {
        let mut paths: Vec<_> = state.methods.keys().cloned().collect();
        paths.sort();
        paths
    }

    #[test]
    fn registers_the_methods_of_the_protocols_that_are_named() {
        let state = register_from(
            TABLE,
            GrpcIntakeState::new(),
            &names(&["second", "first"]),
            &RequestStates::new().metrics,
        )
        .unwrap();

        assert_eq!(paths(&state), ["/example.First/Call", "/example.Second/Call"]);
    }

    #[test]
    fn registers_only_the_protocols_that_are_named() {
        let state = register_from(
            TABLE,
            GrpcIntakeState::new(),
            &names(&["second"]),
            &RequestStates::new().metrics,
        )
        .unwrap();

        assert_eq!(paths(&state), ["/example.Second/Call"]);
    }

    #[test]
    fn registers_nothing_when_no_protocol_is_named() {
        let state = register_from(TABLE, GrpcIntakeState::new(), &[], &RequestStates::new().metrics).unwrap();

        assert!(paths(&state).is_empty());
    }

    #[test]
    fn refuses_a_name_that_is_not_a_protocol_and_lists_the_ones_that_are() {
        let error = register_from(
            TABLE,
            GrpcIntakeState::new(),
            &names(&["first", "frist"]),
            &RequestStates::new().metrics,
        )
        .err()
        .expect("a name that is not a protocol should be refused");
        let error = format!("{error}");

        assert!(error.contains("'frist'"), "{error}");
        assert!(error.contains("first, second"), "{error}");
    }

    #[test]
    fn says_so_when_there_are_no_protocols_at_all() {
        let error = register_from(
            &[],
            GrpcIntakeState::new(),
            &names(&["anything"]),
            &RequestStates::new().metrics,
        )
        .err()
        .expect("a name that is not a protocol should be refused");

        assert!(format!("{error}").contains("none yet"), "{error}");
    }

    #[test]
    fn knows_the_stateful_metrics_protocol_by_its_name() {
        let state = register(
            GrpcIntakeState::new(),
            &names(&["stateful_metrics"]),
            &RequestStates::new().metrics,
        )
        .expect("stateful_metrics is a protocol");

        assert_eq!(paths(&state), [stateful_metrics::STATEFUL_STREAM_PATH]);

        let error = register(
            GrpcIntakeState::new(),
            &names(&["stateful"]),
            &RequestStates::new().metrics,
        )
        .err()
        .expect("a name that is not a protocol should be refused");
        assert!(format!("{error}").contains("stateful_metrics"), "{error}");
    }
}
