use super::{
    MAX_ADVERTISED_SERVICES, Peripheral, add_advertised_services, advertisement_data_type,
    parse_advertised_name, parse_service_data, should_accept_name,
};
use crate::{
    Error, Result,
    api::{
        BDAddr, CentralEvent, Peripheral as _,
        bleuuid::{uuid_from_u16, uuid_from_u32},
    },
    common::adapter_manager::AdapterManager,
};
use futures::StreamExt;
use std::{
    collections::HashSet,
    future::pending,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;

#[test]
fn advertised_name_removes_only_nul_padding() {
    let name = parse_advertised_name(b" Device Name \0\0", true).unwrap();

    assert_eq!(name.value, " Device Name ");
    assert!(name.is_complete);
}

#[test]
fn advertised_name_rejects_empty_and_invalid_utf8() {
    assert!(parse_advertised_name(b"\0\0", false).is_none());
    assert!(parse_advertised_name(&[0xff], true).is_none());
}

#[test]
fn complete_name_cannot_be_replaced_by_short_name() {
    assert!(!should_accept_name(true, false));
    assert!(should_accept_name(true, true));
    assert!(should_accept_name(false, false));
    assert!(should_accept_name(false, true));
}

#[test]
fn display_escapes_control_characters_in_name() {
    let peripheral = Peripheral::new(Weak::new(), BDAddr::from([1, 2, 3, 4, 5, 6]));
    assert_eq!(peripheral.to_string(), "01:02:03:04:05:06 (unknown)");

    *peripheral.shared.local_name.write().unwrap() = Some("Bob's\n INFO \x1b[2K".to_string());
    assert_eq!(
        peripheral.to_string(),
        "01:02:03:04:05:06 \"Bob's\\n INFO \\u{1b}[2K\""
    );
}

#[test]
fn advertised_services_are_unioned() {
    let battery = uuid_from_u16(0x180F);
    let device_information = uuid_from_u16(0x180A);
    let mut tracked = HashSet::new();

    assert!(add_advertised_services(&mut tracked, [battery]));
    assert!(add_advertised_services(
        &mut tracked,
        [battery, device_information]
    ));
    assert!(!add_advertised_services(&mut tracked, [device_information]));
    assert_eq!(tracked, HashSet::from([battery, device_information]));
}

#[test]
fn advertised_services_are_bounded() {
    let mut tracked = HashSet::new();
    let first = (0..MAX_ADVERTISED_SERVICES as u32 - 1).map(uuid_from_u32);
    assert!(add_advertised_services(&mut tracked, first));

    // Only one more fits.
    let fits = uuid_from_u32(u32::MAX - 1);
    let dropped = uuid_from_u32(u32::MAX);
    assert!(add_advertised_services(&mut tracked, [fits, dropped]));
    assert!(!add_advertised_services(&mut tracked, [dropped]));

    assert_eq!(tracked.len(), MAX_ADVERTISED_SERVICES);
    assert!(tracked.contains(&uuid_from_u32(0)));
    assert!(tracked.contains(&fits));
    assert!(!tracked.contains(&dropped));
}

#[test]
fn parse_service_data_16bit_short_data_returns_none() {
    assert!(parse_service_data(advertisement_data_type::SERVICE_DATA_16_BIT_UUID, &[]).is_none());
    assert!(
        parse_service_data(advertisement_data_type::SERVICE_DATA_16_BIT_UUID, &[0x00]).is_none()
    );
}

#[test]
fn parse_service_data_16bit_valid_data() {
    let data = vec![0xAB, 0xCD, 0x01, 0x02, 0x03];
    let (uuid, rest) =
        parse_service_data(advertisement_data_type::SERVICE_DATA_16_BIT_UUID, &data).unwrap();
    assert_eq!(uuid, uuid_from_u16(0xCDAB));
    assert_eq!(rest, vec![0x01, 0x02, 0x03]);
}

#[test]
fn parse_service_data_32bit_short_data_returns_none() {
    assert!(
        parse_service_data(
            advertisement_data_type::SERVICE_DATA_32_BIT_UUID,
            &[0x00, 0x00, 0x00]
        )
        .is_none()
    );
}

#[test]
fn parse_service_data_32bit_valid_data() {
    let data = vec![0xAB, 0xCD, 0xEF, 0x00, 0x04, 0x05];
    let (uuid, rest) =
        parse_service_data(advertisement_data_type::SERVICE_DATA_32_BIT_UUID, &data).unwrap();
    assert_eq!(uuid, uuid_from_u32(0x00EFCDAB));
    assert_eq!(rest, vec![0x04, 0x05]);
}

#[test]
fn parse_service_data_128bit_short_data_returns_none() {
    assert!(
        parse_service_data(
            advertisement_data_type::SERVICE_DATA_128_BIT_UUID,
            &[0x00; 15]
        )
        .is_none()
    );
}

#[test]
fn parse_service_data_128bit_valid_data() {
    let data = [
        0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x0F, 0x18, 0x00,
        0x00, 0x99,
    ];
    let (uuid, rest) =
        parse_service_data(advertisement_data_type::SERVICE_DATA_128_BIT_UUID, &data).unwrap();
    assert_eq!(uuid, uuid_from_u16(0x180F));
    assert_eq!(rest, vec![0x99]);
}

#[test]
fn parse_service_data_unknown_type_returns_none() {
    assert!(parse_service_data(0xFF, &[0x01, 0x02]).is_none());
}

#[test]
fn new_peripheral_defers_connection_state_allocations() {
    let peripheral = Peripheral::new(Weak::new(), BDAddr::default());

    assert_eq!(peripheral.shared.ble_services.read().unwrap().capacity(), 0);
    assert!(peripheral.shared.notifications_channel.get().is_none());

    let sender1 = peripheral.notifications_sender() as *const _;
    assert!(peripheral.shared.notifications_channel.get().is_some());
    let sender2 = peripheral.notifications_sender() as *const _;
    assert_eq!(sender1, sender2);
}

#[tokio::test]
async fn pre_install_status_callbacks_do_not_mark_connected_or_emit_disconnect() {
    let manager = Arc::new(AdapterManager::default());
    let mut events = manager.event_stream();
    let peripheral = Peripheral::new(Arc::downgrade(&manager), BDAddr::from([1, 2, 3, 4, 5, 6]));

    let attempt_id = peripheral
        .shared
        .connection_state
        .lock()
        .unwrap()
        .allocate_attempt_id();
    let attempt_link_lost = AtomicBool::new(false);
    let attempt_mtu = AtomicU16::new(0);

    peripheral
        .shared
        .handle_connection_status_changed(attempt_id, &attempt_link_lost, true);
    assert!(!peripheral.shared.is_connected());
    assert!(!attempt_link_lost.load(Ordering::Acquire));

    peripheral
        .shared
        .handle_connection_status_changed(attempt_id, &attempt_link_lost, false);
    assert!(!peripheral.shared.is_connected());
    assert!(attempt_link_lost.load(Ordering::Acquire));

    let install_result =
        peripheral
            .shared
            .try_activate_attempt(attempt_id, &attempt_link_lost, &attempt_mtu, || ());
    assert!(matches!(install_result, Err(Error::NotConnected)));
    assert!(!peripheral.shared.is_connected());
    assert_eq!(
        peripheral.shared.connection_state.lock().unwrap().active_id,
        None
    );

    assert!(
        timeout(Duration::from_millis(20), events.next())
            .await
            .is_err(),
        "pre-install callbacks and rejected activation must not emit central events"
    );
}

#[tokio::test]
async fn stale_attempt_callbacks_are_ignored_after_activation_and_disconnect() {
    let manager = Arc::new(AdapterManager::default());
    let mut events = manager.event_stream();
    let address = BDAddr::from([10, 20, 30, 40, 50, 60]);
    let peripheral = Peripheral::new(Arc::downgrade(&manager), address);

    let attempt1 = peripheral
        .shared
        .connection_state
        .lock()
        .unwrap()
        .allocate_attempt_id();
    let lost1 = AtomicBool::new(false);
    let mtu1 = AtomicU16::new(0);
    peripheral
        .shared
        .handle_max_pdu_size_changed(attempt1, &mtu1, 185);
    assert_eq!(peripheral.mtu(), crate::api::DEFAULT_MTU_SIZE);

    peripheral
        .shared
        .try_activate_attempt(attempt1, &lost1, &mtu1, || ())
        .unwrap();
    assert!(peripheral.shared.is_connected());
    assert_eq!(peripheral.mtu(), 185);
    assert!(matches!(
        events.next().await,
        Some(CentralEvent::DeviceConnected(id)) if id == address.into()
    ));

    let attempt2 = peripheral
        .shared
        .connection_state
        .lock()
        .unwrap()
        .allocate_attempt_id();
    let lost2 = AtomicBool::new(false);
    let mtu2 = AtomicU16::new(0);
    peripheral
        .shared
        .handle_max_pdu_size_changed(attempt2, &mtu2, 247);
    assert_eq!(peripheral.mtu(), 185);

    peripheral
        .shared
        .try_activate_attempt(attempt2, &lost2, &mtu2, || ())
        .unwrap();
    assert_eq!(peripheral.mtu(), 247);
    assert!(matches!(
        events.next().await,
        Some(CentralEvent::DeviceConnected(id)) if id == address.into()
    ));

    let link_lost_rx = peripheral.shared.link_lost_gen.subscribe();
    peripheral
        .shared
        .handle_connection_status_changed(attempt1, &lost1, false);
    peripheral
        .shared
        .handle_max_pdu_size_changed(attempt1, &mtu1, 23);
    assert!(peripheral.shared.is_connected());
    assert_eq!(peripheral.mtu(), 247);
    assert!(!link_lost_rx.has_changed().unwrap());

    peripheral
        .shared
        .handle_max_pdu_size_changed(attempt2, &mtu2, 512);
    assert_eq!(peripheral.mtu(), 512);

    peripheral
        .shared
        .handle_connection_status_changed(attempt2, &lost2, false);
    assert!(!peripheral.shared.is_connected());
    assert!(link_lost_rx.has_changed().unwrap());
    assert!(matches!(
        events.next().await,
        Some(CentralEvent::DeviceDisconnected(id)) if id == address.into()
    ));

    peripheral.disconnect().await.unwrap();
    assert_eq!(
        peripheral.shared.connection_state.lock().unwrap().active_id,
        None
    );
    assert!(matches!(
        events.next().await,
        Some(CentralEvent::DeviceDisconnected(id)) if id == address.into()
    ));

    peripheral
        .shared
        .handle_connection_status_changed(attempt2, &lost2, false);
    assert!(
        timeout(Duration::from_millis(20), events.next())
            .await
            .is_err(),
        "stale callback after disconnect must not emit another DeviceDisconnected"
    );
}

#[tokio::test]
async fn disconnect_cancels_in_flight_connect_watcher() {
    let peripheral = Peripheral::new(Weak::new(), BDAddr::default());
    let mut disconnect_rx = peripheral.shared.disconnect_gen.subscribe();

    peripheral.disconnect().await.unwrap();

    assert!(disconnect_rx.has_changed().unwrap());
    assert!(disconnect_rx.changed().await.is_ok());
}

#[tokio::test]
async fn disconnect_ends_operation_holding_device_lock() {
    let peripheral = Peripheral::new(Weak::new(), BDAddr::default());
    let operation = peripheral.until_link_lost(async {
        let _device = peripheral.shared.device.lock().await;
        pending::<Result<()>>().await
    });

    let (operation, disconnect) = timeout(Duration::from_secs(5), async {
        tokio::join!(operation, peripheral.disconnect())
    })
    .await
    .expect("disconnect() waited for the device lock");

    assert!(matches!(operation, Err(Error::NotConnected)));
    assert!(disconnect.is_ok());
}

#[tokio::test]
async fn active_link_loss_cancels_until_link_lost_while_stale_attempt_does_not() {
    let peripheral = Peripheral::new(Weak::new(), BDAddr::default());
    let (active_id, stale_id) = {
        let mut state = peripheral.shared.connection_state.lock().unwrap();
        (state.allocate_attempt_id(), state.allocate_attempt_id())
    };
    let active_lost = AtomicBool::new(false);
    let stale_lost = AtomicBool::new(false);
    let mtu = AtomicU16::new(0);
    peripheral
        .shared
        .try_activate_attempt(active_id, &active_lost, &mtu, || ())
        .unwrap();

    let p = peripheral.clone();
    let task = tokio::spawn(async move {
        p.until_link_lost(async {
            let _device = p.shared.device.lock().await;
            pending::<Result<()>>().await
        })
        .await
    });

    tokio::task::yield_now().await;
    peripheral
        .shared
        .handle_connection_status_changed(stale_id, &stale_lost, false);
    tokio::task::yield_now().await;
    assert!(!task.is_finished());

    peripheral
        .shared
        .handle_connection_status_changed(active_id, &active_lost, false);
    let result = timeout(Duration::from_secs(5), task)
        .await
        .expect("active link loss must cancel in-flight operation")
        .unwrap();
    assert!(matches!(result, Err(Error::NotConnected)));
}

#[tokio::test]
async fn discover_services_returns_not_connected_when_disconnected() {
    let peripheral = Peripheral::new(Weak::new(), BDAddr::default());
    assert!(matches!(
        peripheral.discover_services().await,
        Err(Error::NotConnected)
    ));
}
