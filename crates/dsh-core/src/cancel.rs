//! Cooperative cancellation token shared by the loop, providers, and tools.

use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    inner: CancellationToken,
    /// Human-readable cancellation cause.
    cause: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self, cause: impl Into<String>) {
        let mut guard = self.cause.lock().unwrap();
        if !self.inner.is_cancelled() {
            *guard = Some(cause.into());
        }
        drop(guard);
        self.inner.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    pub fn cause(&self) -> Option<String> {
        self.cause.lock().unwrap().clone()
    }

    pub fn child(&self) -> Self {
        Self {
            inner: self.inner.child_token(),
            cause: self.cause.clone(),
        }
    }

    pub async fn cancelled(&self) {
        self.inner.cancelled().await
    }

    /// Resolve when cancelled; never resolves otherwise.
    pub async fn cancelled_owned(&self) {
        self.inner.cancelled().await
    }
}
