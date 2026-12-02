use std::{future::Future, sync::Arc};

use tokio::sync::watch;

/// Signal that tells other parts of the process when the DogStatsD source accepts traffic.
///
/// The caller creates the signal before the source is built, gives a clone to the source configuration, and keeps a
/// clone to wait on. The source raises the signal after it starts a task for each of its bound listeners. The signal
/// then stays raised. A source that has no listener never raises it.
///
/// This is runtime wiring rather than configuration, like [`DogStatsDCaptureControl`][super::DogStatsDCaptureControl].
#[derive(Clone, Debug)]
pub struct DogStatsDListening {
    state: Arc<watch::Sender<bool>>,
}

impl Default for DogStatsDListening {
    fn default() -> Self {
        let (state, _) = watch::channel(false);
        Self { state: Arc::new(state) }
    }
}

impl DogStatsDListening {
    /// Creates a signal that isn't raised.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if the DogStatsD source accepts traffic.
    #[cfg(test)]
    pub(crate) fn is_listening(&self) -> bool {
        *self.state.borrow()
    }

    /// Returns a future that completes when the DogStatsD source accepts traffic.
    ///
    /// The future completes immediately if the source already accepts traffic. If the source never accepts traffic,
    /// the future never completes.
    pub fn wait(&self) -> impl Future<Output = ()> + Send + 'static {
        // The future holds its own reference to the sender, so the channel stays open while the future waits.
        let state = Arc::clone(&self.state);
        async move {
            let mut receiver = state.subscribe();
            let _ = receiver.wait_for(|listening| *listening).await;
        }
    }

    /// Raises the signal.
    pub(crate) fn mark_listening(&self) {
        self.state.send_replace(true);
    }

    /// Raises the signal, for tests of components that wait on it.
    #[cfg(any(test, feature = "test-util"))]
    pub fn mark_listening_for_test(&self) {
        self.mark_listening();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn wait_completes_only_after_the_signal_is_raised() {
        let listening = DogStatsDListening::new();
        assert!(!listening.is_listening());

        let pending = listening.wait();
        tokio::pin!(pending);
        assert!(timeout(Duration::from_millis(50), &mut pending).await.is_err());

        listening.clone().mark_listening();
        assert!(listening.is_listening());
        timeout(Duration::from_secs(5), pending)
            .await
            .expect("the wait should complete once the signal is raised");

        // A wait that starts after the signal is raised completes immediately.
        timeout(Duration::from_secs(5), listening.wait())
            .await
            .expect("the signal should stay raised");
    }
}
