use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use surch_store::persist::{FramedReader, FramedWriter, PersistError};

const DELETE_RETENTION_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentRevision {
    pub version: u64,
    pub seq_no: u64,
}

#[derive(Debug)]
struct DeletedRevision {
    version: u64,
    expires_at: u64,
}

/// Versions and sequence numbers are assigned under the index write lock and
/// committed with the documents. Surch has one primary and no promotions.
#[derive(Debug, Default)]
pub(super) struct WriteHistory {
    pub(super) next_seq_no: u64,
    // For fresh inserts, seq_no == doc_id until a write uses a sequence
    // number without allocating a doc_id. Store a new offset only when this
    // difference changes. Append-only ingestion needs no per-document entry.
    insert_offsets: Vec<(u32, u64)>,
    revised: BTreeMap<u32, DocumentRevision>,
    deleted: BTreeMap<String, DeletedRevision>,
    next_prune: u64,
}

impl WriteHistory {
    /// Old META formats recorded neither versions nor sequences. Seed their
    /// surviving documents at version 1 in internal insertion order, with
    /// next_seq_no at the old doc-id high-water mark (even across holes).
    pub(super) fn from_legacy(next_doc_id: u32) -> Self {
        Self {
            next_seq_no: u64::from(next_doc_id),
            ..Self::default()
        }
    }

    pub(super) fn revision(&self, doc_id: u32) -> DocumentRevision {
        if let Some(revision) = self.revised.get(&doc_id) {
            return *revision;
        }
        let end = self
            .insert_offsets
            .partition_point(|&(start, _)| start <= doc_id);
        let offset = self.insert_offsets[..end]
            .last()
            .map_or(0, |&(_, offset)| offset);
        DocumentRevision {
            version: 1,
            seq_no: u64::from(doc_id) + offset,
        }
    }

    pub(super) fn record_upsert(
        &mut self,
        id: &str,
        doc_id: u32,
        existed: bool,
    ) -> DocumentRevision {
        let version = if existed {
            self.revision(doc_id).version + 1
        } else {
            let offset = self.next_seq_no - u64::from(doc_id);
            if offset != self.insert_offsets.last().map_or(0, |&(_, offset)| offset) {
                self.insert_offsets.push((doc_id, offset));
            }
            self.deleted
                .remove(id)
                .filter(|record| record.expires_at > now_ms())
                .map_or(1, |record| record.version + 1)
        };
        let revision = self.advance(version);
        if version > 1 {
            self.revised.insert(doc_id, revision);
        }
        revision
    }

    pub(super) fn record_delete(&mut self, id: String, doc_id: Option<u32>) -> DocumentRevision {
        let now = now_ms();
        if now >= self.next_prune {
            self.deleted.retain(|_, record| record.expires_at > now);
            self.next_prune = now + DELETE_RETENTION_MS;
        }
        let previous = if let Some(doc_id) = doc_id {
            let previous = self.revision(doc_id).version;
            self.revised.remove(&doc_id);
            previous
        } else {
            self.deleted
                .get(&id)
                .filter(|record| record.expires_at > now)
                .map_or(0, |record| record.version)
        };
        let revision = self.advance(previous + 1);
        self.deleted.insert(
            id,
            DeletedRevision {
                version: revision.version,
                expires_at: now + DELETE_RETENTION_MS,
            },
        );
        revision
    }

    fn advance(&mut self, version: u64) -> DocumentRevision {
        let seq_no = self.next_seq_no;
        self.next_seq_no += 1;
        DocumentRevision { version, seq_no }
    }

    pub(super) fn encode(&self, out: &mut FramedWriter) -> Result<(), PersistError> {
        out.put_u64(self.next_seq_no)?;
        out.put_u64(self.insert_offsets.len() as u64)?;
        for &(doc_id, offset) in &self.insert_offsets {
            out.put_u32(doc_id)?;
            out.put_u64(offset)?;
        }
        out.put_u64(self.revised.len() as u64)?;
        for (&doc_id, revision) in &self.revised {
            out.put_u32(doc_id)?;
            out.put_u64(revision.version)?;
            out.put_u64(revision.seq_no)?;
        }
        let now = now_ms();
        let active = || {
            self.deleted
                .iter()
                .filter(|(_, record)| record.expires_at > now)
        };
        out.put_u64(active().count() as u64)?;
        for (id, record) in active() {
            out.put_str(id)?;
            out.put_u64(record.version)?;
            out.put_u64(record.expires_at)?;
        }
        Ok(())
    }

    pub(super) fn decode(input: &mut FramedReader, next_doc_id: u32) -> Result<Self, PersistError> {
        let next_seq_no = input.get_u64()?;
        let max_offset = next_seq_no
            .checked_sub(u64::from(next_doc_id))
            .ok_or_else(|| {
                input.corrupt("write sequence precedes the document id high-water mark")
            })?;
        let mut history = Self {
            next_seq_no,
            ..Self::default()
        };
        let offsets = input.get_count(12)?;
        for _ in 0..offsets {
            let doc_id = input.get_u32()?;
            let offset = input.get_u64()?;
            if doc_id >= next_doc_id
                || offset == 0
                || offset > max_offset
                || history
                    .insert_offsets
                    .last()
                    .is_some_and(|&(previous, old_offset)| {
                        previous >= doc_id || old_offset >= offset
                    })
            {
                return Err(input.corrupt("invalid document insertion sequence offsets"));
            }
            history.insert_offsets.push((doc_id, offset));
        }
        let revisions = input.get_count(20)?;
        for _ in 0..revisions {
            let doc_id = input.get_u32()?;
            let version = input.get_u64()?;
            let seq_no = input.get_u64()?;
            if doc_id >= next_doc_id
                || version < 2
                || seq_no >= next_seq_no
                || history
                    .revised
                    .insert(doc_id, DocumentRevision { version, seq_no })
                    .is_some()
            {
                return Err(input.corrupt("invalid document write revision"));
            }
        }
        let now = now_ms();
        let deletions = input.get_count(24)?;
        for _ in 0..deletions {
            let id = input.get_str()?;
            let version = input.get_u64()?;
            let expires_at = input.get_u64()?;
            if version == 0 {
                return Err(input.corrupt("invalid deleted document version"));
            }
            if expires_at > now
                && history
                    .deleted
                    .insert(
                        id,
                        DeletedRevision {
                            version,
                            expires_at,
                        },
                    )
                    .is_some()
            {
                return Err(input.corrupt("duplicate deleted document version"));
            }
        }
        Ok(history)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_delete_restarts_the_version_without_reusing_a_sequence() {
        let mut history = WriteHistory::default();
        assert_eq!(
            history.record_upsert("a", 0, false),
            DocumentRevision {
                version: 1,
                seq_no: 0
            }
        );
        assert_eq!(
            history.record_delete("a".into(), Some(0)),
            DocumentRevision {
                version: 2,
                seq_no: 1
            }
        );
        history.deleted.get_mut("a").unwrap().expires_at = 0;
        assert_eq!(
            history.record_upsert("a", 1, false),
            DocumentRevision {
                version: 1,
                seq_no: 2
            }
        );
        assert_eq!(
            history.revision(1),
            DocumentRevision {
                version: 1,
                seq_no: 2
            }
        );
    }
}
