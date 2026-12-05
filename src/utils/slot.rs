use anyhow::{Context, Result};
use futures::StreamExt;
use std::collections::HashMap;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use yellowstone_grpc_client::GeyserGrpcClient;
use yellowstone_grpc_proto::geyser::SlotStatus;
use yellowstone_grpc_proto::prelude::{
    subscribe_update::UpdateOneof, CommitmentLevel, SubscribeRequest, SubscribeRequestFilterSlots,
};

#[derive(Debug, Clone, Copy)]
pub struct SlotSnapshot {
    pub value: u64,
    pub observed_at: Instant,
}

/// Publishes `slot` only when it is higher than the published slot.
/// A late first-shred event for an older slot must not move `slot_sent` back.
fn publish_slot(slot_tx: &watch::Sender<Option<SlotSnapshot>>, slot: u64) -> bool {
    slot_tx.send_if_modified(|current| {
        if current.is_some_and(|snapshot| slot <= snapshot.value) {
            return false;
        }
        *current = Some(SlotSnapshot {
            value: slot,
            observed_at: Instant::now(),
        });
        true
    })
}

/// Watches slot updates via gRPC subscription
pub async fn watch_slot(
    mut grpc_client: GeyserGrpcClient,
    slot_tx: watch::Sender<Option<SlotSnapshot>>,
    ready_tx: oneshot::Sender<()>,
    _commitment: CommitmentLevel,
) -> Result<()> {
    // Create subscription request for slots
    let mut slots_filter = HashMap::new();
    slots_filter.insert(
        "slots".to_string(),
        SubscribeRequestFilterSlots {
            filter_by_commitment: Some(false),
            interslot_updates: Some(true),
        },
    );

    let subscribe_request = SubscribeRequest {
        slots: slots_filter,
        ..Default::default()
    };

    let mut stream = grpc_client
        .subscribe_once(subscribe_request)
        .await
        .context("Failed to create slot subscription")?;
    let _ = ready_tx.send(());

    let mut message_count = 0u64;

    while let Some(message) = stream.next().await {
        message_count += 1;

        match message {
            Ok(msg) => {
                match msg.update_oneof {
                    Some(UpdateOneof::Slot(slot_update)) => {
                        // Only update slot on FIRST_SHRED_RECEIVED status
                        if let Ok(status) = SlotStatus::try_from(slot_update.status) {
                            if status == SlotStatus::SlotFirstShredReceived {
                                publish_slot(&slot_tx, slot_update.slot);
                            }
                        }
                    }
                    _ => {
                        // Ignore other update types
                    }
                }
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "[Slot Watcher] Fatal stream error after {:?} messages: {:?}",
                    message_count,
                    e
                ));
            }
        }
    }

    Err(anyhow::anyhow!(
        "[Slot Watcher] Stream ended after processing {:?} messages",
        message_count
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published(slot_rx: &watch::Receiver<Option<SlotSnapshot>>) -> Option<u64> {
        slot_rx.borrow().map(|snapshot| snapshot.value)
    }

    #[test]
    fn publishes_first_slot() {
        let (slot_tx, slot_rx) = watch::channel(None);
        assert!(publish_slot(&slot_tx, 100));
        assert_eq!(published(&slot_rx), Some(100));
    }

    #[test]
    fn publishes_higher_slot() {
        let (slot_tx, slot_rx) = watch::channel(None);
        publish_slot(&slot_tx, 100);
        assert!(publish_slot(&slot_tx, 101));
        assert_eq!(published(&slot_rx), Some(101));
    }

    #[test]
    fn ignores_older_and_repeated_slots() {
        let (slot_tx, mut slot_rx) = watch::channel(None);
        publish_slot(&slot_tx, 100);
        slot_rx.mark_unchanged();
        assert!(!publish_slot(&slot_tx, 95));
        assert!(!publish_slot(&slot_tx, 100));
        assert_eq!(published(&slot_rx), Some(100));
        assert!(!slot_rx.has_changed().unwrap());
    }
}
