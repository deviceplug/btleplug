use super::peripheral::{Peripheral, PeripheralId};
use super::session_state::SessionState;
use crate::api::{
    self, BDAddr, Central, CentralEvent, CentralState, RetrievePeripheralsOptions, ScanFilter,
};
use crate::{Error, Result};
use async_trait::async_trait;
use bluez_async::{
    AdapterEvent, AdapterId, BluetoothError, BluetoothEvent, BluetoothSession, DeviceEvent,
    DiscoveryFilter, Transport,
};
use futures::stream::{self, Stream, StreamExt};
use std::pin::Pin;

/// Implementation of [api::Central](crate::api::Central).
#[derive(Clone, Debug)]
pub struct Adapter {
    session: BluetoothSession,
    state: SessionState,
    adapter: AdapterId,
}

impl Adapter {
    pub(crate) fn new(session: BluetoothSession, state: SessionState, adapter: AdapterId) -> Self {
        Self {
            session,
            state,
            adapter,
        }
    }
}

/// BlueZ tracks discovery per D-Bus client and rejects `StartDiscovery` with
/// `org.bluez.Error.InProgress` when this client is already scanning. The scan
/// keeps running and bluez-async has already applied the new discovery filter
/// by then, so a repeated `start_scan` has achieved what the caller asked for;
/// treat it as success, matching the other backends.
fn is_discovery_in_progress(error: &dbus::Error) -> bool {
    error.name() == Some("org.bluez.Error.InProgress")
}

fn get_central_state(powered: bool) -> CentralState {
    match powered {
        true => CentralState::PoweredOn,
        false => CentralState::PoweredOff,
    }
}

fn matches_retrieval_options(
    candidate_id: &bluez_async::DeviceId,
    candidate_services: &[uuid::Uuid],
    connected: bool,
    options: &RetrievePeripheralsOptions,
) -> bool {
    let candidate_id = PeripheralId(candidate_id.clone());
    let service_match = connected && options.services.is_some();
    let services = if service_match {
        candidate_services
    } else {
        &[]
    };
    api::matches_retrieval_selectors(&candidate_id, services, options)
}

#[async_trait]
impl Central for Adapter {
    type Peripheral = Peripheral;

    async fn events(&self) -> Result<Pin<Box<dyn Stream<Item = CentralEvent> + Send>>> {
        // There's a race between getting this event stream and getting the current set of devices.
        // Get the stream first, on the basis that it's better to have a duplicate DeviceDiscovered
        // event than to miss one. It's unlikely to happen in any case.
        let events = self.session.adapter_event_stream(&self.adapter).await?;

        // Synthesise `DeviceDiscovered' and `DeviceConnected` events for existing peripherals.
        let devices = self.session.get_devices().await?;
        let adapter_id = self.adapter.clone();
        let initial_events = stream::iter(
            devices
                .into_iter()
                .filter(move |device| device.id.adapter() == adapter_id)
                .flat_map(|device| {
                    let peripheral_id: PeripheralId = device.id.into();
                    let mut events = vec![CentralEvent::DeviceDiscovered(peripheral_id.clone())];
                    if !device.services.is_empty() {
                        events.push(CentralEvent::ServicesAdvertisement {
                            id: peripheral_id.clone(),
                            services: device.services,
                        });
                    }
                    if device.connected {
                        events.push(CentralEvent::DeviceConnected(peripheral_id));
                    }
                    events.into_iter()
                }),
        );

        let session = self.session.clone();
        let adapter_id = self.adapter.clone();
        let events = events
            .filter_map(move |event| central_events(event, session.clone(), adapter_id.clone()))
            .flat_map(stream::iter);

        Ok(Box::pin(initial_events.chain(events)))
    }

    async fn start_scan(&self, filter: ScanFilter) -> Result<()> {
        let filter = DiscoveryFilter {
            service_uuids: filter.services,
            duplicate_data: Some(true),
            transport: Some(Transport::Le),
            ..Default::default()
        };
        match self
            .session
            .start_discovery_on_adapter_with_filter(&self.adapter, &filter)
            .await
        {
            Err(BluetoothError::DbusError(e)) if is_discovery_in_progress(&e) => Ok(()),
            result => Ok(result?),
        }
    }

    async fn stop_scan(&self) -> Result<()> {
        self.session
            .stop_discovery_on_adapter(&self.adapter)
            .await?;
        Ok(())
    }

    async fn peripherals(&self) -> Result<Vec<Peripheral>> {
        let devices = self.session.get_devices_on_adapter(&self.adapter).await?;
        Ok(devices
            .into_iter()
            .map(|device| Peripheral::new(self.session.clone(), self.state.clone(), device))
            .collect())
    }

    async fn retrieve_peripherals(
        &self,
        options: RetrievePeripheralsOptions,
    ) -> Result<Vec<Peripheral>> {
        let devices = self.session.get_devices_on_adapter(&self.adapter).await?;
        let devices = devices.into_iter().filter(|device| {
            matches_retrieval_options(&device.id, &device.services, device.connected, &options)
        });
        let devices = api::merge_retrieved_peripherals(devices, |device| device.id.clone());

        Ok(devices
            .into_iter()
            .map(|device| Peripheral::new(self.session.clone(), self.state.clone(), device))
            .collect())
    }

    async fn peripheral(&self, id: &PeripheralId) -> Result<Peripheral> {
        let device = self.session.get_device_info(&id.0).await.map_err(|e| {
            if let BluetoothError::DbusError(_) = e {
                Error::DeviceNotFound
            } else {
                e.into()
            }
        })?;
        Ok(Peripheral::new(
            self.session.clone(),
            self.state.clone(),
            device,
        ))
    }

    async fn add_peripheral(&self, _address: &PeripheralId) -> Result<Peripheral> {
        Err(Error::NotSupported(
            "Can't add a Peripheral from a PeripheralId".to_string(),
        ))
    }

    async fn clear_peripherals(&self) -> Result<()> {
        // BlueZ queries the daemon live; peripherals aren't cached locally.
        Ok(())
    }

    async fn adapter_info(&self) -> Result<String> {
        let adapter_info = self.session.get_adapter_info(&self.adapter).await?;
        Ok(format!("{} ({})", adapter_info.id, adapter_info.modalias))
    }

    async fn adapter_address(&self) -> Result<Option<BDAddr>> {
        let address: BDAddr = self
            .session
            .get_adapter_info(&self.adapter)
            .await?
            .mac_address
            .into();
        Ok((address != BDAddr::default()).then_some(address))
    }

    async fn adapter_state(&self) -> Result<CentralState> {
        let mut powered = false;
        if let Ok(info) = self.session.get_adapter_info(&self.adapter).await {
            powered = info.powered;
        }
        Ok(get_central_state(powered))
    }
}

impl From<BluetoothError> for Error {
    fn from(error: BluetoothError) -> Self {
        Error::Other(Box::new(error))
    }
}

async fn central_events(
    event: BluetoothEvent,
    session: BluetoothSession,
    adapter_id: AdapterId,
) -> Option<Vec<CentralEvent>> {
    match event {
        BluetoothEvent::Device {
            id,
            event: device_event,
        } if id.adapter() == adapter_id => match device_event {
            DeviceEvent::Discovered => {
                let peripheral_id: PeripheralId = id.clone().into();
                let mut events = vec![CentralEvent::DeviceDiscovered(peripheral_id.clone())];
                // BlueZ may already know the device's services (from cache or the
                // advertisement).  Emit a ServicesAdvertisement so listeners don't
                // have to wait for a separate PropertiesChanged signal that may
                // never arrive for cached devices.
                //
                // The lookup is only needed for that.  BlueZ announces a device just
                // once, so a failed lookup must not cost the DeviceDiscovered event.
                match session.get_device_info(&id).await {
                    Ok(device) if !device.services.is_empty() => {
                        events.push(CentralEvent::ServicesAdvertisement {
                            id: peripheral_id,
                            services: device.services,
                        });
                    }
                    Ok(_) => {}
                    Err(e) => {
                        log::debug!("Failed to get services of discovered {id:?}: {e}");
                    }
                }
                Some(events)
            }
            DeviceEvent::Connected { connected } => {
                if connected {
                    Some(vec![CentralEvent::DeviceConnected(id.into())])
                } else {
                    Some(vec![CentralEvent::DeviceDisconnected(id.into())])
                }
            }
            DeviceEvent::Rssi { rssi } => Some(vec![CentralEvent::RssiUpdate {
                id: id.into(),
                rssi,
            }]),
            DeviceEvent::ManufacturerData { manufacturer_data } => {
                Some(vec![CentralEvent::ManufacturerDataAdvertisement {
                    id: id.into(),
                    manufacturer_data,
                }])
            }
            DeviceEvent::ServiceData { service_data } => {
                Some(vec![CentralEvent::ServiceDataAdvertisement {
                    id: id.into(),
                    service_data,
                }])
            }
            DeviceEvent::Services { services } => Some(vec![CentralEvent::ServicesAdvertisement {
                id: id.into(),
                services,
            }]),
            _ => None,
        },
        BluetoothEvent::Adapter {
            id,
            event: AdapterEvent::Powered { powered },
        } if id == adapter_id => {
            let state = get_central_state(powered);
            Some(vec![CentralEvent::StateUpdate(state)])
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::is_discovery_in_progress;

    #[test]
    fn in_progress_error_is_recognised() {
        let error = dbus::Error::new_custom(
            "org.bluez.Error.InProgress",
            "Operation already in progress",
        );
        assert!(is_discovery_in_progress(&error));
    }

    #[test]
    fn other_bluez_errors_are_not_recognised() {
        let error =
            dbus::Error::new_custom("org.bluez.Error.Failed", "Operation already in progress");
        assert!(!is_discovery_in_progress(&error));
        let error = dbus::Error::new_custom("org.bluez.Error.NotReady", "Not ready");
        assert!(!is_discovery_in_progress(&error));
    }
}
