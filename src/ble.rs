use anyhow::{anyhow, Result};
use async_trait::async_trait;
use btleplug::api::{
    Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::protocol::{
    decode_zone_name, protocol_id_to_uuid, Second83Protocol, Second86Protocol,
    BATTERY_LEVEL_CHAR_UUID,
};
use crate::traits::BleClient;

pub const MAX_FAILED_ACQUISITIONS: u32 = 5;
pub(crate) const BLE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

pub fn should_reinit(failed_acquisitions: u32) -> bool {
    failed_acquisitions >= MAX_FAILED_ACQUISITIONS
}

#[derive(Clone, Debug)]
pub struct AdapterSlot<M = Manager, A = Adapter> {
    manager: Option<M>,
    adapter: Option<A>,
    scan_active: bool,
    failed_acquisitions: u32,
}

impl<M, A> Default for AdapterSlot<M, A> {
    fn default() -> Self {
        Self {
            manager: None,
            adapter: None,
            scan_active: false,
            failed_acquisitions: 0,
        }
    }
}

impl<M, A> AdapterSlot<M, A> {
    /// Clear the cached adapter and retry state while retaining the BlueZ
    /// `Manager`. On Linux `btleplug::platform::Manager::new()` spawns a
    /// detached `dbus-tokio` background task whose D-Bus connection stays open
    /// for the life of the process, so recreating `Manager` on fifth-failure
    /// reinit leaks D-Bus connections until `dbus-daemon` hits
    /// `max_connections_per_user`.
    pub fn clear(&mut self) {
        self.adapter = None;
        self.scan_active = false;
        self.failed_acquisitions = 0;
    }

    pub fn clear_manager(&mut self) {
        self.manager = None;
        self.clear();
    }

    pub fn is_scan_active(&self) -> bool {
        self.scan_active
    }

    pub fn set_scan_active(&mut self, active: bool) {
        self.scan_active = active;
    }

    pub fn clear_scan_active_if_set(&mut self) -> bool {
        if !self.scan_active {
            return false;
        }
        self.scan_active = false;
        true
    }

    pub fn failed_acquisitions(&self) -> u32 {
        self.failed_acquisitions
    }

    pub fn record_acquisition_failure(&mut self) -> bool {
        self.failed_acquisitions = self.failed_acquisitions.saturating_add(1);
        should_reinit(self.failed_acquisitions)
    }

    pub fn record_acquisition_success(&mut self) {
        self.failed_acquisitions = 0;
    }
}

pub type SharedAdapter = Arc<Mutex<AdapterSlot>>;

fn lock_slot<M, A>(shared: &Arc<Mutex<AdapterSlot<M, A>>>) -> MutexGuard<'_, AdapterSlot<M, A>> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_dbus_transport_lost_message(message: &str) -> bool {
    message.contains("org.freedesktop.DBus.Error.Disconnected")
        || message.contains("D-Bus connection lost")
        || message.contains("Read/write failed")
        || message.contains("Sending message failed")
        || message.contains("Disconnected from D-Bus")
}

fn is_dbus_transport_lost(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| is_dbus_transport_lost_message(&cause.to_string()))
}

async fn take_stored<T>(stored: &tokio::sync::Mutex<Option<T>>) -> Option<T> {
    stored.lock().await.take()
}

async fn setup_central_with<M, A, FNew, FutNew, FAdapters, FutAdapters>(
    shared: &Arc<Mutex<AdapterSlot<M, A>>>,
    create_manager: FNew,
    list_adapter: FAdapters,
) -> Result<A>
where
    M: Clone,
    A: Clone,
    FNew: FnOnce() -> FutNew,
    FutNew: std::future::Future<Output = Result<M>>,
    FAdapters: FnOnce(&M) -> FutAdapters,
    FutAdapters: std::future::Future<Output = Result<A>>,
{
    if let Some(central) = lock_slot(shared).adapter.clone() {
        return Ok(central);
    }

    let cached_manager = lock_slot(shared).manager.clone();
    let manager = match cached_manager {
        Some(manager) => manager,
        None => {
            let manager = create_manager().await?;
            lock_slot(shared).manager = Some(manager.clone());
            manager
        }
    };

    let central = match list_adapter(&manager).await {
        Ok(central) => central,
        Err(err) => {
            if is_dbus_transport_lost(&err) {
                lock_slot(shared).clear_manager();
            }
            return Err(err);
        }
    };
    lock_slot(shared).adapter = Some(central.clone());
    Ok(central)
}

pub async fn setup_central(shared: &SharedAdapter) -> Result<Adapter> {
    setup_central_with(
        shared,
        || async { Manager::new().await.map_err(anyhow::Error::from) },
        |manager: &Manager| {
            let manager = manager.clone();
            async move {
                manager
                    .adapters()
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| anyhow!("No adapters found"))
            }
        },
    )
    .await
}

pub async fn stop_scan_if_active(central: &Adapter, shared: &SharedAdapter) {
    if !lock_slot(shared).clear_scan_active_if_set() {
        return;
    }
    match time::timeout(BLE_CLEANUP_TIMEOUT, central.stop_scan()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("Failed to stop BLE scan: {}", e),
        Err(_) => warn!(
            "Timed out stopping BLE scan after {}s",
            BLE_CLEANUP_TIMEOUT.as_secs()
        ),
    }
}

async fn bounded_disconnect_peripheral(peripheral: Peripheral) {
    match time::timeout(BLE_CLEANUP_TIMEOUT, peripheral.disconnect()).await {
        Ok(Ok(())) => debug!("BLE peripheral disconnected"),
        Ok(Err(e)) => debug!("BLE peripheral disconnect returned error (ignored): {}", e),
        Err(_) => warn!(
            "Timed out disconnecting BLE peripheral after {}s",
            BLE_CLEANUP_TIMEOUT.as_secs()
        ),
    }
}

pub struct BtleplugClient {
    shared_adapter: SharedAdapter,
    peripheral: tokio::sync::Mutex<Option<Peripheral>>,
    cleanup_started: AtomicBool,
}

impl BtleplugClient {
    pub async fn new(shared_adapter: SharedAdapter) -> Result<Self> {
        setup_central(&shared_adapter).await?;
        Ok(Self {
            shared_adapter,
            peripheral: tokio::sync::Mutex::new(None),
            cleanup_started: AtomicBool::new(false),
        })
    }

    async fn get_peripheral(&self) -> Result<Peripheral> {
        self.peripheral
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("Not connected"))
    }

    async fn take_peripheral(&self) -> Option<Peripheral> {
        take_stored(&self.peripheral).await
    }

    async fn find_characteristic(
        &self,
        peripheral: &Peripheral,
        uuid_str: &str,
    ) -> Result<Characteristic> {
        let target_uuid = Uuid::parse_str(uuid_str)?;
        for service in peripheral.services() {
            for char in service.characteristics {
                if char.uuid == target_uuid {
                    return Ok(char);
                }
            }
        }
        Err(anyhow!("Characteristic {} not found", uuid_str))
    }
}

#[async_trait]
impl BleClient for BtleplugClient {
    async fn connect(&self, address: &str) -> Result<()> {
        let central = setup_central(&self.shared_adapter).await?;
        stop_scan_if_active(&central, &self.shared_adapter).await;

        info!("Starting BLE scan for {}...", address);
        lock_slot(&self.shared_adapter).set_scan_active(true);
        match central.start_scan(ScanFilter::default()).await {
            Ok(_) => debug!("Scan started successfully"),
            Err(e) => {
                let err_msg = format!("{:?}", e);
                if err_msg.contains("AlreadyInProgress")
                    || err_msg.contains("already in progress")
                    || err_msg.contains("Operation already in progress")
                {
                    info!(
                        "BLE scan already in progress (matched: {}), continuing to search...",
                        err_msg
                    );
                } else {
                    lock_slot(&self.shared_adapter).set_scan_active(false);
                    return Err(anyhow!("Scan error: {}", err_msg));
                }
            }
        }

        time::sleep(Duration::from_secs(10)).await;
        stop_scan_if_active(&central, &self.shared_adapter).await;

        let peripherals_res = central.peripherals().await;
        stop_scan_if_active(&central, &self.shared_adapter).await;
        let peripherals = match peripherals_res {
            Ok(peripherals) => peripherals,
            Err(e) => return Err(anyhow!("Peripheral enumeration error: {}", e)),
        };

        for p in peripherals {
            if p.address().to_string() == address {
                stop_scan_if_active(&central, &self.shared_adapter).await;
                info!("Found device {}, connecting...", address);
                if let Err(e) = p.connect().await {
                    stop_scan_if_active(&central, &self.shared_adapter).await;
                    return Err(anyhow!("Connect error: {}", e));
                }
                stop_scan_if_active(&central, &self.shared_adapter).await;

                info!("Connected to {}. Discovering services...", address);
                if let Err(e) = p.discover_services().await {
                    stop_scan_if_active(&central, &self.shared_adapter).await;
                    return Err(anyhow!("Service discovery error: {}", e));
                }
                stop_scan_if_active(&central, &self.shared_adapter).await;

                info!("Services discovered for {}.", address);
                if let Some(old_peripheral) = take_stored(&self.peripheral).await {
                    bounded_disconnect_peripheral(old_peripheral).await;
                }
                let mut lock = self.peripheral.lock().await;
                *lock = Some(p);
                self.cleanup_started.store(false, Ordering::Release);
                return Ok(());
            }
        }

        stop_scan_if_active(&central, &self.shared_adapter).await;
        Err(anyhow!("Device {} not found", address))
    }

    async fn is_connected(&self) -> bool {
        if let Some(p) = self.peripheral.lock().await.as_ref() {
            p.is_connected().await.unwrap_or(false)
        } else {
            false
        }
    }

    async fn disconnect(&self) -> Result<()> {
        if self.cleanup_started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }

        let peripheral = self.take_peripheral().await;
        let scan_active = lock_slot(&self.shared_adapter).is_scan_active();

        if peripheral.is_some() || scan_active {
            match time::timeout(BLE_CLEANUP_TIMEOUT, setup_central(&self.shared_adapter)).await {
                Ok(Ok(central)) => stop_scan_if_active(&central, &self.shared_adapter).await,
                Ok(Err(e)) => debug!("Unable to obtain BLE adapter for cleanup: {}", e),
                Err(_) => warn!(
                    "Timed out obtaining BLE adapter for cleanup after {}s",
                    BLE_CLEANUP_TIMEOUT.as_secs()
                ),
            }
        }

        if let Some(peripheral) = peripheral {
            bounded_disconnect_peripheral(peripheral).await;
        }

        Ok(())
    }

    async fn read_protocol_83(&self) -> Result<Second83Protocol> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, &protocol_id_to_uuid(65411))
            .await?;
        let data = p.read(&char).await?;
        debug!("Read protocol 83: {}", hex::encode(&data));
        Second83Protocol::from_bytes(&data)
    }

    async fn read_status(&self) -> Result<Vec<u8>> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, &protocol_id_to_uuid(65410))
            .await?;
        let data = p.read(&char).await?;
        debug!("Read status: {}", hex::encode(&data));
        Ok(data)
    }

    async fn write_protocol_83(&self, data: &Second83Protocol) -> Result<()> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, &protocol_id_to_uuid(65411))
            .await?;
        let bytes = data.to_bytes();
        debug!("Writing protocol 83: {}", hex::encode(&bytes));
        p.write(&char, &bytes, WriteType::WithResponse)
            .await
            .map_err(|e| anyhow!(e))
    }

    async fn write_protocol_86(&self, data: &Second86Protocol) -> Result<()> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, &protocol_id_to_uuid(65414))
            .await?;
        let bytes = data.to_bytes();
        debug!("Writing protocol 86: {}", hex::encode(&bytes));
        p.write(&char, &bytes, WriteType::WithResponse)
            .await
            .map_err(|e| anyhow!(e))
    }

    async fn write_protocol_8b(&self, data: &Second86Protocol) -> Result<()> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, &protocol_id_to_uuid(65419))
            .await?;
        let bytes = data.to_bytes();
        debug!("Writing protocol 8b: {}", hex::encode(&bytes));
        p.write(&char, &bytes, WriteType::WithResponse)
            .await
            .map_err(|e| anyhow!(e))
    }

    async fn read_battery(&self) -> Result<u8> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, BATTERY_LEVEL_CHAR_UUID)
            .await?;
        let data = p.read(&char).await?;
        debug!("Read battery: {}", hex::encode(&data));
        data.first()
            .cloned()
            .ok_or_else(|| anyhow!("Battery data empty"))
    }

    async fn read_zone1_name(&self) -> Result<String> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, "0000ff90-0000-1000-8000-00805f9b34fb")
            .await?;
        let data = p.read(&char).await?;
        debug!("Read zone 1 name: {}", hex::encode(&data));
        decode_zone_name(&data)
    }

    async fn read_zone2_name(&self) -> Result<String> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, "0000ff91-0000-1000-8000-00805f9b34fb")
            .await?;
        let data = p.read(&char).await?;
        debug!("Read zone 2 name: {}", hex::encode(&data));
        decode_zone_name(&data)
    }

    async fn write_password(&self, password: &[u8; 4]) -> Result<()> {
        let p = self.get_peripheral().await?;
        let char = self
            .find_characteristic(&p, "0000ff81-0000-1000-8000-00805f9b34fb")
            .await?;
        debug!("Writing password to ff81");
        p.write(&char, password, WriteType::WithResponse)
            .await
            .map_err(|e| anyhow!(e))
    }

    async fn subscribe_notifications(
        &self,
        uuid_str: &str,
    ) -> Result<tokio::sync::mpsc::Receiver<Vec<u8>>> {
        let p = self.get_peripheral().await?;
        let char = self.find_characteristic(&p, uuid_str).await?;
        p.subscribe(&char).await?;
        let mut stream = p.notifications().await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let target = char.uuid;
        tokio::spawn(async move {
            while let Some(notif) = stream.next().await {
                if notif.uuid == target && tx.send(notif.value).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stored_peripheral_slot_is_taken_exactly_once() {
        let stored = tokio::sync::Mutex::new(Some(42_u8));

        assert_eq!(take_stored(&stored).await, Some(42));
        assert_eq!(take_stored(&stored).await, None);
    }

    #[test]
    fn adapter_slot_defaults_to_empty_and_inactive() {
        let slot = AdapterSlot::<u32, u32>::default();
        assert!(slot.adapter.is_none());
        assert!(!slot.is_scan_active());
        assert_eq!(slot.failed_acquisitions(), 0);
    }

    #[test]
    fn adapter_slot_tracks_scan_active_and_clear_resets_state() {
        let mut slot = AdapterSlot::<u32, u32>::default();
        slot.set_scan_active(true);
        assert!(slot.is_scan_active());

        slot.record_acquisition_failure();
        assert_eq!(slot.failed_acquisitions(), 1);

        slot.set_scan_active(false);
        assert!(!slot.is_scan_active());

        slot.set_scan_active(true);
        slot.clear();
        assert!(slot.adapter.is_none());
        assert!(!slot.is_scan_active());
        assert_eq!(slot.failed_acquisitions(), 0);
    }

    #[test]
    fn abort_mid_sleep_preserves_scan_active_until_next_connect_cleanup() {
        let shared = SharedAdapter::default();
        {
            let mut slot = lock_slot(&shared);
            slot.set_scan_active(true);
        }

        // Simulate ConnectionGuard::drop aborting mid-sleep: no cleanup call runs.
        assert!(lock_slot(&shared).is_scan_active());

        let stopped = lock_slot(&shared).clear_scan_active_if_set();
        assert!(stopped, "next connect cleanup must stop stale discovery");
        assert!(!lock_slot(&shared).is_scan_active());
    }

    #[test]
    fn five_failed_acquisitions_trigger_reinit_without_escalation() {
        let mut slot = AdapterSlot::<u32, u32>::default();
        slot.set_scan_active(true);
        for failed in 1..MAX_FAILED_ACQUISITIONS {
            assert!(!slot.record_acquisition_failure(), "reinit at {failed}");
        }
        assert!(slot.record_acquisition_failure());
        assert_eq!(slot.failed_acquisitions(), MAX_FAILED_ACQUISITIONS);

        slot.clear();
        assert!(slot.adapter.is_none());
        assert!(!slot.is_scan_active());
        assert_eq!(slot.failed_acquisitions(), 0);
    }

    #[test]
    fn success_resets_failed_acquisition_count() {
        let mut slot = AdapterSlot::<u32, u32>::default();
        for _ in 0..4 {
            assert!(!slot.record_acquisition_failure());
        }
        assert_eq!(slot.failed_acquisitions(), 4);

        slot.record_acquisition_success();
        assert_eq!(slot.failed_acquisitions(), 0);

        for failed in 1..=MAX_FAILED_ACQUISITIONS {
            let should_reinit = slot.record_acquisition_failure();
            assert_eq!(should_reinit, failed == MAX_FAILED_ACQUISITIONS);
        }
    }

    #[test]
    fn should_reinit_is_thresholded_at_five() {
        assert!(!should_reinit(0));
        assert!(!should_reinit(MAX_FAILED_ACQUISITIONS - 1));
        assert!(should_reinit(MAX_FAILED_ACQUISITIONS));
        assert!(should_reinit(MAX_FAILED_ACQUISITIONS + 1));
    }

    #[test]
    fn lock_slot_recovers_from_poisoned_mutex() {
        let shared = SharedAdapter::default();
        let shared_for_panic = Arc::clone(&shared);
        let result = std::thread::spawn(move || {
            let mut guard = lock_slot(&shared_for_panic);
            guard.set_scan_active(true);
            panic!("simulated panic while holding AdapterSlot lock");
        })
        .join();
        assert!(result.is_err());

        let mut recovered = lock_slot(&shared);
        assert!(recovered.is_scan_active());
        recovered.clear();
        assert!(!recovered.is_scan_active());
        assert!(recovered.adapter.is_none());
    }

    #[tokio::test]
    async fn repeated_reinit_clears_adapter_without_recreating_manager() {
        let shared: Arc<Mutex<AdapterSlot<u32, u32>>> =
            Arc::new(Mutex::new(AdapterSlot::default()));
        let manager_creates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let adapter_lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        for iteration in 0..300u32 {
            let mgr_cnt = Arc::clone(&manager_creates);
            let adp_cnt = Arc::clone(&adapter_lookups);

            let adapter = setup_central_with(
                &shared,
                || async move {
                    mgr_cnt.fetch_add(1, Ordering::SeqCst);
                    Ok(1u32)
                },
                |_| async move {
                    adp_cnt.fetch_add(1, Ordering::SeqCst);
                    Ok(iteration)
                },
            )
            .await
            .unwrap();

            assert_eq!(adapter, iteration);
            lock_slot(&shared).clear();
        }

        assert_eq!(manager_creates.load(Ordering::SeqCst), 1);
        assert_eq!(adapter_lookups.load(Ordering::SeqCst), 300);
    }

    #[tokio::test]
    async fn transient_adapter_error_retains_manager_while_transport_loss_clears_it() {
        let shared: Arc<Mutex<AdapterSlot<u32, u32>>> =
            Arc::new(Mutex::new(AdapterSlot::default()));
        let manager_creates = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let err = setup_central_with(
            &shared,
            || {
                let mgr_cnt = Arc::clone(&manager_creates);
                async move { Ok(mgr_cnt.fetch_add(1, Ordering::SeqCst) as u32 + 1) }
            },
            |_| async { Err(anyhow!("No adapters found")) },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("No adapters found"));
        assert_eq!(lock_slot(&shared).manager, Some(1));

        let adapter = setup_central_with(
            &shared,
            || {
                let mgr_cnt = Arc::clone(&manager_creates);
                async move { Ok(mgr_cnt.fetch_add(1, Ordering::SeqCst) as u32 + 1) }
            },
            |m| {
                let m = *m;
                async move { Ok(m * 10) }
            },
        )
        .await
        .unwrap();
        assert_eq!(adapter, 10);
        assert_eq!(manager_creates.load(Ordering::SeqCst), 1);

        lock_slot(&shared).clear();
        let err = setup_central_with(
            &shared,
            || {
                let mgr_cnt = Arc::clone(&manager_creates);
                async move { Ok(mgr_cnt.fetch_add(1, Ordering::SeqCst) as u32 + 1) }
            },
            |_| async { Err(anyhow!("D-Bus connection lost")) },
        )
        .await
        .unwrap_err();
        assert!(is_dbus_transport_lost(&err));
        assert!(lock_slot(&shared).manager.is_none());
        assert!(lock_slot(&shared).adapter.is_none());
    }
}
