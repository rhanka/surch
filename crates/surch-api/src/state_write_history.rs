use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use surch_store::persist::{FramedReader, FramedWriter, PersistError};

/// How long a deleted document keeps its version, so that recreating it
/// continues the version instead of restarting at 1.
const DELETE_RETENTION_MS: u64 = 60_000;

/// Document ids covered by one slot array of [`Revisions::chunks`].
const SLOT_CHUNK_BITS: u32 = 8;
const SLOT_CHUNK_SIZE: usize = 1 << SLOT_CHUNK_BITS;
/// Slot value of a document that was never rewritten.
const SLOT_EMPTY: u32 = 0;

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

/// A run of fresh inserts whose sequence number is their document id plus the
/// same `offset`.
///
/// Append-only ingestion needs no step at all (the implicit `offset == 0`
/// base); a write that spends a sequence number without minting a document id
/// (an update, a delete) shifts the offset and opens a new step. A step is
/// dropped as soon as every document it introduced is deleted, so the table is
/// bounded by the live documents rather than by the whole history of the
/// index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InsertStep {
    /// First document id covered by the step.
    start: u32,
    /// `seq_no - doc_id` of the fresh inserts covered by the step.
    offset: u64,
    /// Documents created under the step that are still live.
    live: u32,
}

/// Versions and sequence numbers of the documents written more than once,
/// packed by internal document id.
///
/// A document at version 1 owns no entry: its revision is derived from
/// [`WriteHistory::insert_offsets`]. A rewritten document costs a 4-byte slot
/// plus 12 bytes of arena (a `u32` version and a `u64` sequence number), far
/// less than the same document in a `BTreeMap<u32, DocumentRevision>` once
/// node overhead is counted.
#[derive(Debug, Default)]
struct Revisions {
    /// One slot array per block of [`SLOT_CHUNK_SIZE`] document ids, allocated
    /// while the block holds a rewritten document.
    chunks: Vec<Option<Box<[u32]>>>,
    /// Arena slot of every rewritten document, plus one (`0` marks a document
    /// that was never rewritten).
    versions: Vec<u32>,
    /// Sequence number of every rewritten document, indexed like `versions`.
    seq_nos: Vec<u64>,
    /// Arena slots released by a delete, reused before the arena grows.
    free: Vec<u32>,
    len: usize,
}

impl Revisions {
    fn locate(doc_id: u32) -> (usize, usize) {
        (
            (doc_id >> SLOT_CHUNK_BITS) as usize,
            (doc_id as usize) & (SLOT_CHUNK_SIZE - 1),
        )
    }

    fn get(&self, doc_id: u32) -> Option<DocumentRevision> {
        let (chunk, index) = Self::locate(doc_id);
        let slot = *self.chunks.get(chunk)?.as_ref()?.get(index)?;
        self.revision_at(slot)
    }

    fn revision_at(&self, slot: u32) -> Option<DocumentRevision> {
        if slot == SLOT_EMPTY {
            return None;
        }
        let arena = (slot - 1) as usize;
        Some(DocumentRevision {
            version: u64::from(*self.versions.get(arena)?),
            seq_no: *self.seq_nos.get(arena)?,
        })
    }

    fn len(&self) -> usize {
        self.len
    }

    /// Store the revision of a rewritten document; answers `false` when the
    /// document already had one.
    fn insert(&mut self, doc_id: u32, revision: DocumentRevision) -> bool {
        let version = u32::try_from(revision.version).unwrap_or(u32::MAX);
        let (chunk, index) = Self::locate(doc_id);
        if chunk >= self.chunks.len() {
            self.chunks.resize_with(chunk + 1, || None);
        }
        let slots = self.chunks[chunk]
            .get_or_insert_with(|| vec![SLOT_EMPTY; SLOT_CHUNK_SIZE].into_boxed_slice());
        if slots[index] != SLOT_EMPTY {
            let arena = (slots[index] - 1) as usize;
            self.versions[arena] = version;
            self.seq_nos[arena] = revision.seq_no;
            return false;
        }
        let arena = match self.free.pop() {
            Some(arena) => {
                self.versions[arena as usize] = version;
                self.seq_nos[arena as usize] = revision.seq_no;
                arena
            }
            None => {
                // An arena never holds more slots than there are document ids,
                // so its index always fits the `u32` slot.
                self.versions.push(version);
                self.seq_nos.push(revision.seq_no);
                (self.versions.len() - 1) as u32
            }
        };
        slots[index] = arena + 1;
        self.len += 1;
        true
    }

    fn remove(&mut self, doc_id: u32) -> Option<DocumentRevision> {
        let (chunk, index) = Self::locate(doc_id);
        let slots = self.chunks.get_mut(chunk)?.as_mut()?;
        let slot = slots[index];
        if slot == SLOT_EMPTY {
            return None;
        }
        slots[index] = SLOT_EMPTY;
        if slots.iter().all(|&slot| slot == SLOT_EMPTY) {
            self.chunks[chunk] = None;
            while self.chunks.last().is_some_and(Option::is_none) {
                self.chunks.pop();
            }
        }
        let arena = (slot - 1) as usize;
        let revision = DocumentRevision {
            version: u64::from(self.versions[arena]),
            seq_no: self.seq_nos[arena],
        };
        self.versions[arena] = 0;
        self.seq_nos[arena] = 0;
        self.free.push(arena as u32);
        self.len -= 1;
        Some(revision)
    }

    /// Rewritten documents in ascending internal document id order.
    fn iter(&self) -> impl Iterator<Item = (u32, DocumentRevision)> + '_ {
        self.chunks
            .iter()
            .enumerate()
            .flat_map(move |(chunk, slots)| {
                let base = (chunk as u32) << SLOT_CHUNK_BITS;
                slots
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .filter_map(move |(index, &slot)| {
                        self.revision_at(slot)
                            .map(|revision| (base + index as u32, revision))
                    })
            })
    }
}

/// Versions and sequence numbers are assigned under the index write lock and
/// committed with the documents. Surch has one primary and no promotions.
#[derive(Debug, Default)]
pub(super) struct WriteHistory {
    pub(super) next_seq_no: u64,
    // Fresh inserts get `seq_no == doc_id` until a write spends a sequence
    // number without allocating a doc_id. Record a step only when this
    // difference changes: append-only ingestion needs no per-document entry.
    insert_offsets: Vec<InsertStep>,
    revised: Revisions,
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
        if let Some(revision) = self.revised.get(doc_id) {
            return revision;
        }
        let end = self
            .insert_offsets
            .partition_point(|step| step.start <= doc_id);
        let offset = if end == 0 {
            0
        } else {
            self.insert_offsets[end - 1].offset
        };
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
        let now = now_ms();
        self.maybe_purge_expired_deletes(now);
        let version = if existed {
            self.revision(doc_id).version + 1
        } else {
            let offset = self.next_seq_no - u64::from(doc_id);
            self.count_insert(doc_id, offset);
            self.deleted
                .remove(id)
                .filter(|record| record.expires_at > now)
                .map_or(1, |record| record.version + 1)
        };
        let revision = self.advance(version);
        if revision.version > 1 {
            self.revised.insert(doc_id, revision);
        }
        revision
    }

    /// Record a mint-new overwrite where `old_doc_id` is tombstoned and
    /// `new_doc_id` carries the new document revision. Releases `old_doc_id`'s
    /// insert-step contribution and symmetrically counts `new_doc_id` under
    /// the current offset so derived `_seq_no` values for surviving version-1
    /// docs stay exact.
    pub(super) fn record_overwrite(
        &mut self,
        id: &str,
        old_doc_id: u32,
        new_doc_id: u32,
    ) -> DocumentRevision {
        let now = now_ms();
        self.maybe_purge_expired_deletes(now);
        let version = self.revision(old_doc_id).version + 1;
        self.revised.remove(old_doc_id);
        self.release_insert(old_doc_id);
        let revision = self.advance(version);
        let offset = revision.seq_no - u64::from(new_doc_id);
        self.count_insert(new_doc_id, offset);
        // An overwrite always produces version >= 2.
        self.revised.insert(new_doc_id, revision);
        self.deleted.remove(id);
        revision
    }

    pub(super) fn record_delete(&mut self, id: String, doc_id: Option<u32>) -> DocumentRevision {
        let now = now_ms();
        self.maybe_purge_expired_deletes(now);
        let previous = if let Some(doc_id) = doc_id {
            let previous = self.revision(doc_id).version;
            self.revised.remove(doc_id);
            self.release_insert(doc_id);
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

    /// Count a fresh document under the step that describes its sequence
    /// number, opening a step when that sequence number differs from the
    /// previous insert. `offset == 0` is the implicit base step.
    fn count_insert(&mut self, doc_id: u32, offset: u64) {
        match self.insert_offsets.last_mut() {
            Some(step) if step.offset == offset => step.live = step.live.saturating_add(1),
            None if offset == 0 => {}
            _ => self.insert_offsets.push(InsertStep {
                start: doc_id,
                offset,
                live: 1,
            }),
        }
    }

    /// Drop a document from the step that introduced it, and the step itself
    /// once no document it introduced is left: the documents of a dropped
    /// range are all deleted, so falling back to the previous step stays
    /// correct and keeps the table bounded by the live documents.
    fn release_insert(&mut self, doc_id: u32) {
        let end = self
            .insert_offsets
            .partition_point(|step| step.start <= doc_id);
        let Some(index) = end.checked_sub(1) else {
            return;
        };
        let step = &mut self.insert_offsets[index];
        step.live = step.live.saturating_sub(1);
        if step.live == 0 {
            self.insert_offsets.remove(index);
        }
    }

    fn advance(&mut self, version: u64) -> DocumentRevision {
        let seq_no = self.next_seq_no;
        self.next_seq_no += 1;
        // The revision arena stores versions as `u32`: a document written more
        // than 4 294 967 295 times saturates instead of wrapping.
        DocumentRevision {
            version: version.min(u64::from(u32::MAX)),
            seq_no,
        }
    }

    /// Release the versions of deleted documents once their retention window
    /// has passed. Every write path calls this at most once per window, which
    /// keeps the `retain` amortised over the writes it serves.
    fn maybe_purge_expired_deletes(&mut self, now: u64) {
        if now >= self.next_prune {
            self.purge_expired_deletes(now);
        }
    }

    fn purge_expired_deletes(&mut self, now: u64) {
        self.deleted.retain(|_, record| record.expires_at > now);
        self.next_prune = now + DELETE_RETENTION_MS;
    }

    /// Called by a commit: release every expired tombstone, whatever the
    /// amortised pruning schedule has done so far.
    pub(super) fn purge_expired_deletes_at_commit(&mut self) {
        self.purge_expired_deletes(now_ms());
    }

    pub(super) fn encode(&self, out: &mut FramedWriter) -> Result<(), PersistError> {
        out.put_u64(self.next_seq_no)?;
        out.put_u64(self.insert_offsets.len() as u64)?;
        for step in &self.insert_offsets {
            out.put_u32(step.start)?;
            out.put_u64(step.offset)?;
            out.put_u32(step.live)?;
        }
        out.put_u64(self.revised.len() as u64)?;
        for (doc_id, revision) in self.revised.iter() {
            out.put_u32(doc_id)?;
            // The arena saturates versions at `u32::MAX`, so the field is one.
            out.put_u32(u32::try_from(revision.version).unwrap_or(u32::MAX))?;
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
        let offsets = input.get_count(16)?;
        let mut steps: Vec<InsertStep> = Vec::new();
        for _ in 0..offsets {
            let start = input.get_u32()?;
            let offset = input.get_u64()?;
            let live = input.get_u32()?;
            let ordered = steps
                .last()
                .is_none_or(|previous| previous.start < start && previous.offset < offset);
            if start >= next_doc_id || offset == 0 || offset > max_offset || !ordered {
                return Err(input.corrupt("invalid document insertion sequence offsets"));
            }
            steps.push(InsertStep {
                start,
                offset,
                live,
            });
        }
        for index in 0..steps.len() {
            let end = steps.get(index + 1).map_or(next_doc_id, |step| step.start);
            if steps[index].live == 0 || steps[index].live > end - steps[index].start {
                return Err(input.corrupt("invalid document insertion step live count"));
            }
        }
        history.insert_offsets = steps;
        let revisions = input.get_count(16)?;
        for _ in 0..revisions {
            let doc_id = input.get_u32()?;
            let version = u64::from(input.get_u32()?);
            let seq_no = input.get_u64()?;
            if doc_id >= next_doc_id
                || version < 2
                || seq_no >= next_seq_no
                || !history
                    .revised
                    .insert(doc_id, DocumentRevision { version, seq_no })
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

    #[test]
    fn every_write_path_releases_expired_tombstones() {
        let mut history = WriteHistory::default();
        history.record_upsert("a", 0, false);
        history.record_delete("a".into(), Some(0));
        assert_eq!(history.deleted.len(), 1);
        // Expiry alone does not release the tombstone: a write does, even one
        // that never touches the deleted id.
        history.deleted.get_mut("a").unwrap().expires_at = 0;
        assert_eq!(history.deleted.len(), 1);
        history.next_prune = 0;
        history.record_upsert("b", 1, false);
        assert!(history.deleted.is_empty());

        history.record_delete("b".into(), Some(1));
        assert_eq!(history.deleted.len(), 1);
        history.deleted.get_mut("b").unwrap().expires_at = 0;
        history.purge_expired_deletes_at_commit();
        assert!(history.deleted.is_empty());
    }

    #[test]
    fn insert_steps_are_released_with_their_documents() {
        let mut history = WriteHistory::default();
        for doc_id in 0..64 {
            history.record_upsert(&format!("d{doc_id}"), doc_id, false);
        }
        // Append-only ingestion above the base step costs no entry at all.
        assert!(history.insert_offsets.is_empty());
        history.record_delete("d0".into(), Some(0));
        // The delete spent a sequence number without a document id, so the
        // next insert opens a step.
        assert_eq!(
            history.record_upsert("d64", 64, false),
            DocumentRevision {
                version: 1,
                seq_no: 65
            }
        );
        assert_eq!(history.insert_offsets.len(), 1);

        // Alternating inserts and deletes open one step per round and drop it
        // as soon as the document that opened it is gone.
        let mut widest = 0;
        for round in 0..2_000 {
            let doc_id = 65 + round;
            let id = format!("c{round}");
            history.record_upsert(&id, doc_id, false);
            history.record_delete(id, Some(doc_id));
            widest = widest.max(history.insert_offsets.len());
        }
        assert!(widest <= 2, "insert steps grew to {widest}");
        // The live document still resolves through its own step.
        assert_eq!(
            history.revision(64),
            DocumentRevision {
                version: 1,
                seq_no: 65
            }
        );
        assert!(history.insert_offsets.len() <= 2);
    }

    #[test]
    fn revisions_are_packed_by_document_id() {
        let mut history = WriteHistory::default();
        history.record_upsert("a", 0, false);
        history.record_upsert("a", 0, true);
        assert_eq!(
            history.revision(0),
            DocumentRevision {
                version: 2,
                seq_no: 1
            }
        );
        assert_eq!(history.revised.len(), 1);
        assert_eq!(history.revised.versions.len(), 1);

        // Rewrite then delete the same id space over and over: the arena and
        // its slot table only ever hold the live rewritten document.
        for round in 0..500 {
            let doc_id = round + 1;
            let id = format!("r{round}");
            history.record_upsert(&id, doc_id, false);
            history.record_upsert(&id, doc_id, true);
            history.record_delete(id, Some(doc_id));
        }
        assert_eq!(history.revised.len(), 1);
        assert!(history.revised.versions.len() <= 2);
        assert_eq!(
            history.revised.seq_nos.len(),
            history.revised.versions.len()
        );
        assert_eq!(
            history.revised.iter().collect::<Vec<_>>(),
            vec![(
                0,
                DocumentRevision {
                    version: 2,
                    seq_no: 1
                }
            )]
        );
        // Deleted rewrites leave no version and no step behind.
        assert!(history.revised.get(1).is_none());
        assert!(history.insert_offsets.is_empty());
    }

    #[test]
    fn versions_saturate_at_the_arena_ceiling() {
        let mut history = WriteHistory::default();
        history.record_upsert("a", 0, false);
        history.revised.insert(
            0,
            DocumentRevision {
                version: u64::from(u32::MAX),
                seq_no: 0,
            },
        );
        assert_eq!(
            history.record_upsert("a", 0, true),
            DocumentRevision {
                version: u64::from(u32::MAX),
                seq_no: 1
            }
        );
    }

    #[test]
    fn record_overwrite_matches_brute_force_oracle_and_round_trips() {
        use std::collections::HashMap;

        let mut rng: u64 = 0x5EED_CAFE_BABE_1234;
        let mut next_rand = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let mut history = WriteHistory::default();
        let mut oracle_live: HashMap<String, (u32, DocumentRevision)> = HashMap::new();
        let mut oracle_deleted: HashMap<String, u64> = HashMap::new();
        let mut oracle_seq: u64 = 0;
        let mut next_doc_id: u32 = 0;
        let key_space = 24usize;

        for step in 0..4_000usize {
            let id = format!("id_{}", next_rand() as usize % key_space);
            let op = next_rand() % 100;
            if op < 55 {
                // Upsert (fresh or mint-new overwrite).
                if let Some((old_doc_id, old_rev)) = oracle_live.get(&id).copied() {
                    let new_doc_id = next_doc_id;
                    next_doc_id += 1;
                    let expected = DocumentRevision {
                        version: old_rev.version + 1,
                        seq_no: oracle_seq,
                    };
                    oracle_seq += 1;
                    let actual = history.record_overwrite(&id, old_doc_id, new_doc_id);
                    assert_eq!(actual, expected, "step {step} overwrite {id}");
                    oracle_live.insert(id.clone(), (new_doc_id, expected));
                    oracle_deleted.remove(&id);
                } else {
                    let new_doc_id = next_doc_id;
                    next_doc_id += 1;
                    let version = oracle_deleted.remove(&id).map_or(1, |v| v + 1);
                    let expected = DocumentRevision {
                        version,
                        seq_no: oracle_seq,
                    };
                    oracle_seq += 1;
                    let actual = history.record_upsert(&id, new_doc_id, false);
                    assert_eq!(actual, expected, "step {step} insert {id}");
                    oracle_live.insert(id.clone(), (new_doc_id, expected));
                }
            } else if op < 90 {
                // Delete (existing or missing).
                let existing = oracle_live.remove(&id).map(|(doc_id, rev)| (doc_id, rev));
                let prev_version = existing
                    .map(|(_, rev)| rev.version)
                    .or_else(|| oracle_deleted.get(&id).copied())
                    .unwrap_or(0);
                let expected = DocumentRevision {
                    version: prev_version + 1,
                    seq_no: oracle_seq,
                };
                oracle_seq += 1;
                let actual = history.record_delete(id.clone(), existing.map(|(d, _)| d));
                assert_eq!(actual, expected, "step {step} delete {id}");
                oracle_deleted.insert(id, expected.version);
            } else {
                // Simulate delete tombstone expiry on a key.
                if let Some(record) = history.deleted.get_mut(&id) {
                    record.expires_at = 0;
                    history.next_prune = 0;
                    oracle_deleted.remove(&id);
                }
            }

            // Check every live document's derived revision matches the oracle.
            for (k, &(doc_id, expected)) in &oracle_live {
                assert_eq!(
                    history.revision(doc_id),
                    expected,
                    "step {step} live revision mismatch for {k} (doc_id={doc_id})"
                );
            }
            assert_eq!(history.next_seq_no, oracle_seq);

            // Periodically validate framed encode/decode round-trip.
            if step % 125 == 0 {
                let path = std::env::temp_dir().join(format!(
                    "surch-wh-oracle-{}-{step}.bin",
                    std::process::id()
                ));
                let mut writer =
                    FramedWriter::create(&path, *b"WHIS", 1).expect("create write history frame");
                history.encode(&mut writer).expect("encode write history");
                writer.finish().expect("finish write history frame");
                let mut reader =
                    FramedReader::open(&path, *b"WHIS", 1).expect("open write history frame");
                let decoded =
                    WriteHistory::decode(&mut reader, next_doc_id).expect("decode write history");
                reader.finish().expect("finish reading write history frame");
                let _ = std::fs::remove_file(&path);
                assert_eq!(decoded.next_seq_no, oracle_seq);
                for (k, &(doc_id, expected)) in &oracle_live {
                    assert_eq!(
                        decoded.revision(doc_id),
                        expected,
                        "step {step} decoded mismatch for {k} (doc_id={doc_id})"
                    );
                }
            }
        }
    }
}
