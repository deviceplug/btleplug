use super::internal::{
    CoreBluetoothEvent, CoreBluetoothMessage, CoreBluetoothReply, CoreBluetoothReplyFuture,
    run_corebluetooth_thread,
};
use super::peripheral::{Peripheral, PeripheralId, WeakPeripheral};
use crate::api::{
    BDAddr, Central, CentralEvent, CentralState, Peripheral as PeripheralTrait,
    RetrievePeripheralsOptions, ScanFilter,
};
use crate::common::adapter_manager::AdapterManager;
use crate::{Error, Result};
use async_trait::async_trait;
use futures::channel::mpsc::{self, Sender};
use futures::channel::oneshot;
use futures::sink::SinkExt;
use futures::stream::{Stream, StreamExt};
use log::*;
use objc2_core_bluetooth::CBManagerState;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::task;

/// Implementation of [api::Central](crate::api::Central).
#[derive(Clone, Debug)]
pub struct Adapter {
    manager: Arc<AdapterManager<Peripheral>>,
    sender: Sender<CoreBluetoothMessage>,
    keep_alive: KeepAlive,
    scan_keep_alive: Arc<ScanKeepAlive>,
}

/// Keeps an adapter's CoreBluetooth thread running. The adapter, every
/// peripheral it hands out and the event and notification streams from them
/// hold one; the thread stops when the last is dropped.
/// The adapter's own bookkeeping (its event task and peripheral map) doesn't
/// hold one, since it lives as long as the thread does.
pub(crate) type KeepAlive = Arc<oneshot::Sender<()>>;

/// Stops scanning once every `Adapter` clone and `events()` stream has been
/// dropped, even if held `Peripheral`s or notification streams keep the
/// CoreBluetooth thread alive.
#[derive(Debug)]
struct ScanKeepAlive {
    sender: Sender<CoreBluetoothMessage>,
}

impl ScanKeepAlive {
    fn new(sender: Sender<CoreBluetoothMessage>) -> Arc<Self> {
        Arc::new(Self { sender })
    }
}

impl Drop for ScanKeepAlive {
    fn drop(&mut self) {
        if let Err(err) = self.sender.try_send(CoreBluetoothMessage::StopScanning)
            && err.is_full()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let mut sender = self.sender.clone();
            handle.spawn(async move {
                let _ = sender.send(CoreBluetoothMessage::StopScanning).await;
            });
        }
    }
}

/// Wraps a stream handed to the application so that it holds a keep-alive guard,
/// and keeps delivering items after the adapter it came from is dropped.
pub(crate) fn keep_alive_stream<T: 'static, G: Send + Unpin + 'static>(
    stream: Pin<Box<dyn Stream<Item = T> + Send>>,
    keep_alive: G,
) -> Pin<Box<dyn Stream<Item = T> + Send>> {
    Box::pin(KeepAliveStream {
        stream,
        _keep_alive: keep_alive,
    })
}

struct KeepAliveStream<T, G> {
    stream: Pin<Box<dyn Stream<Item = T> + Send>>,
    _keep_alive: G,
}

impl<T, G: Unpin> Stream for KeepAliveStream<T, G> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        self.stream.as_mut().poll_next(cx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.stream.size_hint()
    }
}

fn get_central_state(state: CBManagerState) -> CentralState {
    match state {
        CBManagerState::PoweredOn => CentralState::PoweredOn,
        CBManagerState::PoweredOff => CentralState::PoweredOff,
        _ => CentralState::Unknown,
    }
}

fn insert_detached(
    detached: &mut HashMap<PeripheralId, WeakPeripheral>,
    id: PeripheralId,
    peripheral: WeakPeripheral,
) {
    if detached.len() == detached.capacity() {
        detached.retain(|_, p| p.is_alive());
    }
    detached.insert(id, peripheral);
}

impl Adapter {
    pub(crate) async fn new() -> Result<Self> {
        let (sender, mut receiver) = mpsc::channel(256);
        let (shutdown_sender, shutdown_receiver) = oneshot::channel();
        let adapter_sender = run_corebluetooth_thread(sender, shutdown_receiver)?;
        // Since init currently blocked until the state update, we know the
        // receiver is dropped after that. We can pick it up here and make it
        // part of our event loop to update our peripherals.
        debug!("Waiting on adapter connect");
        if !matches!(
            receiver.next().await,
            Some(CoreBluetoothEvent::DidUpdateState { state: _ })
        ) {
            return Err(Error::Other(
                "Adapter failed to connect.".to_string().into(),
            ));
        }
        debug!("Adapter connected");
        let manager = Arc::new(AdapterManager::default());

        let manager_clone = manager.clone();
        let adapter_sender_clone = adapter_sender.clone();
        task::spawn(async move {
            let mut handles = HashMap::new();
            let mut detached: HashMap<PeripheralId, WeakPeripheral> = HashMap::new();
            while let Some(msg) = receiver.next().await {
                match msg {
                    CoreBluetoothEvent::DeviceDiscovered {
                        uuid,
                        local_name,
                        advertisement_name,
                        event_receiver,
                    } => {
                        let id: PeripheralId = uuid.into();
                        if manager_clone.peripheral(&id).is_none() {
                            let peripheral = match detached.remove(&id).and_then(|p| p.upgrade()) {
                                Some(peripheral) => {
                                    peripheral.reattach(
                                        local_name,
                                        advertisement_name,
                                        event_receiver,
                                    );
                                    peripheral
                                }
                                None => Peripheral::new(
                                    uuid,
                                    local_name,
                                    advertisement_name,
                                    Arc::downgrade(&manager_clone),
                                    event_receiver,
                                    adapter_sender_clone.clone(),
                                ),
                            };
                            let peripheral = manager_clone.add_peripheral(peripheral);
                            handles.insert(peripheral.id(), peripheral);
                            manager_clone.emit(CentralEvent::DeviceDiscovered(id));
                        }
                    }
                    CoreBluetoothEvent::RetrievedPeripherals {
                        peripherals,
                        future,
                    } => {
                        let mut result = Vec::with_capacity(peripherals.len());
                        for retrieved in peripherals {
                            let id = retrieved.uuid.into();
                            let peripheral = if let Some(peripheral) = handles.get(&id).cloned() {
                                peripheral.update_name(
                                    retrieved.local_name.clone(),
                                    retrieved.advertisement_name.clone(),
                                );
                                peripheral
                            } else if let Some(event_receiver) = retrieved.event_receiver {
                                let peripheral =
                                    match detached.remove(&id).and_then(|p| p.upgrade()) {
                                        Some(peripheral) => {
                                            peripheral.reattach(
                                                retrieved.local_name,
                                                retrieved.advertisement_name,
                                                event_receiver,
                                            );
                                            peripheral
                                        }
                                        None => Peripheral::new(
                                            retrieved.uuid,
                                            retrieved.local_name,
                                            retrieved.advertisement_name,
                                            Arc::downgrade(&manager_clone),
                                            event_receiver,
                                            adapter_sender_clone.clone(),
                                        ),
                                    };
                                handles.insert(id.clone(), peripheral.clone());
                                peripheral
                            } else {
                                continue;
                            };

                            let peripheral = if manager_clone.peripheral(&id).is_none() {
                                let peripheral = manager_clone.add_peripheral(peripheral);
                                manager_clone.emit(CentralEvent::DeviceDiscovered(id));
                                peripheral
                            } else {
                                peripheral
                            };
                            result.push(peripheral);
                        }
                        future
                            .lock()
                            .unwrap()
                            .set_reply(CoreBluetoothReply::Peripherals(result));
                    }
                    CoreBluetoothEvent::DeviceUpdated {
                        uuid,
                        local_name,
                        advertisement_name,
                    } => {
                        let id = uuid.into();
                        if let Some(entry) = manager_clone.peripheral_mut(&id) {
                            entry.value().update_name(local_name, advertisement_name);
                            manager_clone.emit(CentralEvent::DeviceUpdated(id));
                        }
                    }
                    CoreBluetoothEvent::DeviceConnected { uuid } => {
                        manager_clone.emit(CentralEvent::DeviceConnected(uuid.into()));
                    }
                    CoreBluetoothEvent::DeviceDisconnected { uuid } => {
                        let id: PeripheralId = uuid.into();
                        if let Some(peripheral) = handles.remove(&id) {
                            insert_detached(&mut detached, id.clone(), peripheral.downgrade());
                        }
                        manager_clone.emit(CentralEvent::DeviceDisconnected(id));
                    }
                    CoreBluetoothEvent::PeripheralsCleared { future } => {
                        manager_clone.clear_peripherals();
                        for (id, peripheral) in handles.drain() {
                            insert_detached(&mut detached, id, peripheral.downgrade());
                        }
                        future.lock().unwrap().set_reply(CoreBluetoothReply::Ok);
                    }
                    CoreBluetoothEvent::DidUpdateState { state } => {
                        let central_state = get_central_state(state);
                        manager_clone.emit(CentralEvent::StateUpdate(central_state));
                    }
                }
            }
        });

        let scan_keep_alive = ScanKeepAlive::new(adapter_sender.clone());
        Ok(Adapter {
            manager,
            sender: adapter_sender,
            keep_alive: Arc::new(shutdown_sender),
            scan_keep_alive,
        })
    }
}

#[async_trait]
impl Central for Adapter {
    type Peripheral = Peripheral;

    async fn events(&self) -> Result<Pin<Box<dyn Stream<Item = CentralEvent> + Send>>> {
        Ok(keep_alive_stream(
            self.manager.event_stream(),
            (self.keep_alive.clone(), self.scan_keep_alive.clone()),
        ))
    }

    async fn start_scan(&self, filter: ScanFilter) -> Result<()> {
        self.sender
            .to_owned()
            .send(CoreBluetoothMessage::StartScanning { filter })
            .await?;
        Ok(())
    }

    async fn stop_scan(&self) -> Result<()> {
        self.sender
            .to_owned()
            .send(CoreBluetoothMessage::StopScanning)
            .await?;
        Ok(())
    }

    async fn peripherals(&self) -> Result<Vec<Peripheral>> {
        Ok(self
            .manager
            .peripherals()
            .into_iter()
            .map(|p| p.with_keep_alive(&self.keep_alive))
            .collect())
    }

    async fn retrieve_peripherals(
        &self,
        options: RetrievePeripheralsOptions,
    ) -> Result<Vec<Peripheral>> {
        if options.identifiers.is_none() && options.services.is_none() {
            return Err(Error::NotSupported("retrieve_peripherals".to_string()));
        }
        if options.identifiers.as_ref().is_some_and(Vec::is_empty)
            && options.services.as_ref().is_none_or(Vec::is_empty)
        {
            return Ok(Vec::new());
        }
        let fut = CoreBluetoothReplyFuture::default();
        self.sender
            .to_owned()
            .send(CoreBluetoothMessage::RetrievePeripherals {
                options,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::Peripherals(peripherals) => Ok(peripherals
                .into_iter()
                .map(|p| p.with_keep_alive(&self.keep_alive))
                .collect()),
            CoreBluetoothReply::Err(msg) => Err(Error::RuntimeError(msg)),
            CoreBluetoothReply::Ok => Ok(Vec::new()),
            _ => Err(Error::RuntimeError(
                "Unexpected CoreBluetooth retrieval reply".to_string(),
            )),
        }
    }

    async fn peripheral(&self, id: &PeripheralId) -> Result<Peripheral> {
        self.manager
            .peripheral(id)
            .map(|p| p.with_keep_alive(&self.keep_alive))
            .ok_or(Error::DeviceNotFound)
    }

    async fn add_peripheral(&self, _address: &PeripheralId) -> Result<Peripheral> {
        Err(Error::NotSupported(
            "Can't add a Peripheral from a PeripheralId".to_string(),
        ))
    }

    async fn clear_peripherals(&self) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        self.sender
            .to_owned()
            .send(CoreBluetoothMessage::ClearPeripherals {
                future: fut.get_state_clone(),
            })
            .await
            .map_err(|e| Error::Other(Box::new(e)))?;
        match fut.await {
            CoreBluetoothReply::Ok => Ok(()),
            _ => Err(Error::RuntimeError(
                "Unexpected CoreBluetooth clear reply".to_string(),
            )),
        }
    }

    async fn adapter_info(&self) -> Result<String> {
        // TODO: Get information about the adapter.
        Ok("CoreBluetooth".to_string())
    }

    async fn adapter_address(&self) -> Result<Option<BDAddr>> {
        // CoreBluetooth exposes opaque UUID identities, not controller addresses.
        Ok(None)
    }

    async fn adapter_state(&self) -> Result<CentralState> {
        let fut = CoreBluetoothReplyFuture::default();
        self.sender
            .to_owned()
            .send(CoreBluetoothMessage::GetAdapterState {
                future: fut.get_state_clone(),
            })
            .await?;

        match fut.await {
            CoreBluetoothReply::AdapterState(state) => {
                let central_state = get_central_state(state);
                return Ok(central_state.clone());
            }
            _ => panic!("Shouldn't get anything but a AdapterState!"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Weak;
    use uuid::Uuid;

    #[tokio::test]
    async fn detached_map_prunes_dead_entries_on_capacity() {
        let mut detached = HashMap::new();
        let (msg_tx, _msg_rx) = mpsc::channel(1);

        let kept_uuid = Uuid::from_u128(1);
        let (_kept_ev_tx, kept_ev_rx) = mpsc::channel(1);
        let kept = Peripheral::new(
            kept_uuid,
            None,
            None,
            Weak::new(),
            kept_ev_rx,
            msg_tx.clone(),
        );
        insert_detached(&mut detached, kept_uuid.into(), kept.downgrade());

        for n in 2..=500u128 {
            let uuid = Uuid::from_u128(n);
            let (ev_tx, ev_rx) = mpsc::channel(1);
            let p = Peripheral::new(uuid, None, None, Weak::new(), ev_rx, msg_tx.clone());
            let weak = p.downgrade();
            drop(p);
            drop(ev_tx);
            // Let the spawned event loop exit so WeakPeripheral becomes dead.
            tokio::task::yield_now().await;
            insert_detached(&mut detached, uuid.into(), weak);
        }

        assert!(detached.contains_key(&kept_uuid.into()));
        assert!(
            detached.len() < 100,
            "dead detached entries accumulated: {}",
            detached.len()
        );
    }

    #[tokio::test]
    async fn scan_keep_alive_sends_stop_scanning_while_peripheral_holds_keep_alive() {
        let (msg_tx, mut msg_rx) = mpsc::channel::<CoreBluetoothMessage>(4);
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let manager = Arc::new(AdapterManager::default());
        let adapter = Adapter {
            manager: manager.clone(),
            sender: msg_tx.clone(),
            keep_alive: Arc::new(shutdown_tx),
            scan_keep_alive: ScanKeepAlive::new(msg_tx.clone()),
        };

        let uuid = Uuid::from_u128(0x1234_5678_9abc_def0);
        let (_ev_tx, ev_rx) = mpsc::channel(1);
        manager.add_peripheral(Peripheral::new(
            uuid,
            None,
            None,
            Arc::downgrade(&manager),
            ev_rx,
            msg_tx,
        ));

        let peripheral = adapter.peripheral(&uuid.into()).await.unwrap();
        let notifications = peripheral.notifications().await.unwrap();
        let events = adapter.events().await.unwrap();

        // Dropping Adapter while events() is still alive must not stop scanning yet.
        drop(adapter);
        assert!(msg_rx.try_recv().is_err());
        assert_eq!(shutdown_rx.try_recv(), Ok(None));

        // Dropping events() triggers StopScanning while Peripheral keeps the thread alive.
        drop(events);
        assert!(matches!(
            msg_rx.try_recv(),
            Ok(CoreBluetoothMessage::StopScanning)
        ));
        assert_eq!(shutdown_rx.try_recv(), Ok(None));

        // Dropping Peripheral while notifications() is still alive still keeps the thread alive.
        drop(peripheral);
        assert_eq!(shutdown_rx.try_recv(), Ok(None));

        // Dropping the last notification stream releases KeepAlive and triggers shutdown.
        drop(notifications);
        assert_eq!(shutdown_rx.try_recv(), Err(oneshot::Canceled));
    }
}
