//! Runs containers and Docker images for correctness and integration tests.

pub mod container;
pub mod docker;
pub mod exec;
pub mod files;
pub mod host;
pub mod image;
mod removal;
mod retry;
pub mod scope;

#[cfg(test)]
mod daemon_tests;
