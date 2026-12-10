//! The realization backends: the code that runs a participant in a Linux or Windows container, a Kubernetes pod or a
//! host process group, and the courier client that runs inside a started participant.
//!
//! [`super::backend`] holds the traits that each backend implements and the facts that planning reads.

pub(crate) mod container;
pub(crate) mod courier;
pub(crate) mod host;
pub(crate) mod pod;

#[cfg(test)]
mod daemon_tests;
#[cfg(test)]
mod kind_tests;
