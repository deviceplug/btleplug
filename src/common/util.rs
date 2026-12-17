// btleplug Source Code File
//
// Copyright 2020 Nonpolynomial. All rights reserved.
//
// Licensed under the BSD 3-Clause license. See LICENSE file in the project root
// for full license information.

use crate::api::ValueNotification;
use futures::stream::{Stream, StreamExt};
use log::warn;
use std::pin::Pin;
use tokio::sync::broadcast::Receiver;
use tokio_stream::wrappers::{BroadcastStream, errors::BroadcastStreamRecvError};

#[allow(dead_code)]
pub(crate) const NOTIFICATIONS_CHANNEL_CAPACITY: usize = 256;

#[allow(dead_code)]
pub fn notifications_stream_from_broadcast_receiver(
    receiver: Receiver<ValueNotification>,
) -> Pin<Box<dyn Stream<Item = ValueNotification> + Send>> {
    Box::pin(BroadcastStream::new(receiver).filter_map(|x| async move {
        match x {
            Ok(notification) => Some(notification),
            Err(BroadcastStreamRecvError::Lagged(skipped)) => {
                warn!("Notification stream lagged, skipped {skipped} notifications");
                None
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::broadcast;
    use uuid::Uuid;

    fn test_notification(index: usize) -> ValueNotification {
        ValueNotification {
            uuid: Uuid::from_u128(index as u128),
            service_uuid: Uuid::nil(),
            value: (index as u32).to_be_bytes().to_vec(),
        }
    }

    #[tokio::test]
    async fn notifications_stream_delivers_burst_beyond_legacy_capacity_without_drops() {
        const BURST_LEN: usize = 64;
        let (sender, receiver) = broadcast::channel(NOTIFICATIONS_CHANNEL_CAPACITY);
        let mut stream = notifications_stream_from_broadcast_receiver(receiver);

        for i in 0..BURST_LEN {
            sender.send(test_notification(i)).unwrap();
        }
        drop(sender);

        let mut received = Vec::with_capacity(BURST_LEN);
        while let Some(notification) = stream.next().await {
            received.push(notification);
        }

        assert_eq!(received.len(), BURST_LEN);
        for (i, notification) in received.into_iter().enumerate() {
            assert_eq!(notification, test_notification(i));
        }
    }

    #[tokio::test]
    async fn notifications_stream_recovers_after_capacity_overflow() {
        const { assert!(NOTIFICATIONS_CHANNEL_CAPACITY.is_power_of_two()) };
        const OVERFLOW: usize = 16;
        const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
        let (sender, receiver) = broadcast::channel(NOTIFICATIONS_CHANNEL_CAPACITY);
        let mut stream = notifications_stream_from_broadcast_receiver(receiver);

        for i in 0..(NOTIFICATIONS_CHANNEL_CAPACITY + OVERFLOW) {
            sender.send(test_notification(i)).unwrap();
        }

        for offset in 0..NOTIFICATIONS_CHANNEL_CAPACITY {
            let received = tokio::time::timeout(DRAIN_TIMEOUT, stream.next())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for retained notification {offset}"))
                .unwrap_or_else(|| panic!("stream ended early at retained notification {offset}"));
            assert_eq!(received, test_notification(OVERFLOW + offset));
        }

        let follow_up = test_notification(NOTIFICATIONS_CHANNEL_CAPACITY + OVERFLOW + 1);
        sender.send(follow_up.clone()).unwrap();
        drop(sender);

        assert_eq!(stream.next().await, Some(follow_up));
        assert!(stream.next().await.is_none());
    }
}
