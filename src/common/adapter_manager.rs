/// Implements common functionality for adapters across platforms.
// btleplug Source Code File
//
// Copyright 2020 Nonpolynomial Labs LLC. All rights reserved.
//
// Licensed under the BSD 3-Clause license. See LICENSE file in the project root
// for full license information.
//
// Some portions of this file are taken and/or modified from Rumble
// (https://github.com/mwylde/rumble), using a dual MIT/Apache License under the
// following copyright:
//
// Copyright (c) 2014 The Rust Project Developers
use crate::api::{CentralEvent, Peripheral};
use crate::platform::PeripheralId;
use dashmap::{DashMap, mapref::one::RefMut};
use futures::stream::{Stream, StreamExt};
use log::{trace, warn};
use std::pin::Pin;
use tokio::sync::broadcast;
use tokio_stream::wrappers::{BroadcastStream, errors::BroadcastStreamRecvError};

const EVENTS_CHANNEL_CAPACITY: usize = 1024;

#[derive(Debug)]
pub struct AdapterManager<PeripheralType>
where
    PeripheralType: Peripheral,
{
    peripherals: DashMap<PeripheralId, PeripheralType>,
    events_channel: broadcast::Sender<CentralEvent>,
}

impl<PeripheralType: Peripheral + 'static> Default for AdapterManager<PeripheralType> {
    fn default() -> Self {
        let (broadcast_sender, _) = broadcast::channel(EVENTS_CHANNEL_CAPACITY);
        AdapterManager {
            peripherals: DashMap::new(),
            events_channel: broadcast_sender,
        }
    }
}

impl<PeripheralType> AdapterManager<PeripheralType>
where
    PeripheralType: Peripheral + 'static,
{
    pub fn emit(&self, event: CentralEvent) {
        if let CentralEvent::DeviceDisconnected(ref id) = event {
            self.peripherals.remove(id);
        }

        if let Err(lost) = self.events_channel.send(event) {
            trace!("Lost central event, while nothing subscribed: {:?}", lost);
        }
    }

    pub fn event_stream(&self) -> Pin<Box<dyn Stream<Item = CentralEvent> + Send>> {
        let receiver = self.events_channel.subscribe();
        Box::pin(BroadcastStream::new(receiver).filter_map(|x| async move {
            match x {
                Ok(event) => Some(event),
                Err(BroadcastStreamRecvError::Lagged(skipped)) => {
                    warn!("Central event stream lagged, skipped {skipped} events");
                    None
                }
            }
        }))
    }

    /// Inserts a peripheral if absent and returns the retained instance,
    /// preserving any existing connection state and characteristics.
    pub fn add_peripheral(&self, peripheral: PeripheralType) -> PeripheralType {
        let id = peripheral.id();
        self.peripherals
            .entry(id)
            .or_insert(peripheral)
            .value()
            .clone()
    }

    pub fn clear_peripherals(&self) {
        self.peripherals.clear();
    }

    pub fn peripherals(&self) -> Vec<PeripheralType> {
        self.peripherals
            .iter()
            .map(|val| val.value().clone())
            .collect()
    }

    // Only used on windows and macOS/iOS, so turn off deadcode so we don't get warnings on android/linux.
    #[allow(dead_code)]
    pub fn peripheral_mut(
        &self,
        id: &PeripheralId,
    ) -> Option<RefMut<'_, PeripheralId, PeripheralType>> {
        self.peripherals.get_mut(id)
    }

    pub fn peripheral(&self, id: &PeripheralId) -> Option<PeripheralType> {
        self.peripherals.get(id).map(|val| val.value().clone())
    }
}

#[cfg(all(test, any(target_vendor = "apple", target_os = "windows")))]
mod tests {
    use super::*;
    use crate::Result;
    use crate::api::{
        BDAddr, Characteristic, Descriptor, PeripheralProperties, Service, ValueNotification,
        WriteType,
    };
    use async_trait::async_trait;
    use std::collections::BTreeSet;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    #[derive(Clone, Debug)]
    struct TestPeripheral {
        id: PeripheralId,
        state: Arc<AtomicUsize>,
    }

    impl TestPeripheral {
        fn new() -> Self {
            #[cfg(target_vendor = "apple")]
            let id = uuid::Uuid::nil().into();
            #[cfg(target_os = "windows")]
            let id = BDAddr::default().into();
            Self {
                id,
                state: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl Peripheral for TestPeripheral {
        fn id(&self) -> PeripheralId {
            self.id.clone()
        }

        fn address(&self) -> BDAddr {
            unreachable!()
        }

        fn mtu(&self) -> u16 {
            unreachable!()
        }

        fn services(&self) -> BTreeSet<Service> {
            unreachable!()
        }

        async fn properties(&self) -> Result<Option<PeripheralProperties>> {
            unreachable!()
        }

        async fn is_connected(&self) -> Result<bool> {
            unreachable!()
        }

        async fn connect(&self) -> Result<()> {
            unreachable!()
        }

        async fn disconnect(&self) -> Result<()> {
            unreachable!()
        }

        async fn discover_services(&self) -> Result<()> {
            unreachable!()
        }

        async fn write(&self, _: &Characteristic, _: &[u8], _: WriteType) -> Result<()> {
            unreachable!()
        }

        async fn read(&self, _: &Characteristic) -> Result<Vec<u8>> {
            unreachable!()
        }

        async fn subscribe(&self, _: &Characteristic) -> Result<()> {
            unreachable!()
        }

        async fn unsubscribe(&self, _: &Characteristic) -> Result<()> {
            unreachable!()
        }

        async fn notifications(
            &self,
        ) -> Result<Pin<Box<dyn Stream<Item = ValueNotification> + Send>>> {
            unreachable!()
        }

        async fn write_descriptor(&self, _: &Descriptor, _: &[u8]) -> Result<()> {
            unreachable!()
        }

        async fn read_descriptor(&self, _: &Descriptor) -> Result<Vec<u8>> {
            unreachable!()
        }
    }

    #[test]
    fn duplicate_insertion_returns_existing_shared_state() {
        let manager = AdapterManager::default();
        let first = TestPeripheral::new();
        first.state.store(41, Ordering::SeqCst);
        let inserted = manager.add_peripheral(first.clone());
        assert!(Arc::ptr_eq(&first.state, &inserted.state));

        let duplicate = TestPeripheral::new();
        assert!(!Arc::ptr_eq(&first.state, &duplicate.state));
        let returned = manager.add_peripheral(duplicate.clone());
        assert!(Arc::ptr_eq(&first.state, &returned.state));
        assert_eq!(returned.state.fetch_add(1, Ordering::SeqCst), 41);
        assert_eq!(duplicate.state.load(Ordering::SeqCst), 0);

        let stored = manager.peripheral(&first.id()).unwrap();
        assert!(Arc::ptr_eq(&returned.state, &stored.state));
        assert_eq!(stored.state.load(Ordering::SeqCst), 42);
        assert_eq!(manager.peripherals().len(), 1);
    }

    #[test]
    fn concurrent_insertions_return_the_same_shared_state() {
        const WORKERS: usize = 16;
        let manager = AdapterManager::default();
        let barrier = Barrier::new(WORKERS);
        let returned = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..WORKERS)
                .map(|_| {
                    let manager = &manager;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let candidate = TestPeripheral::new();
                        barrier.wait();
                        let canonical = manager.add_peripheral(candidate);
                        canonical.state.fetch_add(1, Ordering::SeqCst);
                        canonical
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });

        let stored = manager.peripheral(&returned[0].id()).unwrap();
        assert_eq!(manager.peripherals().len(), 1);
        for peripheral in returned {
            assert!(Arc::ptr_eq(&stored.state, &peripheral.state));
            assert_eq!(peripheral.state.load(Ordering::SeqCst), WORKERS);
        }
    }

    fn test_peripheral_id(index: usize) -> PeripheralId {
        #[cfg(target_vendor = "apple")]
        {
            uuid::Uuid::from_u128(index as u128).into()
        }
        #[cfg(target_os = "windows")]
        {
            let bytes = (index as u64).to_be_bytes();
            BDAddr::from([bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]).into()
        }
    }

    #[tokio::test]
    async fn event_stream_delivers_burst_beyond_legacy_capacity_without_drops() {
        const BURST_LEN: usize = 64;
        let manager = AdapterManager::<TestPeripheral>::default();
        let mut stream = manager.event_stream();

        for i in 0..BURST_LEN {
            let id = test_peripheral_id(i);
            let event = match i % 3 {
                0 => CentralEvent::DeviceDiscovered(id),
                1 => CentralEvent::DeviceConnected(id),
                _ => CentralEvent::DeviceDisconnected(id),
            };
            manager.emit(event);
        }
        drop(manager);

        let mut received = Vec::with_capacity(BURST_LEN);
        while let Some(event) = stream.next().await {
            received.push(event);
        }

        assert_eq!(received.len(), BURST_LEN);
        for (i, event) in received.into_iter().enumerate() {
            let expected_id = test_peripheral_id(i);
            match (i % 3, event) {
                (0, CentralEvent::DeviceDiscovered(id)) => assert_eq!(id, expected_id),
                (1, CentralEvent::DeviceConnected(id)) => assert_eq!(id, expected_id),
                (2, CentralEvent::DeviceDisconnected(id)) => assert_eq!(id, expected_id),
                (_, other) => panic!("unexpected event at index {i}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn event_stream_recovers_after_capacity_overflow() {
        const { assert!(EVENTS_CHANNEL_CAPACITY.is_power_of_two()) };
        const OVERFLOW: usize = 32;
        const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
        let manager = AdapterManager::<TestPeripheral>::default();
        let mut stream = manager.event_stream();

        for i in 0..(EVENTS_CHANNEL_CAPACITY + OVERFLOW) {
            manager.emit(CentralEvent::DeviceDiscovered(test_peripheral_id(i)));
        }

        let mut retained = Vec::with_capacity(EVENTS_CHANNEL_CAPACITY);
        for offset in 0..EVENTS_CHANNEL_CAPACITY {
            let event = tokio::time::timeout(DRAIN_TIMEOUT, stream.next())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for retained event {offset}"))
                .unwrap_or_else(|| panic!("stream ended early at retained event {offset}"));
            retained.push(event);
        }

        for (offset, event) in retained.into_iter().enumerate() {
            let expected_id = test_peripheral_id(OVERFLOW + offset);
            match event {
                CentralEvent::DeviceDiscovered(id) => assert_eq!(id, expected_id),
                other => panic!("unexpected retained event at offset {offset}: {other:?}"),
            }
        }

        let follow_up_id = test_peripheral_id(EVENTS_CHANNEL_CAPACITY + OVERFLOW + 1);
        manager.emit(CentralEvent::DeviceConnected(follow_up_id.clone()));
        manager.emit(CentralEvent::DeviceDisconnected(follow_up_id.clone()));
        drop(manager);

        match stream.next().await {
            Some(CentralEvent::DeviceConnected(id)) => assert_eq!(id, follow_up_id),
            other => panic!("expected follow-up DeviceConnected, got {other:?}"),
        }
        match stream.next().await {
            Some(CentralEvent::DeviceDisconnected(id)) => assert_eq!(id, follow_up_id),
            other => panic!("expected follow-up DeviceDisconnected, got {other:?}"),
        }
        assert!(stream.next().await.is_none());
    }
}
