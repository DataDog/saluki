//! Example of a supervision tree that restarts failing workers.

use std::time::Duration;

use async_trait::async_trait;
use saluki_common::sync::shutdown::ShutdownHandle;
use saluki_core::runtime::{self, InitializationError, ShutdownStrategy, Supervisable, Supervisor, SupervisorFuture};
use saluki_error::GenericError;
use tokio::{pin, select};
use tracing::{error, info};

#[tokio::main]
async fn main() -> Result<(), GenericError> {
    tracing_subscriber::fmt::fmt()
        .with_ansi(true)
        .compact()
        .with_max_level(tracing::Level::INFO)
        .init();

    // Create our parent supervisor, which acts as the entrypoint to the supervision tree.
    //
    // We add a dedicated worker to this supervisor, and then also add nested supervisors to approximate how other
    // subsystems/services would compose their supervision trees into the overall application's supervision tree.
    let mut supervisor = Supervisor::new("root-sup")?;
    supervisor.add_worker(MockWorker::never("root-long-running"));

    // Create some nested supervisors: an administrative API service, and a telemetry service.
    //
    // These supervisors will be configured to simulate periodic failures which the supervisor will attempt
    // to recover from.
    let mut admin_api_supervisor = Supervisor::new("admin-api-sup")?;
    admin_api_supervisor.add_worker(MockWorker::never("admin-api-tcp-listener"));
    admin_api_supervisor.add_worker(MockWorker::failure(
        "admin-api-conn-handler",
        "failed to return response",
        Duration::from_secs(7),
    ));

    // The workers above are all known up front, but a supervisor can also take on children while it runs. The
    // acceptor below spawns one per simulated connection, which is the usual shape of dynamic supervision: work that
    // only exists once the process is running, and that should stop when the subsystem it belongs to does.
    admin_api_supervisor.add_worker(ConnectionAcceptor {
        interval: Duration::from_secs(4),
    });
    supervisor.add_worker(admin_api_supervisor);

    let mut telemetry_supervisor = Supervisor::new("telemetry-sup")?;
    telemetry_supervisor.add_worker(MockWorker::panic("telemetry-collector", Duration::from_secs(3)));
    telemetry_supervisor.add_worker(MockWorker::never("telemetry-flusher").with_shutdown_delay(Duration::from_secs(2)));
    supervisor.add_worker(telemetry_supervisor);

    // Configure our shutdown handle -- which we'll manually signal after 30 seconds -- and spawn the parent supervisor.
    //
    // Based on the timing of the simulated failures, we should see a few things happen:
    //
    // - the admin API supervisor will periodically restart the failed connection handler worker
    // - the admin API acceptor will continue to accept connections, and a child of the acceptor handles each connection
    // - when the acceptor stops, it also stops these children
    // - the telemetry supervisor will periodically restart the panicked collector worker
    // - since the telemetry collector worker fails too often, the telemetry supervisor will eventually shutdown due to
    //   its restart strategy, which the parent supervisor will detect, causing it to restart the entire telemetry
    //   supervisor
    // - when the telemetry supervisor shuts down, we should see the flusher worker shutdown as well, since a
    //   supervisor drains all of its workers before shutting down itself
    // - workers are drained concurrently, so the drain takes as long as the slowest of them rather than the sum: we
    //   can notice a small delay here from the flusher, which takes 2 seconds to finish once it observes shutdown
    // - this will keep repeating for the telemetry supervisor because we only allow one restart every 5 seconds before
    //   triggering shutdown (the collector panics every 3 seconds)
    // - however, since telemetry supervisor is only restarted every 6 seconds (two failures -> 6 seconds of runtime),
    //   the parent supervisor doesn't reach _its_ limit of 1 restart every 5 seconds so the parent supervisor keeps
    //   restarting the telemetry supervisor
    // - we eventually hit 30 seconds of runtime, and then trigger shutdown which cascades from the parent supervisor
    //   to its workers, and so on, until shutdown is complete
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

    let sup_handle = tokio::spawn(async move { supervisor.run_with_shutdown(shutdown_rx).await });

    let shutdown_delay = Duration::from_secs(30);
    info!("Waiting {:?} before shutting down...", shutdown_delay);
    tokio::time::sleep(shutdown_delay).await;

    info!("Sending shutdown signal...");
    let _ = shutdown_tx.send(());

    info!("Waiting for supervisor to finish...");
    match sup_handle.await {
        Ok(Ok(())) => info!("Supervisor completed successfully."),
        Ok(Err(e)) => error!("Supervisor task failed: {}", e),
        Err(e) => error!("Supervisor task panicked: {}", e),
    }

    Ok(())
}

/// A worker that simulates accepting connections, spawning a short-lived handler for each one.
struct ConnectionAcceptor {
    interval: Duration,
}

#[async_trait]
impl Supervisable for ConnectionAcceptor {
    fn name(&self) -> &str {
        "admin-api-acceptor"
    }

    async fn initialize(&self, process_shutdown: ShutdownHandle) -> Result<SupervisorFuture, InitializationError> {
        let worker_name = self.name().to_string();
        let interval = self.interval;

        Ok(Box::pin(async move {
            pin!(process_shutdown);

            info!(worker_name, "Worker started.");

            let mut accepted = 0;
            loop {
                select! {
                    biased;

                    _ = &mut process_shutdown => {
                        info!(worker_name, "Worker received shutdown signal.");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {
                        accepted += 1;
                        info!(accepted, "Accepted connection; spawning handler.");

                        // This call spawns the handler as a child of *this* worker, and the scope of the worker holds
                        // it. The handlers belong to the acceptor, and the acceptor does not finish until they finish.
                        // When the acceptor stops, its scope stops the handlers. The acceptor stops when it is told to
                        // stop, or when its supervisor restarts it.
                        //
                        // Note that nothing had to be threaded here to make that work: no handle of any kind. Any code
                        // running under supervision can do this, including helpers several calls deep. To give a
                        // child to the supervisor instead, so that it outlives the acceptor, use `spawn_sibling`. The
                        // acceptor runs directly under that supervisor, so such a child is its sibling.
                        //
                        // `Brutal` because this stand-in for a connection has no terminal condition of its own: it
                        // sleeps for far longer than any shutdown would wait, and never looks at anything that would
                        // tell it to stop. A worker like that has to say so, otherwise the supervisor waits out its
                        // deadline and then reports having had to abort it. A real connection handler usually *does*
                        // have a terminal condition -- the peer going away, or a drain signal from its listener -- and
                        // so wouldn't need this.
                        runtime::worker("admin-api-conn", async move {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        })
                        .with_shutdown_strategy(ShutdownStrategy::Brutal)
                        .spawn();
                    }
                }
            }

            info!(worker_name, "Worker shutting down.");

            Ok(())
        }))
    }
}

struct MockWorker {
    worker_name: &'static str,
    result: Result<(), &'static str>,
    panic: bool,
    delay: Duration,
    shutdown_delay: Option<Duration>,
}

impl MockWorker {
    /// Creates a worker that returns a failure result after the given delay.
    fn failure(worker_name: &'static str, msg: &'static str, delay: Duration) -> Self {
        Self {
            worker_name,
            result: Err(msg),
            panic: false,
            delay,
            shutdown_delay: None,
        }
    }

    /// Creates a worker that panics after the given delay.
    fn panic(worker_name: &'static str, delay: Duration) -> Self {
        Self {
            worker_name,
            result: Ok(()),
            panic: true,
            delay,
            shutdown_delay: None,
        }
    }

    /// Creates a worker that never completes.
    fn never(worker_name: &'static str) -> Self {
        Self {
            worker_name,
            result: Ok(()),
            panic: false,
            delay: Duration::from_secs(0),
            shutdown_delay: None,
        }
    }

    /// Sets the shutdown delay for the worker.
    fn with_shutdown_delay(mut self, delay: Duration) -> Self {
        self.shutdown_delay = Some(delay);
        self
    }
}

#[async_trait]
impl Supervisable for MockWorker {
    fn name(&self) -> &str {
        self.worker_name
    }

    async fn initialize(&self, process_shutdown: ShutdownHandle) -> Result<SupervisorFuture, InitializationError> {
        let worker_name = self.worker_name;
        let delay = self.delay;
        let result = self.result;
        let panic = self.panic;
        let shutdown_delay = self.shutdown_delay;

        // This is where async initialization would happen, for example:
        // let listener = TcpListener::bind(port).await
        //     .map_err(|e| InitializationError::Failed { source: e.into() })?;

        Ok(Box::pin(async move {
            info!(worker_name, "Worker started.");
            let work = if delay.is_zero() {
                tokio::time::sleep(Duration::MAX)
            } else {
                tokio::time::sleep(delay)
            };

            pin!(work, process_shutdown);

            select! {
                _ = &mut work => {
                    info!(worker_name, "Worker delay passed.");
                    if panic {
                        panic!("Worker hit unrecoverable error.");
                    }
                }
                _ = &mut process_shutdown => {
                    info!(worker_name, "Worker received shutdown signal.");
                }
            }

            if let Some(delay) = shutdown_delay {
                tokio::time::sleep(delay).await;
            }

            info!(worker_name, "Worker shutting down.");

            result.map_err(GenericError::msg)
        }))
    }
}
