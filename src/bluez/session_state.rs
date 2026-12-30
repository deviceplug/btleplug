use crate::{Error, Result};
use bluez_async::{CharacteristicId, DescriptorId, DeviceId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// Maximum number of concurrent `get_descriptors()` D-Bus calls per device.
const MAX_DESCRIPTOR_LOOKUPS_PER_DEVICE: usize = 8;

/// Maximum number of concurrent `get_descriptors()` D-Bus calls across the entire `Manager`
/// session, keeping pending replies well below `dbus-daemon`'s default limit of 128 even when
/// multiple peripherals run `discover_services()` concurrently.
const MAX_SESSION_DESCRIPTOR_LOOKUPS: usize = 32;

/// Maximum number of concurrent in-flight GATT D-Bus calls (`ReadValue`, `WriteValue`,
/// `StartNotify`, `StopNotify`) per device.
const MAX_CONCURRENT_GATT_OPS_PER_DEVICE: usize = 8;

/// Maximum number of concurrent in-flight GATT D-Bus calls across the entire `Manager` session,
/// keeping total pending replies well below `dbus-daemon`'s default limit of 128 so stalled
/// operations cannot starve other peripherals or `disconnect()`.
const MAX_SESSION_CONCURRENT_GATT_OPS: usize = 64;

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

    fn cancel_before_connect(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut guard = self.state.lock().unwrap();
        guard.waiters = guard.waiters.saturating_sub(1);
        if guard.waiters == 0 {
            guard.initiated_connect = false;
        }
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

/// Shared per-`Manager` BlueZ session coordination state.
#[derive(Clone, Debug)]
pub(crate) struct SessionState {
    descriptor_lookup_semaphore: Arc<Semaphore>,
    device_descriptor_lookup_semaphores: Arc<Mutex<HashMap<DeviceId, Weak<Semaphore>>>>,
    session_gatt_semaphore: Arc<Semaphore>,
    device_gatt_semaphores: Arc<Mutex<HashMap<DeviceId, Weak<Semaphore>>>>,
    read_locks: Arc<Mutex<ReadLocks>>,
    connect_states: Arc<Mutex<HashMap<DeviceId, Weak<Mutex<DeviceConnectState>>>>>,
}

impl SessionState {
    pub(crate) fn new() -> Self {
        Self {
            descriptor_lookup_semaphore: Arc::new(Semaphore::new(MAX_SESSION_DESCRIPTOR_LOOKUPS)),
            device_descriptor_lookup_semaphores: Arc::new(Mutex::new(HashMap::new())),
            session_gatt_semaphore: Arc::new(Semaphore::new(MAX_SESSION_CONCURRENT_GATT_OPS)),
            device_gatt_semaphores: Arc::new(Mutex::new(HashMap::new())),
            read_locks: Arc::new(Mutex::new(HashMap::new())),
            connect_states: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn device_semaphore(
        semaphores: &Mutex<HashMap<DeviceId, Weak<Semaphore>>>,
        device: &DeviceId,
        permits: usize,
    ) -> Arc<Semaphore> {
        let mut semaphores = semaphores.lock().unwrap();
        if let Some(existing) = semaphores.get(device).and_then(Weak::upgrade) {
            return existing;
        }
        semaphores.retain(|_, weak| weak.strong_count() > 0);
        let semaphore = Arc::new(Semaphore::new(permits));
        semaphores.insert(device.clone(), Arc::downgrade(&semaphore));
        semaphore
    }

    async fn acquire_permits(
        per_device: &Mutex<HashMap<DeviceId, Weak<Semaphore>>>,
        per_device_limit: usize,
        session: &Arc<Semaphore>,
        device: &DeviceId,
    ) -> (OwnedSemaphorePermit, OwnedSemaphorePermit) {
        // Acquire the per-device permit before the session permit so waiting tasks for one slow
        // device cannot hold session permits and starve other devices.
        let device_permit = Self::device_semaphore(per_device, device, per_device_limit)
            .acquire_owned()
            .await
            .expect("device semaphore is never closed");
        let session_permit = session
            .clone()
            .acquire_owned()
            .await
            .expect("session semaphore is never closed");
        (device_permit, session_permit)
    }

    async fn run_bounded<T, F, Fut>(
        per_device: &Mutex<HashMap<DeviceId, Weak<Semaphore>>>,
        per_device_limit: usize,
        session: &Arc<Semaphore>,
        device: &DeviceId,
        task_label: &'static str,
        start_op: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let (device_permit, session_permit) =
            Self::acquire_permits(per_device, per_device_limit, session, device).await;

        // A dropped caller must not release capacity while D-Bus still owes a reply.
        let op = start_op();
        tokio::spawn(async move {
            let _guards = (device_permit, session_permit);
            op.await
        })
        .await
        .map_err(|err| Error::RuntimeError(format!("{task_label} task failed: {err}")))?
    }

    /// Bounds concurrent `get_descriptors()` D-Bus calls per device and across the `Manager`
    /// session, retaining permits until the underlying D-Bus call finishes even if the caller
    /// future is cancelled or timed out.
    pub(crate) async fn lookup_descriptors<T, F, Fut>(
        &self,
        device: &DeviceId,
        start_lookup: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        Self::run_bounded(
            &self.device_descriptor_lookup_semaphores,
            MAX_DESCRIPTOR_LOOKUPS_PER_DEVICE,
            &self.descriptor_lookup_semaphore,
            device,
            "GATT descriptor lookup",
            start_lookup,
        )
        .await
    }

    /// Bounds concurrent GATT D-Bus operations (`WriteValue`, `StartNotify`, `StopNotify`) per
    /// device and across the `Manager` session, retaining permits until the D-Bus call finishes
    /// even if the caller future is dropped.
    pub(crate) async fn run_gatt_op<T, F, Fut>(&self, device: &DeviceId, start_op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        Self::run_bounded(
            &self.device_gatt_semaphores,
            MAX_CONCURRENT_GATT_OPS_PER_DEVICE,
            &self.session_gatt_semaphore,
            device,
            "GATT operation",
            start_op,
        )
        .await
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

        let is_fresh_connect = loop {
            let pending_withdrawal = {
                let mut guard = state.lock().unwrap();
                if let Some((_, rx)) = &guard.pending_withdrawal {
                    Some(rx.clone())
                } else if guard.waiters > 0 {
                    guard.waiters += 1;
                    break false;
                } else {
                    None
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
                break false;
            }
            guard.waiters = 1;
            if !already_connected {
                guard.initiated_connect = true;
                break true;
            }
            break false;
        };

        let mut connect_guard = ConnectGuard {
            state,
            start_disconnect: Some(start_disconnect),
            active: true,
        };

        if is_fresh_connect && let Err(err) = on_fresh_connect() {
            connect_guard.cancel_before_connect();
            return Err(err);
        }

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

        let (device_permit, session_permit) = Self::acquire_permits(
            &self.device_gatt_semaphores,
            MAX_CONCURRENT_GATT_OPS_PER_DEVICE,
            &self.session_gatt_semaphore,
            device,
        )
        .await;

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
        let (release_tx, release_rx) = watch::channel(false);
        let started = Arc::new(AtomicUsize::new(0));
        let all_started = Arc::new(Notify::new());

        let devices_needed = MAX_SESSION_DESCRIPTOR_LOOKUPS / MAX_DESCRIPTOR_LOOKUPS_PER_DEVICE;
        let mut handles = Vec::with_capacity(MAX_SESSION_DESCRIPTOR_LOOKUPS);
        for d in 0..devices_needed {
            let device = characteristic_id(&format!("dev_00_00_00_00_00_{d:02x}"), 0)
                .service()
                .device();
            for _ in 0..MAX_DESCRIPTOR_LOOKUPS_PER_DEVICE {
                let s = state.clone();
                let dev = device.clone();
                let mut rx = release_rx.clone();
                let started = started.clone();
                let all_started = all_started.clone();
                handles.push(tokio::spawn(async move {
                    s.lookup_descriptors(&dev, || async move {
                        if started.fetch_add(1, Ordering::SeqCst) + 1
                            == MAX_SESSION_DESCRIPTOR_LOOKUPS
                        {
                            all_started.notify_one();
                        }
                        let _ = rx.wait_for(|&released| released).await;
                        Ok(())
                    })
                    .await
                }));
            }
        }

        all_started.notified().await;
        assert_eq!(state.descriptor_lookup_semaphore.available_permits(), 0);

        let extra_device = characteristic_id("dev_00_00_00_00_00_ff", 0)
            .service()
            .device();
        let extra = state.lookup_descriptors(&extra_device, || async { Ok(()) });
        tokio::pin!(extra);
        assert!(futures::poll!(&mut extra).is_pending());

        release_tx.send(true).unwrap();
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
        extra.await.unwrap();
        assert_eq!(
            state.descriptor_lookup_semaphore.available_permits(),
            MAX_SESSION_DESCRIPTOR_LOOKUPS
        );
    }

    #[tokio::test]
    async fn dropped_descriptor_lookup_retains_permits_until_dbus_call_completes() {
        let state = SessionState::new();
        let device = characteristic_id("dev_11_22_33_44_55_66", 1)
            .service()
            .device();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let started1 = started.clone();
        let release1 = release.clone();
        let timed_out = tokio::time::timeout(
            Duration::from_millis(20),
            state.lookup_descriptors(&device, || async move {
                started1.notify_one();
                release1.notified().await;
                Ok(())
            }),
        )
        .await;
        assert!(timed_out.is_err());

        assert_eq!(
            state.descriptor_lookup_semaphore.available_permits(),
            MAX_SESSION_DESCRIPTOR_LOOKUPS - 1,
            "dropped descriptor lookup must retain its session permit while D-Bus owes a reply"
        );

        release.notify_one();
        tokio::time::timeout(Duration::from_millis(200), async {
            while state.descriptor_lookup_semaphore.available_permits()
                != MAX_SESSION_DESCRIPTOR_LOOKUPS
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("permit should be released once the underlying D-Bus call finishes");
    }

    #[tokio::test]
    async fn dropped_gatt_op_retains_permits_and_caps_slow_device_without_starving_others() {
        let state = SessionState::new();
        let slow_device = characteristic_id("dev_33_33_33_33_33_33", 0)
            .service()
            .device();
        let fast_device = characteristic_id("dev_44_44_44_44_44_44", 0)
            .service()
            .device();

        let (release_tx, release_rx) = watch::channel(false);
        for _ in 0..MAX_CONCURRENT_GATT_OPS_PER_DEVICE {
            let mut rx = release_rx.clone();
            let started = Arc::new(Notify::new());
            let started_inner = started.clone();
            let mut fut = Box::pin(state.run_gatt_op(&slow_device, || async move {
                started_inner.notify_one();
                let _ = rx.wait_for(|&released| released).await;
                Ok(())
            }));
            tokio::select! {
                _ = &mut fut => unreachable!("pending op should not finish before release"),
                _ = started.notified() => {}
            }
            drop(fut);
        }

        assert_eq!(
            state.session_gatt_semaphore.available_permits(),
            MAX_SESSION_CONCURRENT_GATT_OPS - MAX_CONCURRENT_GATT_OPS_PER_DEVICE,
            "dropped GATT ops must retain permits while D-Bus replies remain outstanding"
        );

        // A slow device at its per-device cap must wait before taking more session permits.
        let blocked = state.run_gatt_op(&slow_device, || async { Ok(()) });
        tokio::pin!(blocked);
        assert!(futures::poll!(&mut blocked).is_pending());

        // Another device must still execute immediately.
        tokio::time::timeout(
            Duration::from_millis(100),
            state.run_gatt_op(&fast_device, || async { Ok(()) }),
        )
        .await
        .expect("fast device should not be starved by slow device's dropped GATT ops")
        .unwrap();

        release_tx.send(true).unwrap();
        blocked.await.unwrap();
        tokio::time::timeout(Duration::from_millis(200), async {
            while state.session_gatt_semaphore.available_permits()
                != MAX_SESSION_CONCURRENT_GATT_OPS
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all GATT permits should return once D-Bus replies complete");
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
            state.session_gatt_semaphore.available_permits(),
            MAX_SESSION_CONCURRENT_GATT_OPS - 1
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

        let total_slow = MAX_CONCURRENT_GATT_OPS_PER_DEVICE + 4;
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
                        == MAX_CONCURRENT_GATT_OPS_PER_DEVICE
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
            MAX_CONCURRENT_GATT_OPS_PER_DEVICE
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
            MAX_CONCURRENT_GATT_OPS_PER_DEVICE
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
}
