//! A scheduled save can replace the source while the verified delivery still
//! serves traffic. Keep the two possible rename outcomes with that delivery.
use super::{invalid, snapshot, Record, Store, RECORD};
use serde::{Deserialize, Serialize};
use std::io;
use zephyr_kernel::recovery::{Journal, Resume, Run, Stage};

type Revision = [u8; 32];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sealed {
    id: [u8; 16],
    bytes: Vec<u8>,
}

impl Sealed {
    pub(super) fn retained(&self, journal: &Journal) -> bool {
        if journal.resume() == Resume::Stopped {
            return false;
        }
        journal.active().is_some_and(|active| match active.stage {
            Stage::Publishing => false,
            Stage::Stable | Stage::Restored(_) => active.current().is_some_and(|s| s.id == self.id),
            Stage::Applying
            | Stage::Observing
            | Stage::Restoring(_)
            | Stage::RecoveryFailed
            | Stage::StartFailed => active.fallback.is_some_and(|s| s.id == self.id),
        })
    }
}

fn context(id: [u8; 16]) -> String {
    format!("scheduled-source.v1-{}", hex::encode(id))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledSource {
    binding: Revision,
    before: Revision,
    after: Revision,
}

impl ScheduledSource {
    #[must_use]
    pub fn permits(&self, binding: Revision, disk: Revision) -> bool {
        self.binding == binding && (disk == self.before || disk == self.after)
    }
}

impl Store {
    /// Persist before rename, then narrow to the actual outcome after the
    /// metadata transaction. The caller keeps this lease across both writes.
    pub fn schedule_source(
        &mut self,
        key: &[u8; 32],
        owner: Run,
        binding: Revision,
        original: Revision,
        before: Revision,
        after: Revision,
    ) -> io::Result<()> {
        let mut record = self.record()?;
        let current = record
            .0
            .active()
            .and_then(zephyr_kernel::recovery::Transition::current)
            .ok_or_else(invalid)?;
        if self.uncertain
            || self.stop_requested()?
            || record.0.resume() != Resume::Normal
            || current.run != owner
        {
            return Err(invalid());
        }
        let permitted = match self.scheduled_source(key, current.id)? {
            Some(prior) => prior.permits(binding, before),
            None => original == before,
        };
        if !permitted {
            return Err(invalid());
        }
        record.2 = if before == original && after == original {
            None
        } else {
            let update = ScheduledSource {
                binding,
                before,
                after,
            };
            let bytes = serde_json::to_vec(&update).map_err(|_encoding| invalid())?;
            Some(Sealed {
                id: current.id,
                bytes: snapshot::encrypt(key, &context(current.id), bytes)?,
            })
        };
        self.replace(
            RECORD,
            &serde_json::to_vec(&record).map_err(|_encoding| invalid())?,
        )
    }

    pub fn scheduled_source(
        &self,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<Option<ScheduledSource>> {
        let Record(journal, _, pending) = self.record()?;
        if self.uncertain || self.stop_requested()? || journal.resume() == Resume::Stopped {
            return Err(invalid());
        }
        let Some(sealed) = pending.filter(|item| item.id == id && item.retained(&journal)) else {
            return Ok(None);
        };
        let bytes = snapshot::decrypt(key, &context(id), sealed.bytes)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_encoding| invalid())
    }
}
