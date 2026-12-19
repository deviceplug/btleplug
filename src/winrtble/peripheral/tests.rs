use super::{
    MAX_ADVERTISED_SERVICES, Peripheral, add_advertised_services, advertisement_data_type,
    parse_advertised_name, parse_service_data, should_accept_name,
};
use crate::api::BDAddr;
use crate::api::bleuuid::{uuid_from_u16, uuid_from_u32};
use std::collections::HashSet;
use std::sync::Weak;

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
