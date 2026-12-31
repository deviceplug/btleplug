use super::session_state::{ReadKey, SessionState};
use async_trait::async_trait;
use bluez_async::{
    BluetoothError, BluetoothEvent, BluetoothSession, CharacteristicEvent, CharacteristicFlags,
    CharacteristicId, CharacteristicInfo, DescriptorInfo, DeviceId, DeviceInfo, MacAddress,
    ServiceInfo, WriteOptions,
};
use futures::future::ready;
use futures::stream::{self, Stream, StreamExt, TryStreamExt};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "serde")]
use serde_cr as serde;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fmt::{self, Display, Formatter};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

use crate::api::{
    self, AddressType, BDAddr, CharPropFlags, Characteristic, Descriptor, PeripheralProperties,
    Service, ValueNotification, WriteType,
};
use crate::{Error, Result};

/// Maximum number of concurrent `get_descriptors()` D-Bus calls per `discover_services()` call.
const MAX_CONCURRENT_DESCRIPTOR_LOOKUPS: usize = 8;

#[derive(Clone, Debug)]
struct CharacteristicInternal {
    info: CharacteristicInfo,
    descriptors: HashMap<Uuid, DescriptorInfo>,
}

impl CharacteristicInternal {
    fn new(info: CharacteristicInfo, descriptors: HashMap<Uuid, DescriptorInfo>) -> Self {
        Self { info, descriptors }
    }
}

#[derive(Clone, Debug)]
struct ServiceInternal {
    info: ServiceInfo,
    characteristics: HashMap<Uuid, CharacteristicInternal>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct DiscoveredServices {
    generation: u64,
    services: HashMap<Uuid, ServiceInternal>,
    /// Maps each discovered BlueZ `CharacteristicId` to `(characteristic_uuid, service_uuid)` for
    /// O(1) notification labelling.
    characteristic_uuids: HashMap<CharacteristicId, (Uuid, Uuid)>,
}

impl DiscoveredServices {
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.services.clear();
        self.characteristic_uuids.clear();
    }

    /// Publishes a newly enumerated GATT snapshot only if no invalidation occurred since
    /// `expected_generation` was captured. Returns `false` when the snapshot is stale so an
    /// in-flight `discover_services()` cannot restore pre-disconnect paths or overwrite a newer
    /// post-reconnect discovery.
    fn publish_if_current(
        &mut self,
        expected_generation: u64,
        services: HashMap<Uuid, ServiceInternal>,
    ) -> bool {
        if self.generation != expected_generation {
            return false;
        }
        let mut characteristic_uuids = HashMap::new();
        for service in services.values() {
            for characteristic in service.characteristics.values() {
                characteristic_uuids.insert(
                    characteristic.info.id.clone(),
                    (characteristic.info.uuid, service.info.uuid),
                );
            }
        }
        self.services = services;
        self.characteristic_uuids = characteristic_uuids;
        true
    }
}

#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(crate = "serde_cr")
)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PeripheralId(pub(crate) DeviceId);

impl Display for PeripheralId {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Implementation of [api::Peripheral](crate::api::Peripheral).
#[derive(Clone, Debug)]
pub struct Peripheral {
    session: BluetoothSession,
    state: SessionState,
    device: DeviceId,
    mac_address: BDAddr,
    services: Arc<RwLock<DiscoveredServices>>,
}

fn get_characteristic<'a>(
    services: &'a HashMap<Uuid, ServiceInternal>,
    service_uuid: &Uuid,
    characteristic_uuid: &Uuid,
) -> Result<&'a CharacteristicInternal> {
    services
        .get(service_uuid)
        .ok_or_else(|| {
            Error::Other(format!("Service with UUID {} not found.", service_uuid).into())
        })?
        .characteristics
        .get(characteristic_uuid)
        .ok_or_else(|| {
            Error::Other(
                format!(
                    "Characteristic with UUID {} not found.",
                    characteristic_uuid
                )
                .into(),
            )
        })
}

impl Peripheral {
    pub(crate) fn new(session: BluetoothSession, state: SessionState, device: DeviceInfo) -> Self {
        let services = state.discovered_services(&device.id);
        Peripheral {
            session,
            state,
            device: device.id,
            mac_address: device.mac_address.into(),
            services,
        }
    }

    fn characteristic_info(&self, characteristic: &Characteristic) -> Result<CharacteristicInfo> {
        let discovered = self.services.read().map_err(Into::<Error>::into)?;
        get_characteristic(
            &discovered.services,
            &characteristic.service_uuid,
            &characteristic.uuid,
        )
        .map(|c| &c.info)
        .cloned()
    }

    fn descriptor_info(&self, descriptor: &Descriptor) -> Result<DescriptorInfo> {
        let discovered = self.services.read().map_err(Into::<Error>::into)?;
        let characteristic = get_characteristic(
            &discovered.services,
            &descriptor.service_uuid,
            &descriptor.characteristic_uuid,
        )?;
        characteristic
            .descriptors
            .get(&descriptor.uuid)
            .ok_or_else(|| {
                Error::Other(format!("Descriptor with UUID {} not found.", descriptor.uuid).into())
            })
            .cloned()
    }

    async fn device_info(&self) -> Result<DeviceInfo> {
        Ok(self.session.get_device_info(&self.device).await?)
    }

    fn clear_discovered_services(&self) -> Result<()> {
        self.services.write().map_err(Into::<Error>::into)?.clear();
        Ok(())
    }
}

#[async_trait]
impl api::Peripheral for Peripheral {
    fn id(&self) -> PeripheralId {
        PeripheralId(self.device.to_owned())
    }

    fn address(&self) -> BDAddr {
        self.mac_address
    }

    fn mtu(&self) -> u16 {
        let discovered = self.services.read().unwrap();
        discovered
            .services
            .values()
            .flat_map(|s| s.characteristics.values())
            .find_map(|c| c.info.mtu)
            .unwrap_or(api::DEFAULT_MTU_SIZE)
    }

    async fn properties(&self) -> Result<Option<PeripheralProperties>> {
        let device_info = self.device_info().await?;
        Ok(Some(PeripheralProperties {
            address: device_info.mac_address.into(),
            address_type: Some(device_info.address_type.into()),
            local_name: device_info.alias.or(device_info.name.clone()),
            advertisement_name: device_info.name,
            appearance: device_info.appearance,
            tx_power_level: device_info.tx_power,
            rssi: device_info.rssi,
            manufacturer_data: device_info.manufacturer_data,
            service_data: device_info.service_data,
            services: device_info.services,
            class: device_info.class,
        }))
    }

    fn services(&self) -> BTreeSet<Service> {
        self.services
            .read()
            .unwrap()
            .services
            .values()
            .map(|service| service.into())
            .collect()
    }

    async fn is_connected(&self) -> Result<bool> {
        let device_info = self.device_info().await?;
        Ok(device_info.connected)
    }

    async fn connect(&self) -> Result<()> {
        let disconnect_session = self.session.clone();
        let disconnect_device = self.device.clone();
        self.state
            .connect_coordinated(
                &self.device,
                || self.is_connected(),
                || self.clear_discovered_services(),
                || async {
                    self.session.connect(&self.device).await?;
                    Ok(())
                },
                move || async move {
                    if let Err(err) = disconnect_session.disconnect(&disconnect_device).await {
                        log::debug!(
                            "Failed to withdraw abandoned connect for {:?}: {}",
                            disconnect_device,
                            err
                        );
                    }
                },
            )
            .await
    }

    async fn disconnect(&self) -> Result<()> {
        self.clear_discovered_services()?;
        self.session.disconnect(&self.device).await?;
        Ok(())
    }

    async fn discover_services(&self) -> Result<()> {
        let start_generation = self
            .services
            .read()
            .map_err(Into::<Error>::into)?
            .generation();
        let mut services_internal = HashMap::new();
        let services = self.session.get_services(&self.device).await?;
        for service in services {
            let characteristics = self.session.get_characteristics(&service.id).await?;
            let characteristics: Vec<_> = stream::iter(
                characteristics
                    .into_iter()
                    .fold(
                        // Only consider the first characteristic of each UUID
                        // This "should" be unique, but of course it's not enforced
                        HashMap::<Uuid, CharacteristicInfo>::new(),
                        |mut map, characteristic| {
                            map.entry(characteristic.uuid).or_insert(characteristic);
                            map
                        },
                    )
                    .into_values()
                    .map(|characteristic| async move {
                        let _permit = self.state.acquire_descriptor_lookup_permit().await;
                        let descriptors = self
                            .session
                            .get_descriptors(&characteristic.id)
                            .await?
                            .into_iter()
                            .map(|descriptor| (descriptor.uuid, descriptor))
                            .collect();
                        Ok::<_, Error>(CharacteristicInternal::new(characteristic, descriptors))
                    }),
            )
            .buffer_unordered(MAX_CONCURRENT_DESCRIPTOR_LOOKUPS)
            .try_collect()
            .await?;
            // A device may expose several services with the same UUID.
            // Inserting by UUID would keep only the one BlueZ listed last and
            // lose the characteristics of the others, so merge them under the
            // one UUID instead. The first characteristic of each UUID wins, as
            // it does within a single service.
            let characteristics = characteristics
                .into_iter()
                .map(|characteristic| (characteristic.info.uuid, characteristic));
            match services_internal.entry(service.uuid) {
                Entry::Occupied(mut same_uuid) => {
                    let merged: &mut ServiceInternal = same_uuid.get_mut();
                    for (uuid, characteristic) in characteristics {
                        merged.characteristics.entry(uuid).or_insert(characteristic);
                    }
                }
                Entry::Vacant(first) => {
                    first.insert(ServiceInternal {
                        info: service,
                        characteristics: characteristics.collect(),
                    });
                }
            }
        }
        let published = self
            .services
            .write()
            .map_err(Into::<Error>::into)?
            .publish_if_current(start_generation, services_internal);
        if !published {
            return Err(Error::NotConnected);
        }
        Ok(())
    }

    async fn write(
        &self,
        characteristic: &Characteristic,
        data: &[u8],
        write_type: WriteType,
    ) -> Result<()> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        let options = WriteOptions {
            write_type: Some(write_type.into()),
            ..Default::default()
        };
        Ok(self
            .session
            .write_characteristic_value_with_options(&characteristic_info.id, data, options)
            .await?)
    }

    async fn read(&self, characteristic: &Characteristic) -> Result<Vec<u8>> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        let session = self.session.clone();
        let id = characteristic_info.id;
        self.state
            .read_serialized(
                &self.device,
                ReadKey::Characteristic(id.clone()),
                || async move { Ok(session.read_characteristic_value(&id).await?) },
            )
            .await
    }

    async fn subscribe(&self, characteristic: &Characteristic) -> Result<()> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        Ok(self.session.start_notify(&characteristic_info.id).await?)
    }

    async fn unsubscribe(&self, characteristic: &Characteristic) -> Result<()> {
        let characteristic_info = self.characteristic_info(characteristic)?;
        match self.session.stop_notify(&characteristic_info.id).await {
            Err(BluetoothError::DbusError(e)) if is_no_notify_session(&e) => Ok(()),
            result => Ok(result?),
        }
    }

    async fn notifications(&self) -> Result<Pin<Box<dyn Stream<Item = ValueNotification> + Send>>> {
        let device_id = self.device.clone();
        let events = self.session.device_event_stream(&device_id).await?;
        let services = self.services.clone();
        // Keep the session's link-loss watcher alive for as long as this notification stream is
        // alive, even if the owning Manager/Adapter/Peripheral handles have been dropped.
        let state = self.state.clone();
        Ok(Box::pin(events.filter_map(move |event| {
            let _keep_watcher_alive = &state;
            ready(value_notification(event, &device_id, &services))
        })))
    }

    async fn read_rssi(&self) -> Result<i16> {
        let device_info = self.device_info().await?;
        device_info.rssi.ok_or(Error::NotConnected)
    }

    async fn write_descriptor(&self, descriptor: &Descriptor, data: &[u8]) -> Result<()> {
        let descriptor_info = self.descriptor_info(descriptor)?;
        Ok(self
            .session
            .write_descriptor_value(&descriptor_info.id, data)
            .await?)
    }

    async fn read_descriptor(&self, descriptor: &Descriptor) -> Result<Vec<u8>> {
        let descriptor_info = self.descriptor_info(descriptor)?;
        let session = self.session.clone();
        let id = descriptor_info.id;
        self.state
            .read_serialized(
                &self.device,
                ReadKey::Descriptor(id.clone()),
                || async move { Ok(session.read_descriptor_value(&id).await?) },
            )
            .await
    }
}

fn value_notification(
    event: BluetoothEvent,
    device_id: &DeviceId,
    services: &RwLock<DiscoveredServices>,
) -> Option<ValueNotification> {
    match event {
        BluetoothEvent::Characteristic {
            id,
            event: CharacteristicEvent::Value { value },
        } if id.service().device() == *device_id => {
            let (uuid, service_uuid) = *services.read().unwrap().characteristic_uuids.get(&id)?;
            Some(ValueNotification {
                uuid,
                service_uuid,
                value,
            })
        }
        _ => None,
    }
}

impl From<WriteType> for bluez_async::WriteType {
    fn from(write_type: WriteType) -> Self {
        match write_type {
            WriteType::WithoutResponse => bluez_async::WriteType::WithoutResponse,
            WriteType::WithResponse => bluez_async::WriteType::WithResponse,
        }
    }
}

impl From<MacAddress> for BDAddr {
    fn from(mac_address: MacAddress) -> Self {
        <[u8; 6]>::into(mac_address.into())
    }
}

impl From<DeviceId> for PeripheralId {
    fn from(device_id: DeviceId) -> Self {
        PeripheralId(device_id)
    }
}

impl From<bluez_async::AddressType> for AddressType {
    fn from(address_type: bluez_async::AddressType) -> Self {
        match address_type {
            bluez_async::AddressType::Public => AddressType::Public,
            bluez_async::AddressType::Random => AddressType::Random,
        }
    }
}

fn make_descriptor(
    info: &DescriptorInfo,
    characteristic_uuid: Uuid,
    service_uuid: Uuid,
) -> Descriptor {
    Descriptor {
        uuid: info.uuid,
        characteristic_uuid,
        service_uuid,
    }
}

fn make_characteristic(
    characteristic: &CharacteristicInternal,
    service_uuid: Uuid,
) -> Characteristic {
    let CharacteristicInternal { info, descriptors } = characteristic;
    Characteristic {
        uuid: info.uuid,
        properties: info.flags.into(),
        descriptors: descriptors
            .values()
            .map(|descriptor| make_descriptor(descriptor, info.uuid, service_uuid))
            .collect(),
        service_uuid,
    }
}

impl From<&ServiceInternal> for Service {
    fn from(service: &ServiceInternal) -> Self {
        Service {
            uuid: service.info.uuid,
            primary: service.info.primary,
            characteristics: service
                .characteristics
                .values()
                .map(|characteristic| make_characteristic(characteristic, service.info.uuid))
                .collect(),
        }
    }
}

impl From<CharacteristicFlags> for CharPropFlags {
    fn from(flags: CharacteristicFlags) -> Self {
        let mut result = CharPropFlags::default();
        if flags.contains(CharacteristicFlags::BROADCAST) {
            result.insert(CharPropFlags::BROADCAST);
        }
        if flags.contains(CharacteristicFlags::READ) {
            result.insert(CharPropFlags::READ);
        }
        if flags.contains(CharacteristicFlags::WRITE_WITHOUT_RESPONSE) {
            result.insert(CharPropFlags::WRITE_WITHOUT_RESPONSE);
        }
        if flags.contains(CharacteristicFlags::WRITE) {
            result.insert(CharPropFlags::WRITE);
        }
        if flags.contains(CharacteristicFlags::NOTIFY) {
            result.insert(CharPropFlags::NOTIFY);
        }
        if flags.contains(CharacteristicFlags::INDICATE) {
            result.insert(CharPropFlags::INDICATE);
        }
        if flags.contains(CharacteristicFlags::SIGNED_WRITE) {
            result.insert(CharPropFlags::AUTHENTICATED_SIGNED_WRITES);
        }
        if flags.contains(CharacteristicFlags::EXTENDED_PROPERTIES) {
            result.insert(CharPropFlags::EXTENDED_PROPERTIES);
        }
        result
    }
}

/// BlueZ tracks notify sessions per D-Bus client and rejects `StopNotify` when this client has none
/// (e.g. a repeated unsubscribe). There is nothing for this client to stop, so treat it as success.
fn is_no_notify_session(error: &dbus::Error) -> bool {
    error.name() == Some("org.bluez.Error.Failed")
        && error.message() == Some("No notify session started")
}

#[cfg(test)]
mod tests {
    use super::{DiscoveredServices, is_no_notify_session, value_notification};
    use crate::api::ValueNotification;
    use bluez_async::{BluetoothEvent, CharacteristicEvent, CharacteristicId};
    use std::collections::HashMap;
    use std::sync::RwLock;
    use uuid::Uuid;

    #[test]
    fn no_notify_session_error_is_recognised() {
        let error = dbus::Error::new_custom("org.bluez.Error.Failed", "No notify session started");
        assert!(is_no_notify_session(&error));
    }

    #[test]
    fn other_bluez_failures_are_not_recognised() {
        let error = dbus::Error::new_custom("org.bluez.Error.Failed", "Not connected");
        assert!(!is_no_notify_session(&error));
        let error =
            dbus::Error::new_custom("org.bluez.Error.NotPermitted", "No notify session started");
        assert!(!is_no_notify_session(&error));
    }

    fn characteristic_id(device: &str, characteristic: &str) -> CharacteristicId {
        let path = format!("/org/bluez/hci0/{}/service0022/{}", device, characteristic);
        serde_json::from_value(serde_json::json!({ "object_path": path })).unwrap()
    }

    fn value_event(id: &CharacteristicId) -> BluetoothEvent {
        BluetoothEvent::Characteristic {
            id: id.clone(),
            event: CharacteristicEvent::Value { value: vec![1, 2] },
        }
    }

    #[test]
    fn value_notification_is_labelled_by_characteristic_id() {
        let known = characteristic_id("dev_11_22_33_44_55_66", "char0033");
        let unknown = characteristic_id("dev_11_22_33_44_55_66", "char0044");
        let foreign = characteristic_id("dev_AA_BB_CC_DD_EE_FF", "char0033");
        let device_id = known.service().device();
        let uuid = Uuid::from_u128(0x2a37);
        let service_uuid = Uuid::from_u128(0x180d);
        let services = RwLock::new(DiscoveredServices {
            generation: 0,
            services: HashMap::new(),
            characteristic_uuids: HashMap::from([
                (known.clone(), (uuid, service_uuid)),
                (foreign.clone(), (uuid, service_uuid)),
            ]),
        });

        assert_eq!(
            value_notification(value_event(&known), &device_id, &services),
            Some(ValueNotification {
                uuid,
                service_uuid,
                value: vec![1, 2],
            })
        );
        assert_eq!(
            value_notification(value_event(&unknown), &device_id, &services),
            None
        );
        assert_eq!(
            value_notification(value_event(&foreign), &device_id, &services),
            None
        );
    }

    #[test]
    fn clearing_discovered_services_drops_notification_index() {
        let known = characteristic_id("dev_11_22_33_44_55_66", "char0033");
        let device_id = known.service().device();
        let uuid = Uuid::from_u128(0x2a37);
        let service_uuid = Uuid::from_u128(0x180d);
        let services = RwLock::new(DiscoveredServices {
            generation: 0,
            services: HashMap::new(),
            characteristic_uuids: HashMap::from([(known.clone(), (uuid, service_uuid))]),
        });

        assert!(value_notification(value_event(&known), &device_id, &services).is_some());
        services.write().unwrap().clear();
        assert_eq!(services.read().unwrap().generation(), 1);
        assert!(services.read().unwrap().services.is_empty());
        assert!(services.read().unwrap().characteristic_uuids.is_empty());
        assert_eq!(
            value_notification(value_event(&known), &device_id, &services),
            None
        );
    }

    fn build_services_map(
        char_id: &CharacteristicId,
        service_uuid: Uuid,
        char_uuid: Uuid,
    ) -> HashMap<Uuid, super::ServiceInternal> {
        use super::{CharacteristicInternal, ServiceInternal};
        use bluez_async::{CharacteristicFlags, CharacteristicInfo, ServiceInfo};

        let mut map = HashMap::new();
        map.insert(
            service_uuid,
            ServiceInternal {
                info: ServiceInfo {
                    id: char_id.service(),
                    uuid: service_uuid,
                    primary: true,
                },
                characteristics: HashMap::from([(
                    char_uuid,
                    CharacteristicInternal::new(
                        CharacteristicInfo {
                            id: char_id.clone(),
                            uuid: char_uuid,
                            flags: CharacteristicFlags::READ,
                            mtu: Some(23),
                        },
                        HashMap::new(),
                    ),
                )]),
            },
        );
        map
    }

    #[test]
    fn in_flight_discover_services_cannot_publish_after_invalidation() {
        use super::get_characteristic;

        let old_char = characteristic_id("dev_11_22_33_44_55_66", "char0033");
        let new_char = characteristic_id("dev_11_22_33_44_55_66", "char0099");
        let device_id = old_char.service().device();
        let char_uuid = Uuid::from_u128(0x2a37);
        let service_uuid = Uuid::from_u128(0x180d);

        let services = RwLock::new(DiscoveredServices::default());

        // Start discovery before invalidation (even while the cache is initially empty).
        let stale_gen = services.read().unwrap().generation();
        let stale_snapshot = build_services_map(&old_char, service_uuid, char_uuid);

        // Concurrent disconnect / fresh connect invalidates the cache and bumps generation.
        services.write().unwrap().clear();

        // Stale pre-invalidation snapshot must be rejected and must not resurrect old paths.
        assert!(
            !services
                .write()
                .unwrap()
                .publish_if_current(stale_gen, stale_snapshot.clone())
        );
        assert!(
            get_characteristic(
                &services.read().unwrap().services,
                &service_uuid,
                &char_uuid
            )
            .is_err()
        );
        assert_eq!(
            value_notification(value_event(&old_char), &device_id, &services),
            None
        );

        // Two concurrent discoveries on the SAME post-reconnect generation both publish cleanly.
        let fresh_gen = services.read().unwrap().generation();
        assert!(services.write().unwrap().publish_if_current(
            fresh_gen,
            build_services_map(&new_char, service_uuid, char_uuid)
        ));
        assert!(services.write().unwrap().publish_if_current(
            fresh_gen,
            build_services_map(&new_char, service_uuid, char_uuid)
        ));

        // A late stale commit must not overwrite the newer post-reconnect discovery either.
        assert!(
            !services
                .write()
                .unwrap()
                .publish_if_current(stale_gen, stale_snapshot)
        );
        assert_eq!(
            get_characteristic(
                &services.read().unwrap().services,
                &service_uuid,
                &char_uuid
            )
            .unwrap()
            .info
            .id,
            new_char
        );
        assert!(value_notification(value_event(&new_char), &device_id, &services).is_some());
        assert_eq!(
            value_notification(value_event(&old_char), &device_id, &services),
            None
        );
    }

    #[tokio::test]
    async fn fresh_connect_and_disconnect_invalidate_cache_across_sibling_handles() {
        use super::{SessionState, get_characteristic};
        use std::sync::Arc;
        use tokio::sync::Notify;

        let known = characteristic_id("dev_11_22_33_44_55_66", "char0033");
        let device_id = known.service().device();
        let uuid = Uuid::from_u128(0x2a37);
        let service_uuid = Uuid::from_u128(0x180d);

        let populate = |services: &RwLock<DiscoveredServices>| {
            let generation = services.read().unwrap().generation();
            let map = build_services_map(&known, service_uuid, uuid);
            assert!(
                services
                    .write()
                    .unwrap()
                    .publish_if_current(generation, map)
            );
        };

        let state = SessionState::new();
        let handle_a_services = state.discovered_services(&device_id);
        let handle_b_services = state.discovered_services(&device_id);
        assert!(Arc::ptr_eq(&handle_a_services, &handle_b_services));
        populate(&handle_a_services);

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let sa = state.clone();
        let da = device_id.clone();
        let a_services = handle_a_services.clone();
        let st = started.clone();
        let rel = release.clone();
        let initiator = tokio::spawn(async move {
            sa.connect_coordinated(
                &da,
                || async { Ok(false) },
                || {
                    a_services.write().unwrap().clear();
                    Ok(())
                },
                || async move {
                    st.notify_one();
                    rel.notified().await;
                    Ok(())
                },
                || async {},
            )
            .await
        });
        started.notified().await;

        let sb = state.clone();
        let db = device_id.clone();
        let b_services = handle_b_services.clone();
        let waiter = tokio::spawn(async move {
            sb.connect_coordinated(
                &db,
                || async { Ok(false) },
                || {
                    b_services.write().unwrap().clear();
                    Ok(())
                },
                || {
                    // Waiter must observe cleared services even before start_connect() completes.
                    assert!(
                        get_characteristic(
                            &b_services.read().unwrap().services,
                            &service_uuid,
                            &uuid
                        )
                        .is_err()
                    );
                    async { Ok(()) }
                },
                || async {},
            )
            .await
        });

        tokio::task::yield_now().await;
        release.notify_one();
        initiator.await.unwrap().unwrap();
        waiter.await.unwrap().unwrap();

        assert!(
            get_characteristic(
                &handle_b_services.read().unwrap().services,
                &service_uuid,
                &uuid
            )
            .is_err(),
            "waiter handle must not retain pre-reconnect CharacteristicId after fresh connect"
        );
        assert_eq!(
            value_notification(value_event(&known), &device_id, &handle_b_services),
            None
        );

        // Repopulate and verify disconnect() on one handle clears sibling handles immediately.
        populate(&handle_a_services);
        assert!(value_notification(value_event(&known), &device_id, &handle_b_services).is_some());
        handle_a_services.write().unwrap().clear();
        assert!(
            get_characteristic(
                &handle_b_services.read().unwrap().services,
                &service_uuid,
                &uuid
            )
            .is_err()
        );
        assert_eq!(
            value_notification(value_event(&known), &device_id, &handle_b_services),
            None
        );

        // Dropping all handles releases the Weak entry so a later lookup starts fresh.
        drop(handle_a_services);
        drop(handle_b_services);
        let fresh_services = state.discovered_services(&device_id);
        assert!(fresh_services.read().unwrap().services.is_empty());
    }

    #[tokio::test]
    async fn stateful_op_sequence_closes_stale_discovery_link_loss_and_concurrent_connect_races() {
        use super::{SessionState, get_characteristic};
        use bluez_async::DeviceEvent;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::sync::Notify;

        #[derive(Debug)]
        enum Op {
            /// Explicit `connect()` from one handle; starts a new BlueZ GATT object-path epoch
            /// whenever the simulated link was disconnected.
            Connect { handle: usize },
            /// Two handles concurrently call `connect()` while disconnected and both observe
            /// `is_connected() == false`; `winner` finishes connecting and discovers the new
            /// epoch's path before `laggard` resumes `connect_coordinated()`.
            ConcurrentConnectRace { winner: usize, laggard: usize },
            /// Begins `discover_services()` on `handle`, snapshotting the current cache generation
            /// and live BlueZ object path without publishing yet.
            DiscoverStart { handle: usize, slot: usize },
            /// Attempts to publish a previously snapshotted discovery `slot`.
            DiscoverCommit { slot: usize, expect_published: bool },
            /// Explicit `disconnect()` on `handle`.
            Disconnect { handle: usize },
            /// Autonomous BlueZ link loss (`DeviceEvent::Connected { connected: false }`) delivered
            /// with no `Adapter::events()` polling.
            LinkLoss,
            /// Autonomous BlueZ reconnect (e.g. external/auto-reconnect without btleplug
            /// `connect()`/`disconnect()`), assigning a fresh GATT path epoch.
            AutonomousReconnect,
        }

        let char_uuid = Uuid::from_u128(0x2a37);
        let service_uuid = Uuid::from_u128(0x180d);
        let device_str = "dev_11_22_33_44_55_66";
        let device_id = characteristic_id(device_str, "char0001").service().device();

        let (events_tx, events_rx) = futures::channel::mpsc::unbounded();
        let state = SessionState::spawn_link_loss_watcher(events_rx);

        // Two persistent sibling handles (e.g. main handle + notification stream handle).
        let handles = [
            state.discovered_services(&device_id),
            state.discovered_services(&device_id),
        ];

        // Shadow reference model of the live BlueZ link and expected cached path.
        let link_connected = Arc::new(AtomicBool::new(false));
        let mut bluez_epoch: u16 = 0;
        let mut live_char_id: Option<CharacteristicId> = None;
        let mut expected_cached_char: Option<CharacteristicId> = None;
        let mut all_seen_chars: Vec<CharacteristicId> = Vec::new();
        let mut inflight: HashMap<usize, (u64, CharacteristicId)> = HashMap::new();

        let next_epoch_char = |epoch: &mut u16, seen: &mut Vec<CharacteristicId>| {
            *epoch += 1;
            let cid = characteristic_id(device_str, &format!("char{:04x}", *epoch));
            seen.push(cid.clone());
            cid
        };

        let program = [
            // Race 1: In-flight discover_services() vs explicit disconnect + reconnect + fresh discovery.
            Op::Connect { handle: 0 },
            Op::DiscoverStart { handle: 0, slot: 0 },
            Op::Disconnect { handle: 1 },
            Op::Connect { handle: 1 },
            Op::DiscoverStart { handle: 1, slot: 1 },
            Op::DiscoverCommit {
                slot: 1,
                expect_published: true,
            },
            // Late commit of pre-disconnect slot 0 must fail and must NOT clobber slot 1's path.
            Op::DiscoverCommit {
                slot: 0,
                expect_published: false,
            },
            // Race 2: In-flight discovery + cached path vs autonomous BlueZ link loss & reconnect
            // without polling Adapter::events().
            Op::DiscoverStart { handle: 0, slot: 2 },
            Op::LinkLoss,
            Op::AutonomousReconnect,
            // Late commit of pre-link-loss slot 2 must fail; newly retrieved handle sees empty cache.
            Op::DiscoverCommit {
                slot: 2,
                expect_published: false,
            },
            // Fresh discovery on the autonomously reconnected epoch succeeds.
            Op::DiscoverStart { handle: 1, slot: 3 },
            Op::DiscoverCommit {
                slot: 3,
                expect_published: true,
            },
            // Race 3: Concurrent connect() A & B both see disconnected -> A connects & discovers ->
            // B resumes and must NOT clear A's newly discovered cache or arm withdrawal disconnect.
            Op::LinkLoss,
            Op::ConcurrentConnectRace {
                winner: 0,
                laggard: 1,
            },
        ];

        for (step, op) in program.into_iter().enumerate() {
            match op {
                Op::Connect { handle } => {
                    let was_connected = link_connected.load(Ordering::SeqCst);
                    let conn_flag = link_connected.clone();
                    let h_services = handles[handle].clone();
                    state
                        .connect_coordinated(
                            &device_id,
                            || {
                                let conn_flag = conn_flag.clone();
                                async move { Ok(conn_flag.load(Ordering::SeqCst)) }
                            },
                            || {
                                h_services.write().unwrap().clear();
                                Ok(())
                            },
                            || {
                                let conn_flag = conn_flag.clone();
                                async move {
                                    conn_flag.store(true, Ordering::SeqCst);
                                    Ok(())
                                }
                            },
                            || async {},
                        )
                        .await
                        .unwrap();
                    if !was_connected {
                        live_char_id = Some(next_epoch_char(&mut bluez_epoch, &mut all_seen_chars));
                        expected_cached_char = None;
                    }
                }
                Op::ConcurrentConnectRace { winner, laggard } => {
                    assert!(!link_connected.load(Ordering::SeqCst));
                    let laggard_checked = Arc::new(Notify::new());
                    let laggard_resume = Arc::new(Notify::new());
                    let laggard_calls = Arc::new(AtomicUsize::new(0));
                    let laggard_clears = Arc::new(AtomicUsize::new(0));
                    let laggard_dc = Arc::new(AtomicUsize::new(0));

                    let sl = state.clone();
                    let dl = device_id.clone();
                    let conn_l = link_connected.clone();
                    let l_services = handles[laggard].clone();
                    let checked = laggard_checked.clone();
                    let resume = laggard_resume.clone();
                    let calls = laggard_calls.clone();
                    let clears = laggard_clears.clone();
                    let dc = laggard_dc.clone();
                    let laggard_task = tokio::spawn(async move {
                        sl.connect_coordinated(
                            &dl,
                            || {
                                let conn_l = conn_l.clone();
                                let checked = checked.clone();
                                let resume = resume.clone();
                                let idx = calls.fetch_add(1, Ordering::SeqCst);
                                async move {
                                    let val = conn_l.load(Ordering::SeqCst);
                                    if idx == 0 {
                                        checked.notify_one();
                                        resume.notified().await;
                                    }
                                    Ok(val)
                                }
                            },
                            || {
                                clears.fetch_add(1, Ordering::SeqCst);
                                l_services.write().unwrap().clear();
                                Ok(())
                            },
                            || async { Ok(()) },
                            move || async move {
                                dc.fetch_add(1, Ordering::SeqCst);
                            },
                        )
                        .await
                    });

                    laggard_checked.notified().await;

                    // Winner completes connect() and discovers the fresh epoch's path.
                    let conn_w = link_connected.clone();
                    let w_services = handles[winner].clone();
                    state
                        .connect_coordinated(
                            &device_id,
                            || {
                                let conn_w = conn_w.clone();
                                async move { Ok(conn_w.load(Ordering::SeqCst)) }
                            },
                            || {
                                w_services.write().unwrap().clear();
                                Ok(())
                            },
                            || {
                                let conn_w = conn_w.clone();
                                async move {
                                    conn_w.store(true, Ordering::SeqCst);
                                    Ok(())
                                }
                            },
                            || async {},
                        )
                        .await
                        .unwrap();
                    let fresh_cid = next_epoch_char(&mut bluez_epoch, &mut all_seen_chars);
                    live_char_id = Some(fresh_cid.clone());
                    let w_gen = handles[winner].read().unwrap().generation();
                    assert!(handles[winner].write().unwrap().publish_if_current(
                        w_gen,
                        build_services_map(&fresh_cid, service_uuid, char_uuid),
                    ));
                    expected_cached_char = Some(fresh_cid);

                    // Now let laggard resume and finish.
                    laggard_resume.notify_one();
                    laggard_task.await.unwrap().unwrap();
                    assert_eq!(
                        laggard_calls.load(Ordering::SeqCst),
                        2,
                        "step {step}: laggard must re-evaluate is_connected() after winner's attempt"
                    );
                    assert_eq!(
                        laggard_clears.load(Ordering::SeqCst),
                        0,
                        "step {step}: laggard must not false-clear winner's fresh discovery"
                    );
                    assert_eq!(laggard_dc.load(Ordering::SeqCst), 0);
                }
                Op::DiscoverStart { handle, slot } => {
                    let start_gen = handles[handle].read().unwrap().generation();
                    let snap_cid = live_char_id
                        .clone()
                        .expect("DiscoverStart requires a connected BlueZ epoch");
                    inflight.insert(slot, (start_gen, snap_cid));
                }
                Op::DiscoverCommit {
                    slot,
                    expect_published,
                } => {
                    let (start_gen, snap_cid) = inflight.remove(&slot).unwrap();
                    let published = handles[0].write().unwrap().publish_if_current(
                        start_gen,
                        build_services_map(&snap_cid, service_uuid, char_uuid),
                    );
                    assert_eq!(
                        published, expect_published,
                        "step {step}: unexpected publish_if_current outcome for slot {slot}"
                    );
                    if published {
                        expected_cached_char = Some(snap_cid);
                    }
                }
                Op::Disconnect { handle } => {
                    handles[handle].write().unwrap().clear();
                    link_connected.store(false, Ordering::SeqCst);
                    live_char_id = None;
                    expected_cached_char = None;
                }
                Op::LinkLoss => {
                    let gen_before = handles[0].read().unwrap().generation();
                    link_connected.store(false, Ordering::SeqCst);
                    live_char_id = None;
                    expected_cached_char = None;
                    events_tx
                        .unbounded_send(BluetoothEvent::Device {
                            id: device_id.clone(),
                            event: DeviceEvent::Connected { connected: false },
                        })
                        .unwrap();
                    tokio::time::timeout(Duration::from_millis(200), async {
                        while handles[0].read().unwrap().generation() == gen_before {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect(
                        "link-loss watcher must invalidate cache without polling Adapter::events()",
                    );
                }
                Op::AutonomousReconnect => {
                    link_connected.store(true, Ordering::SeqCst);
                    live_char_id = Some(next_epoch_char(&mut bluez_epoch, &mut all_seen_chars));
                    events_tx
                        .unbounded_send(BluetoothEvent::Device {
                            id: device_id.clone(),
                            event: DeviceEvent::Connected { connected: true },
                        })
                        .unwrap();
                    tokio::task::yield_now().await;
                }
            }

            // Invariant check after EVERY Op across both sibling handles AND a freshly retrieved
            // third handle: exact match with expected_cached_char and ZERO stale-path resurrection.
            let freshly_retrieved = state.discovered_services(&device_id);
            for view in [&handles[0], &handles[1], &freshly_retrieved] {
                match &expected_cached_char {
                    Some(expected_cid) => {
                        let guard = view.read().unwrap();
                        let actual = get_characteristic(&guard.services, &service_uuid, &char_uuid)
                            .unwrap_or_else(|e| {
                                panic!("step {step}: expected cached characteristic {expected_cid:?}, got err: {e}")
                            });
                        assert_eq!(
                            &actual.info.id, expected_cid,
                            "step {step}: cached CharacteristicId must match latest valid epoch"
                        );
                        drop(guard);
                        assert!(
                            value_notification(value_event(expected_cid), &device_id, view)
                                .is_some(),
                            "step {step}: notification index must match expected epoch"
                        );
                    }
                    None => {
                        assert!(
                            get_characteristic(
                                &view.read().unwrap().services,
                                &service_uuid,
                                &char_uuid
                            )
                            .is_err(),
                            "step {step}: cache must be empty with zero stale paths"
                        );
                    }
                }
                for seen in &all_seen_chars {
                    if expected_cached_char.as_ref() != Some(seen) {
                        assert_eq!(
                            value_notification(value_event(seen), &device_id, view),
                            None,
                            "step {step}: stale path {seen:?} resurrected in notification index"
                        );
                    }
                }
            }
        }
    }
}
