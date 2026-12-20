use super::*;
use futures::StreamExt;
use std::task::Poll;
use std::time::Duration;

#[tokio::test]
async fn cancelled_connect_late_success_does_not_complete_deferred_waiters() {
    let uuid = Uuid::from_u128(0x1212);
    let (peripheral, mut internal) = new_test_internal(uuid);
    peripheral.set_state(CBPeripheralState::Connecting);
    let old = CoreBluetoothReplyFuture::default();
    let old_state = old.get_state_clone();
    internal.connected_future_state.push_back(old_state.clone());
    assert!(internal.cancel_connect_waiter(&old_state));
    let mut retry_a = CoreBluetoothReplyFuture::default();
    let mut retry_b = CoreBluetoothReplyFuture::default();
    internal
        .deferred_connect_future_state
        .push_back(retry_a.get_state_clone());
    internal
        .deferred_connect_future_state
        .push_back(retry_b.get_state_clone());
    let (sender, mut events) = mpsc::channel(4);
    assert!(internal.on_connect(uuid, &sender).await);
    assert!(events.try_recv().is_err());
    assert!(matches!(futures::poll!(&mut retry_a), Poll::Pending));
    assert!(matches!(futures::poll!(&mut retry_b), Poll::Pending));
    assert!(internal.finish_cancelled_connect_disconnect());
    assert_eq!(internal.connected_future_state.len(), 2);
    assert!(!internal.on_connect(uuid, &sender).await);
    assert!(
        matches!(events.next().await, Some(CoreBluetoothEvent::DeviceConnected { uuid: id }) if id == uuid)
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), retry_a).await,
        Ok(CoreBluetoothReply::Connected)
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), retry_b).await,
        Ok(CoreBluetoothReply::Connected)
    ));
    std::mem::forget(internal);
    std::mem::forget(peripheral);
}

#[tokio::test]
async fn cancelled_deferred_retry_does_not_start_another_connection() {
    let uuid = Uuid::from_u128(0x1414);
    let (peripheral, mut internal) = new_test_internal(uuid);
    peripheral.set_state(CBPeripheralState::Connecting);
    let old = CoreBluetoothReplyFuture::default();
    let old_state = old.get_state_clone();
    internal.connected_future_state.push_back(old_state.clone());
    assert!(internal.cancel_connect_waiter(&old_state));
    let retry = CoreBluetoothReplyFuture::default();
    let retry_state = retry.get_state_clone();
    internal
        .deferred_connect_future_state
        .push_back(retry_state.clone());
    assert!(!internal.cancel_connect_waiter(&retry_state));
    assert!(!internal.on_connection_failed(uuid, "old failure".into()));
    assert!(internal.connected_future_state.is_empty());
    assert!(internal.deferred_connect_future_state.is_empty());
    assert!(!internal.cancelling_connect);
    std::mem::forget(internal);
    std::mem::forget(peripheral);
}

#[tokio::test]
async fn cancelled_connect_failure_releases_only_remaining_deferred_waiter() {
    let uuid = Uuid::from_u128(0x1313);
    let (peripheral, mut internal) = new_test_internal(uuid);
    peripheral.set_state(CBPeripheralState::Connecting);
    let old = CoreBluetoothReplyFuture::default();
    let old_state = old.get_state_clone();
    internal.connected_future_state.push_back(old_state.clone());
    assert!(internal.cancel_connect_waiter(&old_state));
    let dropped = CoreBluetoothReplyFuture::default();
    let dropped_state = dropped.get_state_clone();
    let mut retry = CoreBluetoothReplyFuture::default();
    internal
        .deferred_connect_future_state
        .push_back(dropped_state.clone());
    internal
        .deferred_connect_future_state
        .push_back(retry.get_state_clone());
    assert!(!internal.cancel_connect_waiter(&dropped_state));
    assert!(internal.on_connection_failed(uuid, "old failure".into()));
    assert_eq!(internal.connected_future_state.len(), 1);
    assert!(matches!(futures::poll!(&mut retry), Poll::Pending));
    internal.complete_connect(CoreBluetoothReply::Connected);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), retry).await,
        Ok(CoreBluetoothReply::Connected)
    ));
    std::mem::forget(internal);
    std::mem::forget(peripheral);
}
