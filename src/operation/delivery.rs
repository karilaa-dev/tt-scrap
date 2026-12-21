//! The wire state describes duplicate safety. Internally a later album commit
//! must retain the fact that at least one earlier batch was acknowledged.
use super::{Delivery, MAX_ATTEMPTS, Terminal};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SendPhase {
    #[default]
    Preparing,
    Streaming,
    AwaitingAck,
    Confirmed,
    AwaitingNextAck,
    Rejected,
    Partial,
}

impl SendPhase {
    pub(super) fn can_retry(self) -> bool {
        matches!(self, Self::Preparing | Self::Streaming)
    }

    pub(super) fn start_upload(&mut self) {
        if *self == Self::Preparing {
            *self = Self::Streaming;
        }
    }

    /// A buffered send commits before the HTTP request starts. A streamed
    /// send commits only at the verified tail. Never replay an uncertain send.
    pub(super) fn commit(&mut self) -> bool {
        *self = match self {
            Self::Preparing | Self::Streaming => Self::AwaitingAck,
            Self::Confirmed => Self::AwaitingNextAck,
            _ => return false,
        };
        true
    }

    pub(super) fn confirm(&mut self) {
        if matches!(self, Self::AwaitingAck | Self::AwaitingNextAck) {
            *self = Self::Confirmed;
        }
    }

    pub(super) fn reject(&mut self) {
        *self = match *self {
            // An explicit rejection can arrive while the tail is withheld.
            Self::Streaming | Self::AwaitingAck => Self::Rejected,
            Self::AwaitingNextAck => Self::Partial,
            phase => phase,
        };
    }

    pub(super) fn terminal(
        self,
        attempt: u8,
        status: u16,
        outcome: &'static str,
        code: &'static str,
    ) -> Terminal {
        let delivery = match (self, outcome) {
            (_, "partial") | (Self::Partial | Self::AwaitingNextAck, _) => Delivery::Partial,
            (Self::Confirmed, "succeeded") => Delivery::Confirmed,
            (Self::Confirmed, _) => Delivery::Partial,
            (Self::Preparing, _) => Delivery::NotStarted,
            (Self::Streaming, _) => Delivery::Uncommitted,
            (Self::AwaitingAck, _) => Delivery::Unknown,
            (Self::Rejected, _) => Delivery::Rejected,
        };
        let outcome = match (delivery, outcome) {
            (Delivery::Partial, _) => "partial",
            (Delivery::Rejected, "rejected") => "rejected",
            (_, "rejected") => "failed",
            _ => outcome,
        };
        Terminal {
            kind: "terminal",
            attempt,
            max_attempts: MAX_ATTEMPTS,
            status,
            outcome,
            error_code: code,
            delivery_state: delivery,
            safe_to_retry: outcome != "succeeded"
                && matches!(
                    delivery,
                    Delivery::NotStarted | Delivery::Uncommitted | Delivery::Rejected
                ),
        }
    }
}
