//! Account restrictions outlive session changes. Renewal failures are
//! short-lived and shared only by callers using the rejected credentials.
use super::{response::login_error, store::Stored};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use std::time::Duration;

// Keep the storage columns independent. Disabled accounts can also carry a
// throttle that must survive verification of a replacement session.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Availability {
    Disabled,
    Cooling(Duration),
    Ready,
}

impl Availability {
    pub(super) fn check(self) -> Result<()> {
        match self {
            Self::Disabled => Err(login_error("session_expired")),
            Self::Cooling(wait) => Err(login_error("upstream_rate_limited").limited(wait)),
            Self::Ready => Ok(()),
        }
    }
}

impl Stored {
    pub(super) fn availability(&self, now: DateTime<Utc>) -> Availability {
        if self.dead {
            Availability::Disabled
        } else if let Some(until) = self.cooldown.filter(|t| *t > now) {
            Availability::Cooling((until - now).to_std().expect("future cooldown"))
        } else {
            Availability::Ready
        }
    }

    pub(super) fn extend_cooldown(&mut self, until: DateTime<Utc>) -> bool {
        if self.cooldown >= Some(until) {
            return false;
        }
        self.cooldown = Some(until);
        true
    }

    pub(super) fn disable_session(&mut self, rejected: &str, reason: &str) -> bool {
        if self.auth != rejected {
            return false;
        }
        self.dead = true;
        if self.reason.is_empty() || self.reason == "session_expired" {
            self.reason = reason.into();
        }
        true
    }

    pub(super) fn revive(&mut self) {
        self.dead = false;
        self.reason.clear();
    }
}

#[derive(Default)]
pub(super) enum Refresh {
    #[default]
    Ready,
    RenewedUntil(DateTime<Utc>),
    Failed {
        until: DateTime<Utc>,
        error: Error,
    },
}

impl Refresh {
    pub(super) fn failure(error: Error, now: DateTime<Utc>) -> Self {
        let delay = error
            .cooldown
            .unwrap_or_default()
            .max(Duration::from_secs(60));
        Self::Failed {
            until: now + chrono::Duration::from_std(delay).unwrap(),
            error,
        }
    }

    pub(super) fn check(&self, now: DateTime<Utc>) -> Result<()> {
        match self {
            // A rejection of the replacement token must not cause a login loop.
            Self::RenewedUntil(until) if *until > now => Err(login_error("session_expired")),
            Self::Failed { until, error } if *until > now => {
                let mut error = error.clone();
                if error.cooldown.is_some() {
                    error.cooldown = (*until - now).to_std().ok();
                }
                Err(error)
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_is_session_scoped_but_throttling_survives_verified_replacement() {
        let now = Utc::now();
        let until = now + chrono::Duration::minutes(5);
        let mut row = Stored {
            auth: "current".into(),
            ..Default::default()
        };
        assert!(!row.disable_session("old", "session_expired"));
        assert_eq!(row.availability(now), Availability::Ready);
        assert!(row.extend_cooldown(until));
        assert!(!row.extend_cooldown(now));
        assert!(row.disable_session("current", "session_expired"));
        assert!(row.disable_session("current", "challenge_required"));
        assert!(row.disable_session("current", "session_expired"));
        assert_eq!(row.reason, "challenge_required");
        assert_eq!(row.availability(now), Availability::Disabled);
        row.revive();
        assert_eq!(
            row.availability(now),
            Availability::Cooling(Duration::from_secs(300))
        );
        assert_eq!(row.availability(until), Availability::Ready);
    }

    #[test]
    fn renewal_gate_reports_only_the_remaining_delay_and_expires() {
        let now = Utc::now();
        let login = Refresh::RenewedUntil(now + chrono::Duration::minutes(1));
        assert_eq!(login.check(now).unwrap_err().code, "session_expired");
        assert!(login.check(now + chrono::Duration::minutes(1)).is_ok());

        let e = login_error("upstream_rate_limited").limited(Duration::from_secs(300));
        let gate = Refresh::failure(e, now);
        assert_eq!(
            gate.check(now + chrono::Duration::minutes(1))
                .unwrap_err()
                .cooldown,
            Some(Duration::from_secs(240))
        );
        assert!(gate.check(now + chrono::Duration::minutes(5)).is_ok());
        let gate = Refresh::failure(Error::network(), now);
        assert!(gate.check(now).unwrap_err().cooldown.is_none());
        assert!(gate.check(now + chrono::Duration::seconds(60)).is_ok());
    }
}
