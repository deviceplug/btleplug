use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Maximum number of concurrent `get_descriptors()` D-Bus calls across the entire `Manager`
/// session, keeping pending replies well below `dbus-daemon`'s default limit of 128 even when
/// multiple peripherals run `discover_services()` concurrently.
const MAX_SESSION_DESCRIPTOR_LOOKUPS: usize = 32;

/// Shared per-`Manager` BlueZ session coordination state.
#[derive(Clone, Debug)]
pub(crate) struct SessionState {
    descriptor_lookup_semaphore: Arc<Semaphore>,
}

impl SessionState {
    pub(crate) fn new() -> Self {
        Self {
            descriptor_lookup_semaphore: Arc::new(Semaphore::new(MAX_SESSION_DESCRIPTOR_LOOKUPS)),
        }
    }

    pub(crate) async fn acquire_descriptor_lookup_permit(&self) -> OwnedSemaphorePermit {
        self.descriptor_lookup_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("descriptor lookup semaphore is never closed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn descriptor_lookup_semaphore_bounds_session_concurrency() {
        let state = SessionState::new();
        let mut permits = Vec::with_capacity(MAX_SESSION_DESCRIPTOR_LOOKUPS);
        for _ in 0..MAX_SESSION_DESCRIPTOR_LOOKUPS {
            permits.push(state.acquire_descriptor_lookup_permit().await);
        }
        assert_eq!(state.descriptor_lookup_semaphore.available_permits(), 0);

        permits.pop();
        assert_eq!(state.descriptor_lookup_semaphore.available_permits(), 1);
        let _extra = state.acquire_descriptor_lookup_permit().await;
        assert_eq!(state.descriptor_lookup_semaphore.available_permits(), 0);
    }
}
