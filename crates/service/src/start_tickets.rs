//! Which pending core start is still wanted.
//!
//! The service reads the caller's core before it takes the start lock, so a
//! slow read holds up nobody else. While it reads, a stop (the account's own,
//! or the installer's stop-all) or a newer start of the same account may run.
//! Each start takes a ticket first and, once it holds the start lock, goes on
//! only if no stop or newer start came after it: a stale start never stops a
//! newer core or starts one after a stop has already answered.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// A start's place in line, from [`StartTickets::take`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    account: u64,
    all: u64,
}

/// Counts the starts and stops per account, and the stop-alls.
#[derive(Debug, Default)]
pub struct StartTickets {
    inner: Mutex<Counters>,
}

#[derive(Debug, Default)]
struct Counters {
    accounts: HashMap<String, u64>,
    all: u64,
}

impl StartTickets {
    /// A new start for `sid`: earlier pending starts of `sid` are no longer
    /// current.
    pub fn take(&self, sid: &str) -> Ticket {
        let mut counters = self.lock();
        let account = counters.accounts.entry(sid.to_owned()).or_insert(0);
        *account += 1;
        Ticket {
            account: *account,
            all: counters.all,
        }
    }

    /// A stop of `sid`'s core: its pending starts are no longer current.
    pub fn cancel(&self, sid: &str) {
        let mut counters = self.lock();
        *counters.accounts.entry(sid.to_owned()).or_insert(0) += 1;
    }

    /// A stop of every core: every pending start is no longer current.
    pub fn cancel_all(&self) {
        self.lock().all += 1;
    }

    /// Whether `ticket`, taken for `sid`, is still the start that is wanted.
    pub fn is_current(&self, sid: &str, ticket: Ticket) -> bool {
        let counters = self.lock();
        counters.all == ticket.all && counters.accounts.get(sid) == Some(&ticket.account)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Counters> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lone_start_is_current() {
        let tickets = StartTickets::default();
        let ticket = tickets.take("S-1-5-21-1");
        assert!(tickets.is_current("S-1-5-21-1", ticket));
    }

    #[test]
    fn a_newer_start_of_the_same_account_supersedes_an_older_one() {
        let tickets = StartTickets::default();
        let older = tickets.take("S-1-5-21-1");
        let newer = tickets.take("S-1-5-21-1");
        assert!(!tickets.is_current("S-1-5-21-1", older));
        assert!(tickets.is_current("S-1-5-21-1", newer));
    }

    #[test]
    fn another_account_does_not_supersede_a_start() {
        let tickets = StartTickets::default();
        let mine = tickets.take("S-1-5-21-1");
        tickets.take("S-1-5-21-2");
        tickets.cancel("S-1-5-21-2");
        assert!(tickets.is_current("S-1-5-21-1", mine));
    }

    #[test]
    fn a_stop_cancels_the_pending_start() {
        let tickets = StartTickets::default();
        let ticket = tickets.take("S-1-5-21-1");
        tickets.cancel("S-1-5-21-1");
        assert!(!tickets.is_current("S-1-5-21-1", ticket));
        let after = tickets.take("S-1-5-21-1");
        assert!(tickets.is_current("S-1-5-21-1", after));
    }

    #[test]
    fn a_stop_all_cancels_every_pending_start() {
        let tickets = StartTickets::default();
        let first = tickets.take("S-1-5-21-1");
        let second = tickets.take("S-1-5-21-2");
        tickets.cancel_all();
        assert!(!tickets.is_current("S-1-5-21-1", first));
        assert!(!tickets.is_current("S-1-5-21-2", second));
        let after = tickets.take("S-1-5-21-1");
        assert!(tickets.is_current("S-1-5-21-1", after));
    }
}
