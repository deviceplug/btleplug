// btleplug Source Code File
//
// Copyright 2020 Nonpolynomial Labs LLC. All rights reserved.
//
// Licensed under the BSD 3-Clause license. See LICENSE file in the project root
// for full license information.

use super::adapter::{KeepAlive, keep_alive_stream};
use super::internal::{
    CoreBluetoothMessage, CoreBluetoothReply, CoreBluetoothReplyFuture,
    CoreBluetoothReplyStateShared, PeripheralEventInternal,
};
use crate::{
    Error, Result,
    api::{
        self, BDAddr, CentralEvent, CharPropFlags, Characteristic, Descriptor,
        PeripheralProperties, Service, ValueNotification, WriteType,
    },
    common::{
        adapter_manager::AdapterManager,
        util::{NOTIFICATIONS_CHANNEL_CAPACITY, notifications_stream_from_broadcast_receiver},
    },
};
use async_trait::async_trait;
use futures::channel::mpsc::{Receiver, SendError, Sender};
use futures::sink::SinkExt;
use futures::stream::{Stream, StreamExt};
use log::*;
use objc2_core_bluetooth::CBPeripheralState;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "serde")]
use serde_cr as serde;
use std::sync::Weak;
use std::{
    collections::{BTreeSet, HashMap},
    fmt::{self, Debug, Display, Formatter},
    hash::Hash,
    pin::Pin,
    sync::{Arc, Mutex, atomic::AtomicU16},
};
use tokio::sync::broadcast;
use tokio::task;
use uuid::Uuid;

const MAX_ADVERTISEMENT_DATA_ENTRIES: usize = 64;

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PeripheralId(Uuid);

impl Display for PeripheralId {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

/// Implementation of [api::Peripheral](crate::api::Peripheral).
#[derive(Clone)]
pub struct Peripheral {
    shared: Arc<Shared>,
    // Set on the copies the adapter hands out, so the CoreBluetooth thread
    // keeps running while the application still holds this peripheral.
    keep_alive: Option<KeepAlive>,
}

struct Shared {
    notifications_channel: broadcast::Sender<ValueNotification>,
    manager: Weak<AdapterManager<Peripheral>>,
    uuid: Uuid,
    services: Mutex<BTreeSet<Service>>,
    properties: Mutex<PeripheralProperties>,
    message_sender: Sender<CoreBluetoothMessage>,
    mtu: AtomicU16,
    event_loop: Mutex<Option<task::JoinHandle<()>>>,
    // We're not actually holding a peripheral object here, that's held out in
    // the objc thread. We'll just communicate with it through our
    // receiver/sender pair.
}

impl Shared {
    fn emit_event(&self, event: CentralEvent) {
        match self.manager.upgrade() {
            Some(manager) => {
                manager.emit(event);
            }
            _ => {
                trace!("Could not emit an event. AdapterManager has been dropped");
            }
        }
    }
}

impl Peripheral {
    // This calls tokio::task::spawn, so it must be called from the context of a Tokio Runtime.
    pub(crate) fn new(
        uuid: Uuid,
        local_name: Option<String>,
        advertisement_name: Option<String>,
        manager: Weak<AdapterManager<Self>>,
        event_receiver: Receiver<PeripheralEventInternal>,
        message_sender: Sender<CoreBluetoothMessage>,
    ) -> Self {
        // Since we're building the object, we have an active advertisement.
        // Build properties now.
        let properties = Mutex::from(initial_properties(local_name, advertisement_name));
        let (notifications_channel, _) = broadcast::channel(NOTIFICATIONS_CHANNEL_CAPACITY);

        let shared = Arc::new(Shared {
            properties,
            manager,
            services: Mutex::new(BTreeSet::new()),
            notifications_channel,
            uuid,
            message_sender,
            mtu: AtomicU16::new(crate::api::DEFAULT_MTU_SIZE),
            event_loop: Mutex::new(None),
        });
        let peripheral = Self {
            shared,
            keep_alive: None,
        };
        peripheral.spawn_event_loop(event_receiver);
        peripheral
    }

    /// Reattaches a still-held peripheral to the event channel of its rediscovered
    /// CoreBluetooth device so existing handles and notification streams keep working
    /// across disconnects.
    ///
    /// This calls tokio::task::spawn, so it must be called from the context of a Tokio Runtime.
    pub(super) fn reattach(
        &self,
        local_name: Option<String>,
        advertisement_name: Option<String>,
        event_receiver: Receiver<PeripheralEventInternal>,
    ) {
        if let Ok(mut event_loop) = self.shared.event_loop.lock()
            && let Some(previous) = event_loop.take()
        {
            previous.abort();
        }
        if let Ok(mut properties) = self.shared.properties.lock() {
            *properties = initial_properties(local_name, advertisement_name);
        }
        if let Ok(mut services) = self.shared.services.lock() {
            services.clear();
        }
        self.shared
            .mtu
            .store(api::DEFAULT_MTU_SIZE, std::sync::atomic::Ordering::Relaxed);
        self.spawn_event_loop(event_receiver);
    }

    pub(super) fn downgrade(&self) -> WeakPeripheral {
        WeakPeripheral(Arc::downgrade(&self.shared))
    }

    fn spawn_event_loop(&self, event_receiver: Receiver<PeripheralEventInternal>) {
        let shared = self.shared.clone();
        let handle = task::spawn(async move {
            let mut event_receiver = event_receiver;

            loop {
                match event_receiver.next().await {
                    Some(PeripheralEventInternal::Notification(uuid, service_uuid, data)) => {
                        let notification = ValueNotification {
                            uuid,
                            service_uuid,
                            value: data,
                        };

                        // Note: we ignore send errors here which may happen while there are no
                        // receivers...
                        let _ = shared.notifications_channel.send(notification);
                    }
                    Some(PeripheralEventInternal::ManufacturerData(
                        manufacturer_id,
                        data,
                        rssi,
                    )) => {
                        let mut properties = shared.properties.lock().unwrap();
                        properties.rssi = Some(rssi);
                        insert_advertisement_entry(
                            &mut properties.manufacturer_data,
                            manufacturer_id,
                            data,
                        );
                        shared.emit_event(CentralEvent::ManufacturerDataAdvertisement {
                            id: shared.uuid.into(),
                            manufacturer_data: properties.manufacturer_data.clone(),
                        });
                    }
                    Some(PeripheralEventInternal::ServiceData(service_data, rssi)) => {
                        let mut properties = shared.properties.lock().unwrap();
                        properties.rssi = Some(rssi);
                        merge_advertisement_data(
                            &mut properties.service_data,
                            service_data.clone(),
                        );

                        shared.emit_event(CentralEvent::ServiceDataAdvertisement {
                            id: shared.uuid.into(),
                            service_data,
                        });
                    }
                    Some(PeripheralEventInternal::Services(services, rssi)) => {
                        let mut properties = shared.properties.lock().unwrap();
                        properties.rssi = Some(rssi);
                        properties.services = services.clone();

                        shared.emit_event(CentralEvent::ServicesAdvertisement {
                            id: shared.uuid.into(),
                            services,
                        });
                    }
                    Some(PeripheralEventInternal::ServicesModified) => {
                        shared.services.lock().unwrap().clear();
                        shared.emit_event(CentralEvent::DeviceServicesModified(shared.uuid.into()));
                    }
                    Some(PeripheralEventInternal::TxPowerLevel(tx_power_level)) => {
                        let mut properties = shared.properties.lock().unwrap();
                        properties.tx_power_level = Some(tx_power_level);
                    }
                    Some(PeripheralEventInternal::RssiRead(rssi)) => {
                        shared.emit_event(CentralEvent::RssiUpdate {
                            id: shared.uuid.into(),
                            rssi,
                        });
                    }
                    Some(PeripheralEventInternal::Disconnected) => (),
                    None => {
                        trace!("Event receiver died, breaking out of corebluetooth device loop.");
                        break;
                    }
                }
            }
        });
        if let Ok(mut event_loop) = self.shared.event_loop.lock()
            && let Some(previous) = event_loop.replace(handle)
        {
            previous.abort();
        }
    }

    pub(super) fn with_keep_alive(mut self, keep_alive: &KeepAlive) -> Self {
        self.keep_alive = Some(keep_alive.clone());
        self
    }

    pub(super) fn update_name(
        &self,
        local_name: Option<String>,
        advertisement_name: Option<String>,
    ) {
        if let Ok(mut props) = self.shared.properties.lock() {
            let PeripheralProperties {
                local_name: current_local_name,
                advertisement_name: current_advertisement_name,
                ..
            } = &mut *props;
            merge_names(
                current_local_name,
                current_advertisement_name,
                local_name,
                advertisement_name,
            );
        }
    }
}

/// A [`Peripheral`] the adapter no longer tracks, but which the application may still hold.
pub(super) struct WeakPeripheral(Weak<Shared>);

impl WeakPeripheral {
    pub(super) fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    pub(super) fn upgrade(&self) -> Option<Peripheral> {
        self.0.upgrade().map(|shared| Peripheral {
            shared,
            keep_alive: None,
        })
    }
}

fn initial_properties(
    local_name: Option<String>,
    advertisement_name: Option<String>,
) -> PeripheralProperties {
    PeripheralProperties {
        address: BDAddr::default(),
        address_type: None,
        local_name,
        advertisement_name,
        appearance: None,
        tx_power_level: None,
        rssi: None,
        manufacturer_data: HashMap::new(),
        service_data: HashMap::new(),
        services: Vec::new(),
        class: None,
    }
}

fn merge_names(
    local_name: &mut Option<String>,
    advertisement_name: &mut Option<String>,
    new_local_name: Option<String>,
    new_advertisement_name: Option<String>,
) {
    if let Some(name) = new_advertisement_name {
        *local_name = Some(name.clone());
        *advertisement_name = Some(name);
    } else if advertisement_name.is_none()
        && let Some(name) = new_local_name
    {
        *local_name = Some(name);
    }
}

fn insert_advertisement_entry<K: Eq + Hash>(
    current: &mut HashMap<K, Vec<u8>>,
    key: K,
    value: Vec<u8>,
) {
    if current.len() >= MAX_ADVERTISEMENT_DATA_ENTRIES && !current.contains_key(&key) {
        current.clear();
    }
    current.insert(key, value);
}

fn merge_advertisement_data<K: Eq + Hash>(
    current: &mut HashMap<K, Vec<u8>>,
    new: HashMap<K, Vec<u8>>,
) {
    let added = new.keys().filter(|key| !current.contains_key(key)).count();
    if current.len() + added > MAX_ADVERTISEMENT_DATA_ENTRIES {
        current.clear();
    }
    current.extend(new.into_iter().take(MAX_ADVERTISEMENT_DATA_ENTRIES));
}

impl Display for Peripheral {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        // let connected = if self.is_connected() { " connected" } else { "" };
        // let properties = self.properties.lock().unwrap();
        // write!(f, "{} {}{}", self.address, properties.local_name.clone()
        //     .unwrap_or_else(|| "(unknown)".to_string()), connected)
        write!(f, "Peripheral")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertisement_name_takes_precedence_over_gap_name() {
        let mut local_name = Some("Longer GAP name".to_string());
        let mut advertisement_name = None;

        merge_names(
            &mut local_name,
            &mut advertisement_name,
            Some("Short GAP".to_string()),
            Some("Complete".to_string()),
        );

        assert_eq!(local_name.as_deref(), Some("Complete"));
        assert_eq!(advertisement_name.as_deref(), Some("Complete"));
    }

    #[test]
    fn absent_advertisement_does_not_erase_or_override_it() {
        let mut local_name = Some("Complete".to_string());
        let mut advertisement_name = Some("Complete".to_string());

        merge_names(
            &mut local_name,
            &mut advertisement_name,
            Some("Different GAP name".to_string()),
            None,
        );

        assert_eq!(local_name.as_deref(), Some("Complete"));
        assert_eq!(advertisement_name.as_deref(), Some("Complete"));
    }

    /// Drive the public Peripheral subscribe/unsubscribe path with a fake
    /// message receiver that refuses the request, so the real reply future
    /// resolves through the production error mapping.
    async fn refused_notification_request_maps_to_runtime_error(enabled: bool) {
        use futures::channel::mpsc;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(2);

        let peripheral_uuid = Uuid::from_u128(0x12345678_1234_5678_1234_567812345678);
        let service_uuid = Uuid::from_u128(0x0000180f_0000_1000_8000_00805f9b34fb);
        let characteristic_uuid = Uuid::from_u128(0x00002a19_0000_1000_8000_00805f9b34fb);
        let (message_sender, mut message_receiver) = mpsc::channel(1);
        let (_event_sender, event_receiver) = mpsc::channel(1);
        let peripheral = Peripheral::new(
            peripheral_uuid,
            None,
            None,
            Weak::<AdapterManager<Peripheral>>::new(),
            event_receiver,
            message_sender,
        );
        let characteristic = Characteristic {
            uuid: characteristic_uuid,
            service_uuid,
            properties: CharPropFlags::NOTIFY,
            descriptors: Default::default(),
        };

        let task_peripheral = peripheral.clone();
        let task_characteristic = characteristic.clone();
        let request = tokio::spawn(async move {
            if enabled {
                api::Peripheral::subscribe(&task_peripheral, &task_characteristic).await
            } else {
                api::Peripheral::unsubscribe(&task_peripheral, &task_characteristic).await
            }
        });

        let message = tokio::time::timeout(TIMEOUT, message_receiver.next())
            .await
            .expect("notification request did not send a message")
            .expect("message channel closed");
        let future = match message {
            CoreBluetoothMessage::Subscribe { future, .. }
            | CoreBluetoothMessage::Unsubscribe { future, .. } => future,
            message => panic!("unexpected message: {message:?}"),
        };

        let error_text = "The operation couldn’t be completed. (ATT error 15.)".to_string();
        future
            .lock()
            .unwrap()
            .set_reply(CoreBluetoothReply::Err(error_text.clone()));

        let result = tokio::time::timeout(TIMEOUT, request)
            .await
            .expect("notification request did not complete")
            .expect("notification request task panicked");
        match result {
            Err(Error::RuntimeError(actual)) => assert_eq!(actual, error_text),
            result => panic!("unexpected notification request result: {result:?}"),
        }
    }

    #[tokio::test]
    async fn refused_subscribe_maps_to_public_runtime_error() {
        refused_notification_request_maps_to_runtime_error(true).await;
    }

    #[tokio::test]
    async fn refused_unsubscribe_maps_to_public_runtime_error() {
        refused_notification_request_maps_to_runtime_error(false).await;
    }

    #[tokio::test]
    async fn connect_leaves_device_connected_to_the_adapter() {
        use futures::channel::mpsc;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(2);

        let peripheral_uuid = Uuid::from_u128(0x12345678_1234_5678_1234_567812345678);
        let manager = Arc::new(AdapterManager::<Peripheral>::default());
        let (message_sender, mut message_receiver) = mpsc::channel(1);
        let (_event_sender, event_receiver) = mpsc::channel(1);
        let peripheral = Peripheral::new(
            peripheral_uuid,
            None,
            None,
            Arc::downgrade(&manager),
            event_receiver,
            message_sender,
        );
        let mut events = manager.event_stream();

        let request = tokio::spawn(async move { api::Peripheral::connect(&peripheral).await });
        let message = tokio::time::timeout(TIMEOUT, message_receiver.next())
            .await
            .expect("connect did not send a message")
            .expect("message channel closed");
        match message {
            CoreBluetoothMessage::ConnectDevice { future, .. } => future
                .lock()
                .unwrap()
                .set_reply(CoreBluetoothReply::Connected),
            message => panic!("unexpected message: {message:?}"),
        }
        tokio::time::timeout(TIMEOUT, request)
            .await
            .expect("connect did not complete")
            .expect("connect task panicked")
            .expect("connect failed");

        manager.emit(CentralEvent::DeviceUpdated(peripheral_uuid.into()));
        match tokio::time::timeout(TIMEOUT, events.next()).await {
            Ok(Some(CentralEvent::DeviceUpdated(_))) => (),
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_of_untracked_peripheral_keeps_rediscovered_entry() {
        use futures::channel::mpsc;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(2);

        let peripheral_uuid = Uuid::from_u128(0x12345678_1234_5678_1234_567812345678);
        let manager = Arc::new(AdapterManager::<Peripheral>::default());
        let (message_sender, mut message_receiver) = mpsc::channel(1);
        let new_peripheral = |message_sender| {
            let (event_sender, event_receiver) = mpsc::channel(1);
            let peripheral = Peripheral::new(
                peripheral_uuid,
                None,
                None,
                Arc::downgrade(&manager),
                event_receiver,
                message_sender,
            );
            (peripheral, event_sender)
        };
        let (stale, _stale_events) = new_peripheral(message_sender.clone());
        let (rediscovered, _rediscovered_events) = new_peripheral(message_sender);
        manager.add_peripheral(rediscovered);
        let mut events = manager.event_stream();

        let request = tokio::spawn(async move { api::Peripheral::disconnect(&stale).await });
        let message = tokio::time::timeout(TIMEOUT, message_receiver.next())
            .await
            .expect("disconnect did not send a message")
            .expect("message channel closed");
        match message {
            CoreBluetoothMessage::DisconnectDevice { future, .. } => {
                future.lock().unwrap().set_reply(CoreBluetoothReply::Ok)
            }
            message => panic!("unexpected message: {message:?}"),
        }
        tokio::time::timeout(TIMEOUT, request)
            .await
            .expect("disconnect did not complete")
            .expect("disconnect task panicked")
            .expect("disconnect failed");

        assert!(manager.peripheral(&peripheral_uuid.into()).is_some());
        manager.emit(CentralEvent::DeviceUpdated(peripheral_uuid.into()));
        assert!(matches!(
            tokio::time::timeout(TIMEOUT, events.next()).await,
            Ok(Some(CentralEvent::DeviceUpdated(_)))
        ));
    }

    #[tokio::test]
    async fn not_connected_reply_maps_to_error_not_connected() {
        use futures::channel::mpsc;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(2);

        let peripheral_uuid = Uuid::from_u128(0x12345678_1234_5678_1234_567812345678);
        let (message_sender, mut message_receiver) = mpsc::channel(2);
        let (_event_sender, event_receiver) = mpsc::channel(1);
        let peripheral = Peripheral::new(
            peripheral_uuid,
            None,
            None,
            Weak::<AdapterManager<Peripheral>>::new(),
            event_receiver,
            message_sender,
        );

        let p_rssi = peripheral.clone();
        let rssi_task = tokio::spawn(async move { api::Peripheral::read_rssi(&p_rssi).await });
        match tokio::time::timeout(TIMEOUT, message_receiver.next())
            .await
            .unwrap()
            .unwrap()
        {
            CoreBluetoothMessage::ReadRssi { future, .. } => future
                .lock()
                .unwrap()
                .set_reply(CoreBluetoothReply::NotConnected),
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(matches!(
            tokio::time::timeout(TIMEOUT, rssi_task)
                .await
                .unwrap()
                .unwrap(),
            Err(Error::NotConnected)
        ));

        let discover_task =
            tokio::spawn(async move { api::Peripheral::discover_services(&peripheral).await });
        match tokio::time::timeout(TIMEOUT, message_receiver.next())
            .await
            .unwrap()
            .unwrap()
        {
            CoreBluetoothMessage::DiscoverServices { future, .. } => future
                .lock()
                .unwrap()
                .set_reply(CoreBluetoothReply::NotConnected),
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(matches!(
            tokio::time::timeout(TIMEOUT, discover_task)
                .await
                .unwrap()
                .unwrap(),
            Err(Error::NotConnected)
        ));
    }

    #[tokio::test]
    async fn dropping_connect_future_sends_cancel_connect_for_its_waiter() {
        use futures::channel::mpsc;
        use std::task::Poll;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(2);

        let peripheral_uuid = Uuid::from_u128(0x12345678_1234_5678_1234_567812345678);
        let (message_sender, mut message_receiver) = mpsc::channel(4);
        let (_event_sender, event_receiver) = mpsc::channel(1);
        let peripheral = Peripheral::new(
            peripheral_uuid,
            None,
            None,
            Weak::<AdapterManager<Peripheral>>::new(),
            event_receiver,
            message_sender,
        );

        let connect_future_state = {
            let mut connect_fut = Box::pin(api::Peripheral::connect(&peripheral));
            assert!(matches!(
                futures::poll!(connect_fut.as_mut()),
                Poll::Pending
            ));

            let msg = tokio::time::timeout(TIMEOUT, message_receiver.next())
                .await
                .unwrap()
                .unwrap();
            match msg {
                CoreBluetoothMessage::ConnectDevice {
                    peripheral_uuid: uuid,
                    future,
                } => {
                    assert_eq!(uuid, peripheral_uuid);
                    future
                }
                other => panic!("unexpected message: {other:?}"),
            }
            // connect_fut drops here while still pending
        };

        let cancel_msg = tokio::time::timeout(TIMEOUT, message_receiver.next())
            .await
            .unwrap()
            .unwrap();
        match cancel_msg {
            CoreBluetoothMessage::CancelConnect {
                peripheral_uuid: uuid,
                future,
            } => {
                assert_eq!(uuid, peripheral_uuid);
                assert!(Arc::ptr_eq(&future, &connect_future_state));
            }
            other => panic!("expected CancelConnect, got {other:?}"),
        }
    }

    #[test]
    fn gap_name_is_used_until_an_advertisement_name_arrives() {
        let mut local_name = None;
        let mut advertisement_name = None;

        merge_names(
            &mut local_name,
            &mut advertisement_name,
            Some("GAP name".to_string()),
            None,
        );

        assert_eq!(local_name.as_deref(), Some("GAP name"));
        assert_eq!(advertisement_name, None);
    }

    #[test]
    fn advertisement_data_is_merged_across_advertisements() {
        let mut manufacturer_data = HashMap::from([(0x004c, vec![1])]);

        insert_advertisement_entry(&mut manufacturer_data, 0x0059, vec![2]);
        insert_advertisement_entry(&mut manufacturer_data, 0x004c, vec![3]);

        assert_eq!(
            manufacturer_data,
            HashMap::from([(0x004c, vec![3]), (0x0059, vec![2])])
        );
    }

    #[test]
    fn manufacturer_data_entry_is_bounded_and_updates_in_place_at_capacity() {
        let mut manufacturer_data = HashMap::new();
        for manufacturer_id in 0..MAX_ADVERTISEMENT_DATA_ENTRIES as u16 {
            insert_advertisement_entry(&mut manufacturer_data, manufacturer_id, vec![0]);
        }
        assert_eq!(manufacturer_data.len(), MAX_ADVERTISEMENT_DATA_ENTRIES);

        // Updating an existing key at capacity preserves all other keys.
        insert_advertisement_entry(&mut manufacturer_data, 0, vec![1]);
        assert_eq!(manufacturer_data.len(), MAX_ADVERTISEMENT_DATA_ENTRIES);
        assert_eq!(manufacturer_data[&0], vec![1]);

        // Inserting a new key past capacity clears older entries and keeps the latest.
        insert_advertisement_entry(&mut manufacturer_data, u16::MAX, vec![2]);
        assert_eq!(manufacturer_data, HashMap::from([(u16::MAX, vec![2])]));
    }

    #[test]
    fn service_data_merge_is_strictly_bounded() {
        let mut service_data = HashMap::new();
        for n in 0..MAX_ADVERTISEMENT_DATA_ENTRIES as u128 {
            merge_advertisement_data(
                &mut service_data,
                HashMap::from([(Uuid::from_u128(n), vec![0])]),
            );
        }
        assert_eq!(service_data.len(), MAX_ADVERTISEMENT_DATA_ENTRIES);

        // Updating an existing key at capacity preserves all other keys.
        merge_advertisement_data(
            &mut service_data,
            HashMap::from([(Uuid::from_u128(0), vec![9])]),
        );
        assert_eq!(service_data.len(), MAX_ADVERTISEMENT_DATA_ENTRIES);
        assert_eq!(service_data[&Uuid::from_u128(0)], vec![9]);

        // Oversized single advertisement is still capped at MAX_ADVERTISEMENT_DATA_ENTRIES.
        let oversized: HashMap<Uuid, Vec<u8>> =
            (1000..1000 + MAX_ADVERTISEMENT_DATA_ENTRIES as u128 + 16)
                .map(|n| (Uuid::from_u128(n), vec![1]))
                .collect();
        merge_advertisement_data(&mut service_data, oversized);
        assert_eq!(service_data.len(), MAX_ADVERTISEMENT_DATA_ENTRIES);
    }

    #[tokio::test]
    async fn changing_service_data_uuids_do_not_accumulate() {
        use futures::channel::mpsc;
        use std::time::Duration;

        const ADVERTISEMENTS: u128 = 1000;

        let (message_sender, _message_receiver) = mpsc::channel(1);
        let (mut event_sender, event_receiver) = mpsc::channel(1);
        let peripheral = Peripheral::new(
            Uuid::from_u128(0x12345678_1234_5678_1234_567812345678),
            None,
            None,
            Weak::<AdapterManager<Peripheral>>::new(),
            event_receiver,
            message_sender,
        );

        for n in 0..ADVERTISEMENTS {
            let service_data = HashMap::from([(Uuid::from_u128(n), vec![0xaa; 4])]);
            event_sender
                .send(PeripheralEventInternal::ServiceData(service_data, -60))
                .await
                .expect("peripheral event loop stopped");
        }

        let latest = Uuid::from_u128(ADVERTISEMENTS - 1);
        let service_data = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let properties = api::Peripheral::properties(&peripheral).await.unwrap();
                let service_data = properties.unwrap().service_data;
                if service_data.contains_key(&latest) {
                    break service_data;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the last advertisement was not merged");
        assert!(service_data.len() <= MAX_ADVERTISEMENT_DATA_ENTRIES);
    }

    #[tokio::test]
    async fn notification_stream_survives_reattach() {
        use futures::channel::mpsc;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_secs(2);

        let service_uuid = Uuid::from_u128(0x0000180f_0000_1000_8000_00805f9b34fb);
        let characteristic_uuid = Uuid::from_u128(0x00002a19_0000_1000_8000_00805f9b34fb);
        let (message_sender, _message_receiver) = mpsc::channel(1);
        let (mut old_event_sender, event_receiver) = mpsc::channel(4);
        let peripheral = Peripheral::new(
            Uuid::from_u128(0x12345678_1234_5678_1234_567812345678),
            Some("Before".to_string()),
            None,
            Weak::<AdapterManager<Peripheral>>::new(),
            event_receiver,
            message_sender,
        );
        let detached = peripheral.downgrade();
        let mut notifications = api::Peripheral::notifications(&peripheral).await.unwrap();

        let notification = |value: u8| {
            PeripheralEventInternal::Notification(characteristic_uuid, service_uuid, vec![value])
        };

        old_event_sender.send(notification(1)).await.unwrap();
        let received = tokio::time::timeout(TIMEOUT, notifications.next())
            .await
            .expect("notification was not delivered")
            .expect("notification stream ended");
        assert_eq!(received.value, vec![1]);

        // Reattach while old_event_sender is still open: reattach must abort the old loop
        // so stale events cannot clobber freshly reset properties.
        let (mut new_event_sender, new_event_receiver) = mpsc::channel(4);
        let held = detached.upgrade().expect("the peripheral is still held");
        assert!(held.keep_alive.is_none());
        held.reattach(Some("After".to_string()), None, new_event_receiver);
        drop(held);

        let _ = old_event_sender
            .send(PeripheralEventInternal::ManufacturerData(
                0x004c,
                vec![9],
                -50,
            ))
            .await;
        drop(old_event_sender);

        new_event_sender.send(notification(2)).await.unwrap();
        let received = tokio::time::timeout(TIMEOUT, notifications.next())
            .await
            .expect("notification was not delivered after reattaching")
            .expect("notification stream ended");
        assert_eq!(received.value, vec![2]);

        let properties = api::Peripheral::properties(&peripheral)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(properties.local_name.as_deref(), Some("After"));
        assert!(properties.manufacturer_data.is_empty());

        // Dropping the peripheral and closing the new event channel drops Shared cleanly.
        drop((peripheral, notifications));
        drop(new_event_sender);
        tokio::time::timeout(TIMEOUT, async {
            while detached.is_alive() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a dropped peripheral was kept alive");
        assert!(detached.upgrade().is_none());
    }
}

impl Debug for Peripheral {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.debug_struct("Peripheral")
            .field("uuid", &self.shared.uuid)
            .field("services", &self.shared.services)
            .field("properties", &self.shared.properties)
            .field("message_sender", &self.shared.message_sender)
            .finish()
    }
}

struct ConnectCancelGuard {
    peripheral_uuid: Uuid,
    future: Option<CoreBluetoothReplyStateShared>,
    sender: Sender<CoreBluetoothMessage>,
}

impl ConnectCancelGuard {
    fn disarm(&mut self) {
        self.future = None;
    }
}

impl Drop for ConnectCancelGuard {
    fn drop(&mut self) {
        if let Some(future) = self.future.take() {
            let msg = CoreBluetoothMessage::CancelConnect {
                peripheral_uuid: self.peripheral_uuid,
                future,
            };
            if let Err(err) = self.sender.try_send(msg)
                && err.is_full()
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                let mut sender = self.sender.clone();
                let msg = err.into_inner();
                handle.spawn(async move {
                    let _ = sender.send(msg).await;
                });
            }
        }
    }
}

#[async_trait]
impl api::Peripheral for Peripheral {
    fn id(&self) -> PeripheralId {
        PeripheralId(self.shared.uuid)
    }

    fn address(&self) -> BDAddr {
        BDAddr::default()
    }

    fn mtu(&self) -> u16 {
        self.shared.mtu.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn properties(&self) -> Result<Option<PeripheralProperties>> {
        Ok(Some(
            self.shared
                .properties
                .lock()
                .map_err(Into::<Error>::into)?
                .clone(),
        ))
    }

    fn services(&self) -> BTreeSet<Service> {
        self.shared.services.lock().unwrap().clone()
    }

    async fn is_connected(&self) -> Result<bool> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::IsConnected {
                peripheral_uuid: self.shared.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::State(state) => match state {
                CBPeripheralState::Connected => Ok(true),
                _ => Ok(false),
            },
            _ => panic!("Shouldn't get anything but a State!"),
        }
    }

    async fn connect(&self) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        let fut_state = fut.get_state_clone();
        let mut cancel_guard = ConnectCancelGuard {
            peripheral_uuid: self.shared.uuid,
            future: Some(fut_state.clone()),
            sender: self.shared.message_sender.clone(),
        };
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::ConnectDevice {
                peripheral_uuid: self.shared.uuid,
                future: fut_state,
            })
            .await?;
        let reply = fut.await;
        cancel_guard.disarm();
        match reply {
            CoreBluetoothReply::Connected => {
                self.shared
                    .mtu
                    .store(api::DEFAULT_MTU_SIZE, std::sync::atomic::Ordering::Relaxed);
            }
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            _ => panic!("Shouldn't get anything but connected or err!"),
        }
        trace!("Device connected!");
        Ok(())
    }

    async fn disconnect(&self) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::DisconnectDevice {
                peripheral_uuid: self.shared.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::Ok | CoreBluetoothReply::Err(_) => trace!("Device disconnected!"),
            _ => error!("Shouldn't get anything but Ok or Err!"),
        }
        Ok(())
    }

    async fn discover_services(&self) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::DiscoverServices {
                peripheral_uuid: self.shared.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::ServicesDiscovered(services, mtu) => {
                *(self.shared.services.lock().map_err(Into::<Error>::into)?) = services;
                self.shared
                    .mtu
                    .store(mtu, std::sync::atomic::Ordering::Relaxed);
                return Ok(());
            }
            CoreBluetoothReply::NotConnected => return Err(Error::NotConnected),
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            _ => panic!("Shouldn't get anything but discovered or err!"),
        }
    }

    async fn write(
        &self,
        characteristic: &Characteristic,
        data: &[u8],
        mut write_type: WriteType,
    ) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        // If we get WriteWithoutResponse for a characteristic that only
        // supports WriteWithResponse, slam the type to WriteWithResponse.
        // Otherwise we won't handle the future correctly.
        if write_type == WriteType::WithoutResponse
            && !characteristic
                .properties
                .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE)
        {
            write_type = WriteType::WithResponse
        }
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::WriteValue {
                peripheral_uuid: self.shared.uuid,
                service_uuid: characteristic.service_uuid,
                characteristic_uuid: characteristic.uuid,
                data: Vec::from(data),
                write_type,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::Ok => {}
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            reply => panic!("Unexpected reply: {:?}", reply),
        }
        Ok(())
    }

    async fn read(&self, characteristic: &Characteristic) -> Result<Vec<u8>> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::ReadValue {
                peripheral_uuid: self.shared.uuid,
                service_uuid: characteristic.service_uuid,
                characteristic_uuid: characteristic.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::ReadResult(chars) => Ok(chars),
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            _ => {
                panic!("Shouldn't get anything but read result!");
            }
        }
    }

    async fn subscribe(&self, characteristic: &Characteristic) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::Subscribe {
                peripheral_uuid: self.shared.uuid,
                service_uuid: characteristic.service_uuid,
                characteristic_uuid: characteristic.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::Ok => trace!("subscribed!"),
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            _ => panic!("Didn't subscribe!"),
        }
        Ok(())
    }

    async fn unsubscribe(&self, characteristic: &Characteristic) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::Unsubscribe {
                peripheral_uuid: self.shared.uuid,
                service_uuid: characteristic.service_uuid,
                characteristic_uuid: characteristic.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::Ok => {}
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            _ => panic!("Didn't unsubscribe!"),
        }
        Ok(())
    }

    async fn notifications(&self) -> Result<Pin<Box<dyn Stream<Item = ValueNotification> + Send>>> {
        let receiver = self.shared.notifications_channel.subscribe();
        Ok(keep_alive_stream(
            notifications_stream_from_broadcast_receiver(receiver),
            self.keep_alive.clone(),
        ))
    }

    async fn write_descriptor(&self, descriptor: &Descriptor, data: &[u8]) -> Result<()> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::WriteDescriptorValue {
                peripheral_uuid: self.shared.uuid,
                service_uuid: descriptor.service_uuid,
                characteristic_uuid: descriptor.characteristic_uuid,
                descriptor_uuid: descriptor.uuid,
                data: Vec::from(data),
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::Ok => {}
            CoreBluetoothReply::Err(msg) => return Err(Error::RuntimeError(msg)),
            reply => {
                return Err(Error::RuntimeError(format!(
                    "Unexpected reply: {:?}",
                    reply
                )));
            }
        }
        Ok(())
    }

    async fn read_rssi(&self) -> Result<i16> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::ReadRssi {
                peripheral_uuid: self.shared.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::ReadRssi(rssi) => Ok(rssi),
            CoreBluetoothReply::NotConnected => Err(Error::NotConnected),
            CoreBluetoothReply::Err(msg) => Err(Error::RuntimeError(msg)),
            _ => panic!("Unexpected reply for read_rssi"),
        }
    }

    async fn read_descriptor(&self, descriptor: &Descriptor) -> Result<Vec<u8>> {
        let fut = CoreBluetoothReplyFuture::default();
        self.shared
            .message_sender
            .to_owned()
            .send(CoreBluetoothMessage::ReadDescriptorValue {
                peripheral_uuid: self.shared.uuid,
                service_uuid: descriptor.service_uuid,
                characteristic_uuid: descriptor.characteristic_uuid,
                descriptor_uuid: descriptor.uuid,
                future: fut.get_state_clone(),
            })
            .await?;
        match fut.await {
            CoreBluetoothReply::ReadResult(chars) => Ok(chars),
            CoreBluetoothReply::Err(msg) => Err(Error::RuntimeError(msg)),
            _ => Err(Error::RuntimeError(
                "Unexpected reply for descriptor read".into(),
            )),
        }
    }
}

impl From<Uuid> for PeripheralId {
    fn from(uuid: Uuid) -> Self {
        PeripheralId(uuid)
    }
}

impl From<SendError> for Error {
    fn from(_: SendError) -> Self {
        Error::Other("Channel closed".to_string().into())
    }
}
