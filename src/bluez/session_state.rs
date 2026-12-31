use super::peripheral::DiscoveredServices;
use crate::{Error, Result};
use bluez_async::{
    AdapterEvent, AdapterId, BluetoothEvent, CharacteristicId, DescriptorId, DeviceEvent, DeviceId,
};
use futures::stream::{Stream, StreamExt};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock, Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::AbortHandle;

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

type ReadLocks = HashMap<ReadKey, Weak<tokio::sync::Mutex<()>>>;

#[derive(Debug, Default)]
struct DeviceConnectState {
    waiters: usize,
    initiated_connect: bool,
    connect_generation: u64,
    next_withdrawal_id: u64,
    pending_withdrawal: Option<(u64, watch::Receiver<bool>)>,
}

struct ConnectGuard<D, DFut>
where
    D: FnOnce() -> DFut + Send,
    DFut: Future<Output = ()> + Send + 'static,
{
    state: Arc<Mutex<DeviceConnectState>>,
    start_disconnect: Option<D>,
    active: bool,
}

impl<D, DFut> ConnectGuard<D, DFut>
where
    D: FnOnce() -> DFut + Send,
    DFut: Future<Output = ()> + Send + 'static,
{
    fn mark_succeeded(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut guard = self.state.lock().unwrap();
        guard.waiters = guard.waiters.saturating_sub(1);
        guard.initiated_connect = false;
    }

    fn finish_failed(&mut self) -> Option<watch::Receiver<bool>> {
        if !self.active {
            return None;
        }
        self.active = false;
        let mut guard = self.state.lock().unwrap();
        guard.waiters = guard.waiters.saturating_sub(1);
        if guard.waiters == 0 && guard.initiated_connect {
            guard.initiated_connect = false;
            guard.next_withdrawal_id += 1;
            let withdrawal_id = guard.next_withdrawal_id;
            let (tx, rx) = watch::channel(false);
            guard.pending_withdrawal = Some((withdrawal_id, rx.clone()));
            let state = self.state.clone();
            let disconnect_fut = (self.start_disconnect.take().expect("called once"))();
            drop(guard);

            tokio::spawn(async move {
                struct WithdrawalCleanup {
                    state: Arc<Mutex<DeviceConnectState>>,
                    withdrawal_id: u64,
                    tx: watch::Sender<bool>,
                }

                impl Drop for WithdrawalCleanup {
                    fn drop(&mut self) {
                        if let Ok(mut guard) = self.state.lock()
                            && guard
                                .pending_withdrawal
                                .as_ref()
                                .is_some_and(|(id, _)| *id == self.withdrawal_id)
                        {
                            guard.pending_withdrawal = None;
                        }
                        let _ = self.tx.send(true);
                    }
                }

                let _cleanup = WithdrawalCleanup {
                    state,
                    withdrawal_id,
                    tx,
                };
                disconnect_fut.await;
            });

            Some(rx)
        } else {
            None
        }
    }
}

impl<D, DFut> Drop for ConnectGuard<D, DFut>
where
    D: FnOnce() -> DFut + Send,
    DFut: Future<Output = ()> + Send + 'static,
{
    fn drop(&mut self) {
        let _ = self.finish_failed();
    }
}

#[derive(Debug)]
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type DiscoveredServicesMap = Mutex<HashMap<DeviceId, Weak<RwLock<DiscoveredServices>>>>;

fn invalidate_device_services(services_map: &DiscoveredServicesMap, device: &DeviceId) {
    let services = {
        let map = services_map.lock().unwrap();
        map.get(device).and_then(Weak::upgrade)
    };
    if let Some(services) = services {
        match services.write() {
            Ok(mut guard) => guard.clear(),
            Err(poisoned) => poisoned.into_inner().clear(),
        }
    }
}

fn invalidate_adapter_services(services_map: &DiscoveredServicesMap, adapter: &AdapterId) {
    let matching: Vec<Arc<RwLock<DiscoveredServices>>> = {
        let map = services_map.lock().unwrap();
        map.iter()
            .filter(|(device_id, _)| device_id.adapter() == *adapter)
            .filter_map(|(_, weak)| weak.upgrade())
            .collect()
    };
    for services in matching {
        match services.write() {
            Ok(mut guard) => guard.clear(),
            Err(poisoned) => poisoned.into_inner().clear(),
        }
    }
}

/// Shared per-`Manager` BlueZ session coordination state.
#[derive(Clone, Debug)]
pub(crate) struct SessionState {
    descriptor_lookup_semaphore: Arc<Semaphore>,
    session_read_semaphore: Arc<Semaphore>,
    device_read_semaphores: Arc<Mutex<HashMap<DeviceId, Weak<Semaphore>>>>,
    read_locks: Arc<Mutex<ReadLocks>>,
    connect_states: Arc<Mutex<HashMap<DeviceId, Weak<Mutex<DeviceConnectState>>>>>,
    discovered_services: Arc<DiscoveredServicesMap>,
    link_loss_watcher: Option<Arc<AbortOnDrop>>,
}

impl SessionState {
    pub(crate) fn new() -> Self {
        Self {
            descriptor_lookup_semaphore: Arc::new(Semaphore::new(MAX_SESSION_DESCRIPTOR_LOOKUPS)),
            session_read_semaphore: Arc::new(Semaphore::new(MAX_SESSION_CONCURRENT_READS)),
            device_read_semaphores: Arc::new(Mutex::new(HashMap::new())),
            read_locks: Arc::new(Mutex::new(HashMap::new())),
            connect_states: Arc::new(Mutex::new(HashMap::new())),
            discovered_services: Arc::new(Mutex::new(HashMap::new())),
            link_loss_watcher: None,
        }
    }

    /// Creates a `SessionState` backed by an eager background task that invalidates shared
    /// discovery caches on BlueZ link loss (`DeviceEvent::Connected { connected: false }`) and
    /// adapter power-off (`AdapterEvent::Powered { powered: false }`), even when the application
    /// is not polling `Adapter::events()`.
    ///
    /// The background task holds only a `Weak` reference to the discovery map and is aborted once
    /// the last `SessionState` clone (`Manager`, `Adapter`, `Peripheral`, or notification stream)
    /// is dropped.
    pub(crate) fn spawn_link_loss_watcher<S>(events: S) -> Self
    where
        S: Stream<Item = BluetoothEvent> + Send + 'static,
    {
        let mut state = Self::new();
        let weak_services = Arc::downgrade(&state.discovered_services);
        let handle = tokio::spawn(async move {
            let mut events = std::pin::pin!(events);
            while let Some(event) = events.next().await {
                match event {
                    BluetoothEvent::Device {
                        id,
                        event: DeviceEvent::Connected { connected: false },
                    } => {
                        let Some(services_map) = weak_services.upgrade() else {
                            break;
                        };
                        invalidate_device_services(&services_map, &id);
                    }
                    BluetoothEvent::Adapter {
                        id,
                        event: AdapterEvent::Powered { powered: false },
                    } => {
                        let Some(services_map) = weak_services.upgrade() else {
                            break;
                        };
                        invalidate_adapter_services(&services_map, &id);
                    }
                    _ => {}
                }
            }
        });
        state.link_loss_watcher = Some(Arc::new(AbortOnDrop(handle.abort_handle())));
        state
    }

    /// Returns the shared GATT discovery cache for `device`, ensuring that `disconnect()`,
    /// fresh `connect()`, and `discover_services()` invalidate or refresh object paths across all
    /// `Peripheral` handles and notification streams for that device within the same `Manager`.
    pub(super) fn discovered_services(&self, device: &DeviceId) -> Arc<RwLock<DiscoveredServices>> {
        let mut services_map = self.discovered_services.lock().unwrap();
        if let Some(existing) = services_map.get(device).and_then(Weak::upgrade) {
            return existing;
        }
        services_map.retain(|_, weak| weak.strong_count() > 0);
        let services = Arc::new(RwLock::new(DiscoveredServices::default()));
        services_map.insert(device.clone(), Arc::downgrade(&services));
        services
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

    fn device_connect_state(&self, device: &DeviceId) -> Arc<Mutex<DeviceConnectState>> {
        let mut states = self.connect_states.lock().unwrap();
        if let Some(existing) = states.get(device).and_then(Weak::upgrade) {
            return existing;
        }
        states.retain(|_, weak| weak.strong_count() > 0);
        let state = Arc::new(Mutex::new(DeviceConnectState::default()));
        states.insert(device.clone(), Arc::downgrade(&state));
        state
    }

    /// Coordinates per-device `connect()` attempts so that cancelling or failing the last
    /// caller of a freshly initiated connection withdraws it via `start_disconnect`, while
    /// preserving already-connected links, concurrent waiters, and immediate retries.
    pub(crate) async fn connect_coordinated<IC, ICFut, F, C, CFut, D, DFut>(
        &self,
        device: &DeviceId,
        mut is_connected: IC,
        mut on_fresh_connect: F,
        start_connect: C,
        start_disconnect: D,
    ) -> Result<()>
    where
        IC: FnMut() -> ICFut,
        ICFut: Future<Output = Result<bool>> + Send,
        F: FnMut() -> Result<()>,
        C: FnOnce() -> CFut,
        CFut: Future<Output = Result<()>> + Send,
        D: FnOnce() -> DFut + Send,
        DFut: Future<Output = ()> + Send + 'static,
    {
        let state = self.device_connect_state(device);

        loop {
            let (pending_withdrawal, connect_generation) = {
                let mut guard = state.lock().unwrap();
                if let Some((_, rx)) = &guard.pending_withdrawal {
                    (Some(rx.clone()), guard.connect_generation)
                } else if guard.waiters > 0 {
                    guard.waiters += 1;
                    break;
                } else {
                    (None, guard.connect_generation)
                }
            };

            if let Some(mut rx) = pending_withdrawal {
                let _ = rx.wait_for(|&done| done).await;
                continue;
            }

            let already_connected = is_connected().await?;

            let mut guard = state.lock().unwrap();
            if guard.pending_withdrawal.is_some() {
                continue;
            }
            if guard.waiters > 0 {
                guard.waiters += 1;
                break;
            }
            // Another connect attempt started (and may have completed and populated the discovery
            // cache) while we were awaiting `is_connected()`. Re-check live connection state so a
            // stale `false` cannot clear a peer's fresh discovery or arm withdrawal disconnect.
            if guard.connect_generation != connect_generation {
                continue;
            }
            if !already_connected {
                on_fresh_connect()?;
                guard.initiated_connect = true;
            }
            guard.connect_generation = guard.connect_generation.wrapping_add(1);
            guard.waiters = 1;
            break;
        }

        let mut connect_guard = ConnectGuard {
            state,
            start_disconnect: Some(start_disconnect),
            active: true,
        };

        match start_connect().await {
            Ok(()) => {
                connect_guard.mark_succeeded();
                Ok(())
            }
            Err(err) => {
                if let Some(mut rx) = connect_guard.finish_failed() {
                    let _ = rx.wait_for(|&done| done).await;
                }
                Err(err)
            }
        }
    }

    /// Reads can have side effects. Serialize them per attribute without sharing results.
    pub(crate) async fn read_serialized<F, Fut>(
        &self,
        device: &DeviceId,
        key: ReadKey,
        start_read: F,
    ) -> Result<Vec<u8>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        let lock = {
            let mut locks = self.read_locks.lock().unwrap();
            if let Some(existing) = locks.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                locks.retain(|_, weak| weak.strong_count() > 0);
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        let attribute_guard = lock.lock_owned().await;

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

        // A dropped caller must not release capacity while D-Bus still owes a reply.
        let read = start_read();
        tokio::spawn(async move {
            let _guards = (attribute_guard, device_permit, session_permit);
            read.await
        })
        .await
        .map_err(|err| Error::RuntimeError(format!("GATT read task failed: {err}")))?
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
    async fn concurrent_reads_of_same_key_are_serialized_with_independent_results() {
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
            s1.read_serialized(&d1, k1, || {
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

        let second = state.read_serialized(&device_id, key, || {
            call_count.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![0x00]) }
        });
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
        release.notify_one();

        assert_eq!(h1.await.unwrap().unwrap(), vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(second.await.unwrap(), vec![0x00]);
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retry_after_dropped_reader_waits_for_completion_then_reads_again() {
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
            state.read_serialized(&device_id, key.clone(), || {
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

        let retry = state.read_serialized(&device_id, key, || {
            call_count.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![99]) }
        });
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.session_read_semaphore.available_permits(),
            MAX_SESSION_CONCURRENT_READS - 1
        );
        release.notify_one();
        assert_eq!(retry.await.unwrap(), vec![99]);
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
                s.read_serialized(&d, ReadKey::Characteristic(char_id), || async move {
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
            state.read_serialized(&fast_device, ReadKey::Characteristic(fast_char), || async {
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

    #[tokio::test]
    async fn dropping_sole_connect_triggers_withdrawal_disconnect() {
        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_01", 1)
            .service()
            .device();

        let connect_started = Arc::new(Notify::new());
        let disconnect_called = Arc::new(Notify::new());
        let disconnect_count = Arc::new(AtomicUsize::new(0));

        let s = state.clone();
        let d = device_id.clone();
        let started = connect_started.clone();
        let dc_notify = disconnect_called.clone();
        let dc_count = disconnect_count.clone();
        let handle = tokio::spawn(async move {
            let _ = s
                .connect_coordinated(
                    &d,
                    || async { Ok(false) },
                    || Ok(()),
                    || async move {
                        started.notify_one();
                        futures::future::pending::<Result<()>>().await
                    },
                    move || async move {
                        dc_count.fetch_add(1, Ordering::SeqCst);
                        dc_notify.notify_one();
                    },
                )
                .await;
        });

        connect_started.notified().await;
        handle.abort();
        let _ = handle.await;

        tokio::time::timeout(Duration::from_millis(200), disconnect_called.notified())
            .await
            .expect("withdrawal disconnect should run when sole connect is dropped");
        assert_eq!(disconnect_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dropping_one_of_two_concurrent_connect_waiters_does_not_disconnect() {
        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_02", 1)
            .service()
            .device();

        let first_started = Arc::new(Notify::new());
        let second_started = Arc::new(Notify::new());
        let second_release = Arc::new(Notify::new());
        let disconnect_count = Arc::new(AtomicUsize::new(0));

        let s1 = state.clone();
        let d1 = device_id.clone();
        let started1 = first_started.clone();
        let dc1 = disconnect_count.clone();
        let first = tokio::spawn(async move {
            let _ = s1
                .connect_coordinated(
                    &d1,
                    || async { Ok(false) },
                    || Ok(()),
                    || async move {
                        started1.notify_one();
                        futures::future::pending::<Result<()>>().await
                    },
                    move || async move {
                        dc1.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await;
        });

        first_started.notified().await;

        let s2 = state.clone();
        let d2 = device_id.clone();
        let started2 = second_started.clone();
        let release2 = second_release.clone();
        let dc2 = disconnect_count.clone();
        let second = tokio::spawn(async move {
            s2.connect_coordinated(
                &d2,
                || async { Ok(false) },
                || Ok(()),
                || async move {
                    started2.notify_one();
                    release2.notified().await;
                    Ok(())
                },
                move || async move {
                    dc2.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await
        });

        second_started.notified().await;
        // Abort the first waiter while the second is still active.
        first.abort();
        let _ = first.await;
        tokio::task::yield_now().await;
        assert_eq!(disconnect_count.load(Ordering::SeqCst), 0);

        second_release.notify_one();
        second.await.unwrap().unwrap();
        assert_eq!(disconnect_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn immediate_retry_waits_for_withdrawal_disconnect_to_finish() {
        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_03", 1)
            .service()
            .device();

        let connect_started = Arc::new(Notify::new());
        let disconnect_started = Arc::new(Notify::new());
        let disconnect_release = Arc::new(Notify::new());
        let retry_connect_started = Arc::new(AtomicUsize::new(0));
        let disconnect_finished = Arc::new(AtomicUsize::new(0));

        let s1 = state.clone();
        let d1 = device_id.clone();
        let c_started = connect_started.clone();
        let dc_started = disconnect_started.clone();
        let dc_release = disconnect_release.clone();
        let dc_finished = disconnect_finished.clone();
        let first = tokio::spawn(async move {
            let _ = s1
                .connect_coordinated(
                    &d1,
                    || async { Ok(false) },
                    || Ok(()),
                    || async move {
                        c_started.notify_one();
                        futures::future::pending::<Result<()>>().await
                    },
                    move || async move {
                        dc_started.notify_one();
                        dc_release.notified().await;
                        dc_finished.store(1, Ordering::SeqCst);
                    },
                )
                .await;
        });

        connect_started.notified().await;
        first.abort();
        let _ = first.await;

        disconnect_started.notified().await;

        let retry_state = state.clone();
        let retry_device = device_id.clone();
        let retry_started = retry_connect_started.clone();
        let dc_finished_check = disconnect_finished.clone();
        let retry = tokio::spawn(async move {
            retry_state
                .connect_coordinated(
                    &retry_device,
                    || async { Ok(false) },
                    || Ok(()),
                    || async move {
                        assert_eq!(
                            dc_finished_check.load(Ordering::SeqCst),
                            1,
                            "retry connect must not start before withdrawal disconnect completes"
                        );
                        retry_started.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || async {},
                )
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(retry_connect_started.load(Ordering::SeqCst), 0);

        disconnect_release.notify_one();
        retry.await.unwrap().unwrap();
        assert_eq!(retry_connect_started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn service_discovery_timeout_triggers_withdrawal_disconnect() {
        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_04", 1)
            .service()
            .device();

        let disconnect_count = Arc::new(AtomicUsize::new(0));
        let dc = disconnect_count.clone();
        let err = state
            .connect_coordinated(
                &device_id,
                || async { Ok(false) },
                || Ok(()),
                || async { Err(bluez_async::BluetoothError::ServiceDiscoveryTimedOut.into()) },
                move || async move {
                    dc.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            bluez_async::BluetoothError::ServiceDiscoveryTimedOut.to_string()
        );
        assert_eq!(disconnect_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelling_connect_when_already_connected_does_not_disconnect() {
        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_05", 1)
            .service()
            .device();

        let connect_started = Arc::new(Notify::new());
        let fresh_cleared = Arc::new(AtomicUsize::new(0));
        let disconnect_count = Arc::new(AtomicUsize::new(0));

        let s = state.clone();
        let d = device_id.clone();
        let started = connect_started.clone();
        let cleared = fresh_cleared.clone();
        let dc = disconnect_count.clone();
        let handle = tokio::spawn(async move {
            let _ = s
                .connect_coordinated(
                    &d,
                    || async { Ok(true) },
                    || {
                        cleared.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || async move {
                        started.notify_one();
                        futures::future::pending::<Result<()>>().await
                    },
                    move || async move {
                        dc.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await;
        });

        connect_started.notified().await;
        handle.abort();
        let _ = handle.await;

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(fresh_cleared.load(Ordering::SeqCst), 0);
        assert_eq!(disconnect_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn fresh_connect_hook_completes_before_concurrent_waiter_starts_connect() {
        use std::sync::TryLockError;
        use std::sync::atomic::AtomicBool;

        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_06", 1)
            .service()
            .device();
        let connect_state = state.device_connect_state(&device_id);

        let cleared = Arc::new(AtomicUsize::new(0));
        let mutex_held_in_hook = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let s1 = state.clone();
        let d1 = device_id.clone();
        let cleared1 = cleared.clone();
        let hook_state = connect_state.clone();
        let hook_held = mutex_held_in_hook.clone();
        let started1 = started.clone();
        let release1 = release.clone();
        let initiator = tokio::spawn(async move {
            s1.connect_coordinated(
                &d1,
                || async { Ok(false) },
                || {
                    // Record directly whether the device connect mutex is held during the hook
                    // without blocking, so moving the hook outside the mutex fails cleanly instead
                    // of hanging or passing vacuously.
                    hook_held.store(
                        matches!(hook_state.try_lock(), Err(TryLockError::WouldBlock)),
                        Ordering::SeqCst,
                    );
                    cleared1.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                || async move {
                    started1.notify_one();
                    release1.notified().await;
                    Ok(())
                },
                || async {},
            )
            .await
        });

        started.notified().await;

        let waiter_saw_cleared = Arc::new(AtomicUsize::new(0));
        let cleared_check = cleared.clone();
        let saw_check = waiter_saw_cleared.clone();
        let waiter = state.connect_coordinated(
            &device_id,
            || async { Ok(false) },
            || Ok(()),
            || {
                saw_check.store(cleared_check.load(Ordering::SeqCst), Ordering::SeqCst);
                async { Ok(()) }
            },
            || async {},
        );

        let (init_res, waiter_res) = tokio::join!(
            async {
                release.notify_one();
                initiator.await.unwrap()
            },
            waiter
        );
        init_res.unwrap();
        waiter_res.unwrap();
        assert!(
            mutex_held_in_hook.load(Ordering::SeqCst),
            "on_fresh_connect() must run while holding the DeviceConnectState mutex"
        );
        assert_eq!(cleared.load(Ordering::SeqCst), 1);
        assert_eq!(waiter_saw_cleared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_connect_rechecks_is_connected_after_peer_attempt_completes() {
        use std::sync::atomic::AtomicBool;

        let state = SessionState::new();
        let device_id = characteristic_id("dev_aa_bb_cc_dd_ee_07", 1)
            .service()
            .device();

        let connected = Arc::new(AtomicBool::new(false));
        let b_checked_once = Arc::new(Notify::new());
        let b_resume_check = Arc::new(Notify::new());
        let b_check_calls = Arc::new(AtomicUsize::new(0));
        let b_fresh_clears = Arc::new(AtomicUsize::new(0));
        let b_connect_started = Arc::new(Notify::new());
        let b_disconnect_calls = Arc::new(AtomicUsize::new(0));

        // Caller B starts first and observes `is_connected() == false`, then pauses before
        // re-acquiring the DeviceConnectState lock.
        let sb = state.clone();
        let db = device_id.clone();
        let conn_b = connected.clone();
        let b_checked = b_checked_once.clone();
        let b_resume = b_resume_check.clone();
        let b_calls = b_check_calls.clone();
        let b_clears = b_fresh_clears.clone();
        let b_started = b_connect_started.clone();
        let b_dc = b_disconnect_calls.clone();
        let caller_b = tokio::spawn(async move {
            let _ = sb
                .connect_coordinated(
                    &db,
                    || {
                        let conn_b = conn_b.clone();
                        let b_checked = b_checked.clone();
                        let b_resume = b_resume.clone();
                        let call_idx = b_calls.fetch_add(1, Ordering::SeqCst);
                        async move {
                            let val = conn_b.load(Ordering::SeqCst);
                            if call_idx == 0 {
                                b_checked.notify_one();
                                b_resume.notified().await;
                            }
                            Ok(val)
                        }
                    },
                    || {
                        b_clears.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || async move {
                        b_started.notify_one();
                        futures::future::pending::<Result<()>>().await
                    },
                    move || async move {
                        b_dc.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await;
        });

        b_checked_once.notified().await;

        // While B is paused after reading `false`, Caller A connects and succeeds, setting the
        // link live (`connected = true`) and returning (`waiters` drops back to 0).
        let a_fresh_clears = Arc::new(AtomicUsize::new(0));
        let a_clears = a_fresh_clears.clone();
        let conn_a = connected.clone();
        let conn_a_connect = connected.clone();
        state
            .connect_coordinated(
                &device_id,
                || {
                    let conn_a = conn_a.clone();
                    async move { Ok(conn_a.load(Ordering::SeqCst)) }
                },
                || {
                    a_clears.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                || async move {
                    conn_a_connect.store(true, Ordering::SeqCst);
                    Ok(())
                },
                || async {},
            )
            .await
            .unwrap();
        assert_eq!(a_fresh_clears.load(Ordering::SeqCst), 1);

        // Resume Caller B: its stale `false` must be discarded because `connect_generation`
        // advanced while it was awaiting `is_connected()`, so it re-checks, sees `true`, does NOT
        // clear A's fresh cache, and cancelling B does NOT disconnect A's live link.
        b_resume_check.notify_one();
        b_connect_started.notified().await;
        caller_b.abort();
        let _ = caller_b.await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert_eq!(b_check_calls.load(Ordering::SeqCst), 2);
        assert_eq!(b_fresh_clears.load(Ordering::SeqCst), 0);
        assert_eq!(b_disconnect_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn link_loss_watcher_invalidates_shared_cache_without_polling_adapter_events() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let state = SessionState::spawn_link_loss_watcher(rx);

        let dev_a = characteristic_id("dev_11_22_33_44_55_66", 1)
            .service()
            .device();
        let dev_b = characteristic_id("dev_aa_bb_cc_dd_ee_ff", 1)
            .service()
            .device();
        let dev_other_adapter: DeviceId = serde_json::from_value(serde_json::json!({
            "object_path": "/org/bluez/hci1/dev_99_88_77_66_55_44"
        }))
        .unwrap();

        let services_a = state.discovered_services(&dev_a);
        let services_b = state.discovered_services(&dev_b);
        let services_other = state.discovered_services(&dev_other_adapter);

        assert_eq!(services_a.read().unwrap().generation(), 0);
        assert_eq!(services_b.read().unwrap().generation(), 0);
        assert_eq!(services_other.read().unwrap().generation(), 0);

        // Connected { connected: true } must not invalidate.
        tx.unbounded_send(BluetoothEvent::Device {
            id: dev_a.clone(),
            event: DeviceEvent::Connected { connected: true },
        })
        .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(services_a.read().unwrap().generation(), 0);

        // Link loss on dev_a must invalidate dev_a only, advancing its generation automatically.
        tx.unbounded_send(BluetoothEvent::Device {
            id: dev_a.clone(),
            event: DeviceEvent::Connected { connected: false },
        })
        .unwrap();
        tokio::time::timeout(Duration::from_millis(200), async {
            while services_a.read().unwrap().generation() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher should invalidate dev_a on link loss");
        assert_eq!(services_a.read().unwrap().generation(), 1);
        assert_eq!(services_b.read().unwrap().generation(), 0);
        assert_eq!(services_other.read().unwrap().generation(), 0);

        // Adapter power-off on hci0 invalidates dev_a and dev_b, leaving hci1 untouched.
        tx.unbounded_send(BluetoothEvent::Adapter {
            id: dev_a.adapter(),
            event: AdapterEvent::Powered { powered: false },
        })
        .unwrap();
        tokio::time::timeout(Duration::from_millis(200), async {
            while services_b.read().unwrap().generation() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher should invalidate hci0 devices on adapter power-off");
        assert_eq!(services_a.read().unwrap().generation(), 2);
        assert_eq!(services_b.read().unwrap().generation(), 1);
        assert_eq!(services_other.read().unwrap().generation(), 0);

        // Dropping the last SessionState aborts the watcher task and closes the event stream.
        drop(state);
        tokio::time::timeout(Duration::from_millis(200), async {
            while !tx.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dropping SessionState should abort the link-loss watcher task");
    }
}
