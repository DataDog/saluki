//! A mock intake that simulates real Datadog intake APIs and allows for the dumping of ingested telemetry data in a simplified form.

#![deny(warnings)]
#![deny(missing_docs)]

use std::env::{self, VarError};

use saluki_common::logging::filter_from_env;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use socket2::SockRef;
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
};
use tracing::{error, info, warn};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    layer::SubscriberExt as _,
    util::SubscriberInitExt as _,
};

mod app;
use crate::app::{initialize_app_router, DogStatsDForwardingState, RequestStates};

mod grpc;
use crate::grpc::GrpcIntakeState;

/// The address of the HTTP intake, and the variable that overrides it.
const HTTP_LISTEN_ADDR: &str = "0.0.0.0:2049";
const HTTP_LISTEN_ADDR_VAR: &str = "INTAKE_HTTP_LISTEN_ADDR";

/// The address of the DogStatsD forwarding capture socket, and the variable that overrides it.
const DOGSTATSD_FORWARDING_LISTEN_ADDR: &str = "0.0.0.0:9125";
const DOGSTATSD_FORWARDING_LISTEN_ADDR_VAR: &str = "INTAKE_DOGSTATSD_LISTEN_ADDR";
const DOGSTATSD_FORWARDING_BURST_VAR: &str = "INTAKE_DOGSTATSD_FORWARDING_BURST";
const DOGSTATSD_RECEIVE_BUFFER_SIZE: usize = 1_677_720;
const MAX_UDP_PACKET_SIZE: usize = 65535;

/// The variable that gives the address of the gRPC listener. The intake serves no gRPC when it is unset.
const GRPC_LISTEN_ADDR_VAR: &str = "INTAKE_GRPC_LISTEN_ADDR";

/// The variable that names the gRPC protocols to decode, separated by commas. See `grpc::protocols`.
const GRPC_METHODS_VAR: &str = "INTAKE_GRPC_METHODS";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .compact()
        .with_ansi(true)
        .with_target(true)
        .finish()
        .with(filter_from_env(Targets::new().with_default(LevelFilter::INFO)))
        .init();

    match run().await {
        Ok(()) => info!("datadog-intake stopped."),
        Err(e) => {
            error!("{:?}", e);
            std::process::exit(1);
        }
    }
}

async fn run() -> Result<(), GenericError> {
    info!("datadog-intake starting...");

    let http_listen_addr = listen_addr(HTTP_LISTEN_ADDR_VAR, HTTP_LISTEN_ADDR)?;
    let dogstatsd_forwarding_listen_addr =
        listen_addr(DOGSTATSD_FORWARDING_LISTEN_ADDR_VAR, DOGSTATSD_FORWARDING_LISTEN_ADDR)?;

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);
    spawn_signal_handlers(shutdown_tx).error_context("Failed to configure signal handlers.")?;

    let dogstatsd_forwarding_state = DogStatsDForwardingState::new();
    let dogstatsd_forwarding_socket = UdpSocket::bind(&dogstatsd_forwarding_listen_addr)
        .await
        .with_error_context(|| {
            format!(
                "Failed to bind DogStatsD forwarding capture socket on {dogstatsd_forwarding_listen_addr} \
                 ({DOGSTATSD_FORWARDING_LISTEN_ADDR_VAR})."
            )
        })?;

    let forwarding_socket = SockRef::from(&dogstatsd_forwarding_socket);
    if env::var_os(DOGSTATSD_FORWARDING_BURST_VAR).is_some() {
        reserve_burst_buffer(&forwarding_socket)
            .error_context("Failed to reserve the DogStatsD burst receive buffer.")?;
    } else if let Err(e) = forwarding_socket.set_recv_buffer_size(DOGSTATSD_RECEIVE_BUFFER_SIZE) {
        warn!(error = %e, "Failed to set UDP receive buffer size for forwarding capture socket.");
    }
    let _dogstatsd_forwarding_task = tokio::spawn(capture_dogstatsd_forwarded_packets(
        dogstatsd_forwarding_socket,
        dogstatsd_forwarding_state.clone(),
    ));

    info!("DogStatsD forwarding capture started: listening on {dogstatsd_forwarding_listen_addr}.");

    // What the intake keeps is in one place, which the HTTP routes and the gRPC protocols both write to.
    let states = RequestStates::new();
    let mut router = initialize_app_router(dogstatsd_forwarding_state, states.clone());

    if let Some(grpc_listen_addr) = optional_listen_addr(GRPC_LISTEN_ADDR_VAR)? {
        let protocols = names(&env::var(GRPC_METHODS_VAR).unwrap_or_default());
        let grpc_state = grpc::protocols::register(GrpcIntakeState::new(), &protocols, &states.metrics)
            .with_error_context(|| format!("Failed to turn on the gRPC protocols named in {GRPC_METHODS_VAR}."))?;
        let grpc_listener = TcpListener::bind(&grpc_listen_addr).await.with_error_context(|| {
            format!("Failed to bind gRPC intake listener on {grpc_listen_addr} ({GRPC_LISTEN_ADDR_VAR}).")
        })?;
        info!("datadog-intake gRPC started: listening on {grpc_listen_addr}.");

        let serving_state = grpc_state.clone();
        tokio::spawn(async move {
            if let Err(e) = grpc::serve(grpc_listener, serving_state).await {
                error!(error = %e, "The gRPC listener stopped.");
            }
        });
        router = router.merge(grpc::build_dump_router(grpc_state));
    }

    let listener = TcpListener::bind(&http_listen_addr).await.with_error_context(|| {
        format!("Failed to bind HTTP intake listener on {http_listen_addr} ({HTTP_LISTEN_ADDR_VAR}).")
    })?;
    info!("datadog-intake started: listening on {http_listen_addr}.");

    axum::serve(listener, router)
        .with_graceful_shutdown(async move { shutdown_rx.recv().await.unwrap_or(()) })
        .await
        .map_err(Into::into)
}

#[cfg(target_os = "linux")]
fn reserve_burst_buffer(socket: &SockRef<'_>) -> Result<(), GenericError> {
    use std::{io, mem::size_of_val, os::fd::AsRawFd};

    socket.set_recv_buffer_size(DOGSTATSD_RECEIVE_BUFFER_SIZE)?;
    // Linux doubles the request for packet overhead, but silently clamps it to net.core.rmem_max first.
    // One short message still costs a full UDP packet in the queue, so a clamped socket can drop the burst.
    let required = 2 * DOGSTATSD_RECEIVE_BUFFER_SIZE;
    if socket.recv_buffer_size()? < required {
        let requested = DOGSTATSD_RECEIVE_BUFFER_SIZE as libc::c_int;
        // SAFETY: SockRef keeps the descriptor live. The option reads one initialized c_int.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUFFORCE,
                std::ptr::from_ref(&requested).cast(),
                size_of_val(&requested) as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error()).error_context("SO_RCVBUFFORCE requires CAP_NET_ADMIN.");
        }
    }
    let actual = socket.recv_buffer_size()?;
    if actual < required {
        return Err(generic_error!(
            "Expected {required} receive buffer bytes, got {actual}."
        ));
    }
    info!(
        receive_buffer_bytes = actual,
        "Reserved the DogStatsD burst receive buffer."
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn reserve_burst_buffer(_socket: &SockRef<'_>) -> Result<(), GenericError> {
    Err(generic_error!("The DogStatsD burst receive buffer requires Linux."))
}

/// Reads a listen address from the environment variable `var`, or returns `default` when it is unset.
fn listen_addr(var: &str, default: &str) -> Result<String, GenericError> {
    match env::var(var) {
        Ok(addr) => Ok(addr),
        Err(VarError::NotPresent) => Ok(default.to_string()),
        Err(e) => Err(generic_error!("Failed to read {var}: {e}")),
    }
}

/// Splits a list of names separated by commas, without the spaces around a name or the names that are empty.
fn names(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Reads a listen address from the environment variable `var`, or returns `None` when it is unset.
fn optional_listen_addr(var: &str) -> Result<Option<String>, GenericError> {
    match env::var(var) {
        Ok(addr) => Ok(Some(addr)),
        Err(VarError::NotPresent) => Ok(None),
        Err(e) => Err(generic_error!("Failed to read {var}: {e}")),
    }
}

#[cfg(unix)]
fn spawn_signal_handlers(shutdown_tx: mpsc::Sender<()>) -> Result<(), GenericError> {
    use tokio::{
        select,
        signal::unix::{signal, SignalKind},
    };

    let mut sigint_handler = signal(SignalKind::interrupt()).error_context("Failed to set up SIGINT handler.")?;
    let mut sigterm_handler = signal(SignalKind::terminate()).error_context("Failed to set up SIGTERM handler.")?;

    tokio::spawn(async move {
        select! {
            _ = sigint_handler.recv() => {
                info!("Received SIGINT, shutting down...");
            }
            _ = sigterm_handler.recv() => {
                info!("Received SIGTERM, shutting down...");
            }
        }

        if let Err(e) = shutdown_tx.send(()).await {
            error!("Failed to send shutdown signal: {:?}", e);
        }
    });

    Ok(())
}

#[cfg(windows)]
fn spawn_signal_handlers(shutdown_tx: mpsc::Sender<()>) -> Result<(), GenericError> {
    tokio::spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => info!("Received Ctrl-C, shutting down..."),
            Err(e) => error!(error = %e, "Failed to receive Ctrl-C signal."),
        }

        if let Err(e) = shutdown_tx.send(()).await {
            error!("Failed to send shutdown signal: {:?}", e);
        }
    });

    Ok(())
}

async fn capture_dogstatsd_forwarded_packets(socket: UdpSocket, state: DogStatsDForwardingState) {
    let mut buffer = vec![0; MAX_UDP_PACKET_SIZE];

    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((bytes_read, _peer_addr)) => state.record_packet(&buffer[..bytes_read]),
            Err(e) => warn!(error = %e, "Failed to receive DogStatsD forwarded packet."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::names;

    #[test]
    fn splits_a_list_of_names_and_ignores_the_blanks() {
        assert_eq!(names("one, two ,,three,"), ["one", "two", "three"]);
        assert!(names("").is_empty());
        assert!(names(" , ").is_empty());
    }
}
