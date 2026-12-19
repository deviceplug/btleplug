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

use crate::{Error, Result, api::ScanFilter, winrtble::utils};
use log::debug;
use std::{collections::HashMap, sync::Mutex};
use windows::{Devices::Bluetooth::Advertisement::*, Foundation::TypedEventHandler, core::Ref};

const MATCH_CACHE_CAPACITY: usize = 1024;

pub type AdvertisementEventHandler =
    Box<dyn Fn(&BluetoothLEAdvertisementReceivedEventArgs) -> windows::core::Result<()> + Send>;

#[derive(Debug)]
pub struct BLEWatcher {
    watcher: BluetoothLEAdvertisementWatcher,
    received_token: Option<i64>,
    /// Whether the adapter reports Coded (long-range) PHY support. Only then
    /// is `UseCodedPhy` requested: the setter succeeds on any adapter, and on
    /// one without Coded PHY the scan starts but never reports.
    coded_phy_supported: bool,
    use_coded_phy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodedPhyScan {
    Enabled,
    NotRequested,
    Unsupported,
}

impl CodedPhyScan {
    fn new(supported: bool, requested: bool) -> Self {
        match (requested, supported) {
            (false, _) => Self::NotRequested,
            (true, false) => Self::Unsupported,
            (true, true) => Self::Enabled,
        }
    }
}

impl From<windows::core::Error> for Error {
    fn from(err: windows::core::Error) -> Error {
        Error::Other(format!("{:?}", err).into())
    }
}

/// The addresses whose advertisements matched the service filter during this
/// scan, so that their scan responses are accepted as well. Holds the
/// `MATCH_CACHE_CAPACITY` most recently matched addresses: every device in
/// range shares the cache, so a full one must not turn new addresses away.
#[derive(Default)]
struct MatchCache {
    /// Address to the value of `matches` when it last matched.
    addresses: HashMap<u64, u64>,
    matches: u64,
}

impl MatchCache {
    fn record(&mut self, address: u64) {
        self.matches += 1;
        if self.addresses.len() >= MATCH_CACHE_CAPACITY
            && !self.addresses.contains_key(&address)
            && let Some(oldest) = self
                .addresses
                .iter()
                .min_by_key(|&(_, &m)| m)
                .map(|(&a, _)| a)
        {
            // Evict the least recently matched address. If it is still
            // around, its next matching advertisement, which precedes its
            // scan response, records it again.
            self.addresses.remove(&oldest);
        }
        self.addresses.insert(address, self.matches);
    }

    fn contains(&self, address: u64) -> bool {
        self.addresses.contains_key(&address)
    }
}

impl BLEWatcher {
    pub fn new(coded_phy_supported: bool) -> Result<Self> {
        let ad = BluetoothLEAdvertisementFilter::new()?;
        let watcher = BluetoothLEAdvertisementWatcher::Create(&ad)?;
        Ok(BLEWatcher {
            watcher,
            received_token: None,
            coded_phy_supported,
            use_coded_phy: false,
        })
    }

    pub fn set_use_coded_phy(&mut self, enabled: bool) {
        self.use_coded_phy = enabled;
    }

    pub fn start(
        &mut self,
        filter: ScanFilter,
        on_received: AdvertisementEventHandler,
    ) -> Result<()> {
        self.remove_received_handler()?;
        let ScanFilter { services } = filter;

        // Clear any OS-level service UUID filter from a previous scan.
        // We intentionally do NOT set service UUIDs on the OS filter: on some
        // Windows BLE drivers the 128-bit UUID filter silently drops matching
        // advertisements. Software filtering in the handler is used instead.
        let ad = self.watcher.AdvertisementFilter()?.Advertisement()?;
        ad.ServiceUuids()?.Clear()?;

        self.watcher
            .SetScanningMode(BluetoothLEScanningMode::Active)?;
        let _ = self.watcher.SetAllowExtendedAdvertisements(true);
        // Also receive on the Coded (long-range) PHY when requested and the
        // adapter supports it. `SetUseCodedPhy(true)` is accepted (and `Start`
        // succeeds) on adapters without Coded PHY as well, and the scan then
        // delivers no advertisements at all, so the capability check is the
        // guard rather than the setter's result. Set it on every scan: the
        // watcher is reused and the request can change between scans.
        let coded_phy = CodedPhyScan::new(self.coded_phy_supported, self.use_coded_phy);
        let _ = self
            .watcher
            .SetUseCodedPhy(coded_phy == CodedPhyScan::Enabled);
        debug!(
            "extended scanning enabled; coded PHY {}",
            match coded_phy {
                CodedPhyScan::Enabled => "enabled",
                CodedPhyScan::NotRequested => "not requested, disabled",
                CodedPhyScan::Unsupported => "requested but not supported by adapter, disabled",
            }
        );

        // Pre-convert the filter UUIDs once so the handler closure is cheap.
        let filter_guids: Vec<windows::core::GUID> = services.iter().map(utils::to_guid).collect();
        let matching_devices = Mutex::new(MatchCache::default());

        let handler: TypedEventHandler<
            BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementReceivedEventArgs,
        > = TypedEventHandler::new(
            move |_sender, args: Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
                if let Ok(args) = args.ok() {
                    // Software service-UUID filter.
                    if !filter_guids.is_empty() {
                        let address = args.BluetoothAddress().unwrap_or(0);
                        let mut is_match = false;

                        if let Ok(ad) = args.Advertisement()
                            && let Ok(ad_uuids) = ad.ServiceUuids()
                        {
                            let count = ad_uuids.Size().unwrap_or(0);
                            if count > 0 {
                                let advertised: Vec<windows::core::GUID> =
                                    (0..count).filter_map(|i| ad_uuids.GetAt(i).ok()).collect();
                                is_match = filter_guids.iter().any(|g| advertised.contains(g));
                            }
                        }

                        let mut cache = matching_devices.lock().unwrap();
                        if is_match {
                            cache.record(address);
                        } else if !matches!(
                            args.AdvertisementType(),
                            Ok(BluetoothLEAdvertisementType::ScanResponse)
                        ) || !cache.contains(address)
                        {
                            return Ok(());
                        }
                    }
                    on_received(args)?;
                }
                Ok(())
            },
        );

        self.received_token = Some(self.watcher.Received(&handler)?);
        self.watcher.Start()?;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        self.watcher.Stop()?;
        self.remove_received_handler()
    }

    fn remove_received_handler(&mut self) -> Result<()> {
        if let Some(token) = self.received_token.take() {
            self.watcher.RemoveReceived(token)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CodedPhyScan, MATCH_CACHE_CAPACITY, MatchCache};

    #[test]
    fn coded_phy_requires_request_and_adapter_support() {
        assert_eq!(CodedPhyScan::new(true, true), CodedPhyScan::Enabled);
        assert_eq!(CodedPhyScan::new(false, true), CodedPhyScan::Unsupported);
        assert_eq!(CodedPhyScan::new(true, false), CodedPhyScan::NotRequested);
        assert_eq!(CodedPhyScan::new(false, false), CodedPhyScan::NotRequested);
    }

    #[test]
    fn match_cache_is_bounded() {
        let mut cache = MatchCache::default();
        for address in 0..MATCH_CACHE_CAPACITY as u64 {
            cache.record(address);
        }
        cache.record(MATCH_CACHE_CAPACITY as u64);

        assert_eq!(cache.addresses.len(), MATCH_CACHE_CAPACITY);
        assert!(!cache.contains(0));
        assert!(cache.contains(MATCH_CACHE_CAPACITY as u64));
    }

    #[test]
    fn full_match_cache_evicts_least_recently_matched() {
        let mut cache = MatchCache::default();
        for address in 0..MATCH_CACHE_CAPACITY as u64 {
            cache.record(address);
        }
        cache.record(0);
        cache.record(MATCH_CACHE_CAPACITY as u64);

        assert_eq!(cache.addresses.len(), MATCH_CACHE_CAPACITY);
        assert!(cache.contains(0));
        assert!(!cache.contains(1));
        assert!(cache.contains(MATCH_CACHE_CAPACITY as u64));
    }
}
