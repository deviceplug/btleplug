use crate::{Error, Result};
use bluez_async::{CharacteristicId, DescriptorId, DeviceId};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// Maximum number of concurrent `get_descriptors()` D-Bus calls across the entire `Manager`
/// session, keeping pending replies well below `dbus-daemon`'s default limit of 128 even when
/// multiple peripherals run `discover_services()` concurrently.
const MAX_SESSION_DESCRIPTOR_LOOKUPS: usize = 32;

/// Maximum number of concurrent in-flight D-Bus read calls (`ReadValue`) per device.
const MAX_CONCURRENT_READS_PER_DEVICE: usize = 8;

/// Maximum number of concurrent in-flight D-Bus read calls (`ReadValue`) across the entire
/// `Manager` session, keeping total pending replies well below `dbus-daemon`'s default limit of
/// 128 so stalled reads cannot starve other peripherals or `disconnect()`.
const MAX_SESSION_CONCURRENT_READS: usize = 64;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ReadKey {
    Characteristic(CharacteristicId),
    Descriptor(DescriptorId),
}

#[derive(Clone, Debug)]
struct SharedError(Arc<Error>);

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

type SharedReadResult = std::result::Result<Vec<u8>, SharedError>;
type InFlightReads = HashMap<ReadKey, watch::Receiver<Option<SharedReadResult>>>;

/// Shared per-`Manager` BlueZ session coordination state.
#[derive(Clone, Debug)]
pub(crate) struct SessionState {
    descriptor_lookup_semaphore: Arc<Semaphore>,
    session_read_semaphore: Arc<Semaphore>,
    device_read_semaphores: Arc<Mutex<HashMap<DeviceId, Weak<Semaphore>>>>,
    in_flight_reads: Arc<Mutex<InFlightReads>>,
}

impl SessionState {
    pub(crate) fn new() -> Self {
        Self {
            descriptor_lookup_semaphore: Arc::new(Semaphore::new(MAX_SESSION_DESCRIPTOR_LOOKUPS)),
            session_read_semaphore: Arc::new(Semaphore::new(MAX_SESSION_CONCURRENT_READS)),
            device_read_semaphores: Arc::new(Mutex::new(HashMap::new())),
            in_flight_reads: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn acquire_descriptor_lookup_permit(&self) -> OwnedSemaphorePermit {
        self.descriptor_lookup_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("descriptor lookup semaphore is never closed")
    }

    fn device_read_semaphore(&self, device: &DeviceId) -> Arc<Semaphore> {
        let mut semaphores = self.device_read_semaphores.lock().unwrap();
        if let Some(existing) = semaphores.get(device).and_then(Weak::upgrade) {
            return existing;
        }
        semaphores.retain(|_, weak| weak.strong_count() > 0);
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_READS_PER_DEVICE));
        semaphores.insert(device.clone(), Arc::downgrade(&semaphore));
        semaphore
    }

    /// Executes a GATT characteristic or descriptor read with single-flight coalescing per
    /// `ReadKey` and bounded in-flight concurrency per device and per session.
    ///
    /// If a read for the same `ReadKey` is already in flight, this awaits the shared result
    /// without issuing a duplicate D-Bus call. Otherwise it acquires a per-device permit before a
    /// session-wide permit (so one stalled device can hold at most
    /// `MAX_CONCURRENT_READS_PER_DEVICE` session slots) and runs the read in a detached task that
    /// retains the permits until D-Bus replies, even if the caller's future is dropped.
    pub(crate) async fn read_coalesced<F, Fut>(
        &self,
        device: &DeviceId,
        key: ReadKey,
        start_read: F,
    ) -> Result<Vec<u8>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        let existing = self.in_flight_reads.lock().unwrap().get(&key).cloned();
        if let Some(existing_rx) = existing {
            return await_shared_read(existing_rx).await;
        }

        // Acquire the per-device permit before the session permit so waiting tasks for one slow
        // device cannot hold session permits and starve other devices.
        let device_permit = self
            .device_read_semaphore(device)
            .acquire_owned()
            .await
            .expect("device read semaphore is never closed");
        let session_permit = self
            .session_read_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("session read semaphore is never closed");

        let rx = {
            let mut in_flight = self.in_flight_reads.lock().unwrap();
            if let Some(existing_rx) = in_flight.get(&key) {
                drop(session_permit);
                drop(device_permit);
                existing_rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                in_flight.insert(key.clone(), rx.clone());
                let fut = start_read();
                let in_flight_map = self.in_flight_reads.clone();
                let task_key = key;
                tokio::spawn(async move {
                    struct CleanupGuard {
                        map: Arc<Mutex<InFlightReads>>,
                        key: ReadKey,
                        _device_permit: OwnedSemaphorePermit,
                        _session_permit: OwnedSemaphorePermit,
                    }

                    impl Drop for CleanupGuard {
                        fn drop(&mut self) {
                            if let Ok(mut map) = self.map.lock() {
                                map.remove(&self.key);
                            }
                        }
                    }

                    let guard = CleanupGuard {
                        map: in_flight_map,
                        key: task_key,
                        _device_permit: device_permit,
                        _session_permit: session_permit,
                    };

                    let result = fut.await.map_err(|err| SharedError(Arc::new(err)));
                    drop(guard);
                    let _ = tx.send(Some(result));
                });
                rx
            }
        };

        await_shared_read(rx).await
    }
}

async fn await_shared_read(mut rx: watch::Receiver<Option<SharedReadResult>>) -> Result<Vec<u8>> {
    loop {
        if let Some(result) = rx.borrow_and_update().clone() {
            return result.map_err(|err| Error::Other(Box::new(err)));
        }
        if rx.changed().await.is_err() {
            return Err(Error::RuntimeError(
                "in-flight read task terminated unexpectedly".to_string(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    fn characteristic_id(device: &str, handle: u16) -> CharacteristicId {
        let path = format!("/org/bluez/hci0/{device}/service0010/char{handle:04x}");
        serde_json::from_value(serde_json::json!({ "object_path": path })).unwrap()
    }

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

    #[tokio::test]
    async fn concurrent_reads_of_same_key_coalesce_into_single_call() {
        let state = SessionState::new();
        let char_id = characteristic_id("dev_11_22_33_44_55_66", 1);
        let device_id = char_id.service().device();
        let key = ReadKey::Characteristic(char_id);

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let call_count = Arc::new(AtomicUsize::new(0));

        let s1 = state.clone();
        let d1 = device_id.clone();
        let k1 = key.clone();
        let started1 = started.clone();
        let release1 = release.clone();
        let calls1 = call_count.clone();
        let h1 = tokio::spawn(async move {
            s1.read_coalesced(&d1, k1, || {
                calls1.fetch_add(1, Ordering::SeqCst);
                async move {
                    started1.notify_one();
                    release1.notified().await;
                    Ok(vec![0xde, 0xad, 0xbe, 0xef])
                }
            })
            .await
        });

        started.notified().await;

        let s2 = state.clone();
        let d2 = device_id.clone();
        let k2 = key.clone();
        let calls2 = call_count.clone();
        let h2 = tokio::spawn(async move {
            s2.read_coalesced(&d2, k2, || {
                calls2.fetch_add(1, Ordering::SeqCst);
                async move { Ok(vec![0x00]) }
            })
            .await
        });

        tokio::task::yield_now().await;
        release.notify_one();

        let r1 = h1.await.unwrap().unwrap();
        let r2 = h2.await.unwrap().unwrap();
        assert_eq!(r1, vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(r2, vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_after_dropped_reader_coalesces_onto_in_flight_call() {
        let state = SessionState::new();
        let char_id = characteristic_id("dev_11_22_33_44_55_66", 2);
        let device_id = char_id.service().device();
        let key = ReadKey::Characteristic(char_id);

        let release = Arc::new(Notify::new());
        let call_count = Arc::new(AtomicUsize::new(0));

        let release1 = release.clone();
        let calls1 = call_count.clone();
        let timed_out = tokio::time::timeout(
            Duration::from_millis(20),
            state.read_coalesced(&device_id, key.clone(), || {
                calls1.fetch_add(1, Ordering::SeqCst);
                async move {
                    release1.notified().await;
                    Ok(vec![42])
                }
            }),
        )
        .await;
        assert!(timed_out.is_err());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);

        let calls2 = call_count.clone();
        let retry_state = state.clone();
        let retry_device = device_id.clone();
        let retry_key = key.clone();
        let retry = tokio::spawn(async move {
            retry_state
                .read_coalesced(&retry_device, retry_key, || {
                    calls2.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(vec![99]) }
                })
                .await
        });

        tokio::task::yield_now().await;
        release.notify_one();

        let retry_result = retry.await.unwrap().unwrap();
        assert_eq!(retry_result, vec![42]);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);

        // Once the in-flight read has finished, a new read starts a fresh underlying call.
        let fresh_result = state
            .read_coalesced(&device_id, key, || {
                call_count.fetch_add(1, Ordering::SeqCst);
                async move { Ok(vec![99]) }
            })
            .await
            .unwrap();
        assert_eq!(fresh_result, vec![99]);
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn distinct_keys_on_one_device_are_capped_without_starving_another_device() {
        let state = SessionState::new();
        let slow_char_0 = characteristic_id("dev_11_11_11_11_11_11", 0);
        let slow_device = slow_char_0.service().device();
        let fast_char = characteristic_id("dev_22_22_22_22_22_22", 0);
        let fast_device = fast_char.service().device();

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = watch::channel(false);
        let started_count = Arc::new(AtomicUsize::new(0));
        let cap_reached = Arc::new(Notify::new());

        let total_slow = MAX_CONCURRENT_READS_PER_DEVICE + 4;
        let mut handles = Vec::with_capacity(total_slow);
        for i in 0..total_slow {
            let char_id = characteristic_id("dev_11_11_11_11_11_11", i as u16);
            let s = state.clone();
            let d = slow_device.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            let mut release_rx = release_rx.clone();
            let started_count = started_count.clone();
            let cap_reached = cap_reached.clone();
            handles.push(tokio::spawn(async move {
                s.read_coalesced(&d, ReadKey::Characteristic(char_id), || async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now, Ordering::SeqCst);
                    if started_count.fetch_add(1, Ordering::SeqCst) + 1
                        == MAX_CONCURRENT_READS_PER_DEVICE
                    {
                        cap_reached.notify_one();
                    }
                    let _ = release_rx.wait_for(|&released| released).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(vec![i as u8])
                })
                .await
            }));
        }

        cap_reached.notified().await;
        tokio::task::yield_now().await;
        assert_eq!(
            active.load(Ordering::SeqCst),
            MAX_CONCURRENT_READS_PER_DEVICE
        );

        // Another device must still be able to read immediately without blocking on the slow
        // device's permits.
        let fast_res = tokio::time::timeout(
            Duration::from_millis(100),
            state.read_coalesced(&fast_device, ReadKey::Characteristic(fast_char), || async {
                Ok(vec![7])
            }),
        )
        .await
        .expect("fast device should not be starved")
        .unwrap();
        assert_eq!(fast_res, vec![7]);

        release_tx.send(true).unwrap();

        for (i, handle) in handles.into_iter().enumerate() {
            assert_eq!(handle.await.unwrap().unwrap(), vec![i as u8]);
        }
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            MAX_CONCURRENT_READS_PER_DEVICE
        );
    }
}
