//! At-most-once steering within an active attempt, including socket reconnection.
//! A successful receipt proves a complete stdin write, not agent execution.

use std::{collections::HashMap, time::Duration};

use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use uuid::Uuid;

use crate::runner::TaskControl;

const MAX_RECEIPTS: usize = 256;
const WRITE_ACK_LIMIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SteerOutcome {
    Written,
    Unavailable,
    Unknown,
    Capacity,
}

impl SteerOutcome {
    pub(crate) fn response(self) -> (bool, &'static str) {
        match self {
            Self::Written => (true, "written_to_stdin"),
            Self::Unavailable => (false, "unsupported_or_stale"),
            Self::Unknown => (false, "steer_delivery_unknown"),
            Self::Capacity => (false, "steer_receipt_capacity"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct SteerCommand {
    pub command_id: Uuid,
    pub instruction: String,
    pub ack: oneshot::Sender<SteerOutcome>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SteerLedger {
    receipts: HashMap<Uuid, SteerOutcome>,
}

impl SteerLedger {
    pub(crate) async fn dispatch(
        &mut self,
        control: &mpsc::UnboundedSender<TaskControl>,
        command_id: Uuid,
        instruction: String,
    ) -> SteerOutcome {
        if let Some(receipt) = self.receipts.get(&command_id) {
            return *receipt;
        }
        // Do not evict IDs while this attempt may still receive a retransmission.
        if self.receipts.len() >= MAX_RECEIPTS {
            return SteerOutcome::Capacity;
        }
        self.receipts.insert(command_id, SteerOutcome::Unknown);
        let (ack, waiter) = oneshot::channel();
        let outcome = if control
            .send(TaskControl::Steer(SteerCommand {
                command_id,
                instruction,
                ack,
            }))
            .is_err()
        {
            SteerOutcome::Unavailable
        } else {
            match timeout(WRITE_ACK_LIMIT, waiter).await {
                Ok(Ok(outcome)) => outcome,
                _ => SteerOutcome::Unknown,
            }
        };
        self.receipts.insert(command_id, outcome);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retransmitted_command_does_not_write_twice_or_upgrade_unknown() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ledger = SteerLedger::default();
        let id = Uuid::new_v4();
        let (outcome, ()) = tokio::join!(ledger.dispatch(&tx, id, "first".into()), async {
            let Some(TaskControl::Steer(command)) = rx.recv().await else {
                panic!("expected steering command");
            };
            assert_eq!(command.command_id, id);
            assert_eq!(command.instruction, "first");
            assert!(command.ack.send(SteerOutcome::Written).is_ok());
        },);
        assert_eq!(outcome.response(), (true, "written_to_stdin"));
        assert_eq!(ledger.dispatch(&tx, id, "duplicate".into()).await, outcome);
        assert!(rx.try_recv().is_err());

        // A lost receipt can never be upgraded into a successful write.
        let id = Uuid::new_v4();
        let (outcome, ()) = tokio::join!(ledger.dispatch(&tx, id, "uncertain".into()), async {
            let Some(TaskControl::Steer(command)) = rx.recv().await else {
                panic!("expected steering command");
            };
            drop(command.ack);
        },);
        assert_eq!(outcome.response(), (false, "steer_delivery_unknown"));
        assert_eq!(ledger.dispatch(&tx, id, "duplicate".into()).await, outcome);
        assert!(rx.try_recv().is_err());
    }
}
