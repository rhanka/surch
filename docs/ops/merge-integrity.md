# Segment merge failures

An inline merge runs under the writer's exclusive access. It builds a
candidate from sealed segments. If any tier fails, Surch keeps the input
segments for the entire cascade. After a failure, the index waits one
second before another attempt. Consecutive failures double the delay up
to 60 seconds. The next budget seal, refresh or idle commit after the
deadline can retry. A successful cascade or a full rebuild resets the delay.
During the wait, budget seals still accept new segments, so a permanent
fault can increase segment count. Refresh returns HTTP 500 with the
merge still pending and publication stays blocked. The existing bulk write
contract still applies. Inserts already present in sealed inputs stay
live, and the last successful commit determines what survives a restart.

Check `surch_merge_aborted_total{reason}` and the error log. Each failed
cascade increments one counter. The bounded reasons are `postings_io`,
`postings_corrupt`, `postings_missing`, `dictionary`, `output`,
`invalid_run` and `subfield`. A failed ID map merge uses `id_maps`.
The segment error log includes the input range, error and `retry_in_secs`.
Deferred attempts neither increment the counter nor repeat this log.
Field names stay out of metric labels.

On a transient failure, restore storage access or free space, then wait
for the logged delay to expire and retry
`POST /<index>/_refresh`. If a committed file itself has been damaged,
follow [persistent index recovery](persistence.md). A merge cannot repair
the original inode. The format and existing checksum coverage are unchanged.
The canonical postings and directory checks detect malformed bytes,
trailing data and inconsistent counts. They cannot detect every change
that produces another valid encoding with the same block boundaries.

## Sites changed

Paths below are relative to `crates/`. The table groups functions that
share a failure boundary.

| File | Site | Reason |
| --- | --- | --- |
| `surch-index/src/postings.rs` | `merge_term_dictionaries`, `MergeReader::append`, `MergeWindow::read` | Check input FST checksums, authenticate spilled descriptor and directory pages in bounded reads, and validate the entire payload, its count and its directory before accepting a term. A participant without that key or with verified zero length and zero count contributes nothing. A positive count without payload aborts the merge with `MissingCoverage`. |
| Same | `lookup_with_block_metas_checked`, `postings_at_checked` | Share the existing checked RAM offsets, independent counts and ordering checks with the merge, using the FST ordinal already in hand. |
| Same | `term_entry_checked` | Reject inverted resident postings and block directory offsets before interpreting a zero count. |
| Same | `MergeFstBuilder`, `MergeScratch`, `FieldMergeAccumulator::{push_term,encode_and_store,finish}` | Propagate scratch write, flush, read-back, FST verification, order, encoding and disk output errors. Drop scratch on all exits. |
| `surch-index/src/document_index.rs` | `merge_subfield_values`, `merge_subfield_column_streamed`, `merge_subfield_column_resident`, `translate_source_codes` | Both column paths reject missing stores, unreadable dictionaries or codes and invalid ordinals. A missing path, a sparse tail and the ABSENT code remain valid. Output failures during streaming abort the candidate. |
| Same | `SubfieldSegment::read`, `read_spilled_dict`, `read_spilled_codes` | Bound reads to written bytes, require complete dictionary bounds and check code byte lengths. |
| Same | `merge_field_stats`, `merge_live_docs`, `merge_segments_run` | Check ranges, norm lengths, totals and live-bit counts before replacing inputs. Missing norms and deletion gaps keep their old meaning. |
| Same | `maybe_merge_after_seal`, `maybe_flush_by_budget`, `materialize_terms_and_finalize_postings`, `clear` | Roll back earlier tiers on failure, log and count once, and block persistence pending retry. A full rebuild replaces the old inputs and clears the pending state. |
| `surch-index/src/{postings,document_index}.rs`, both `persist.rs` modules | Both `trim_to_written` methods, `postings_file_for_persist`, `persist_segments` | Refuse short files before trimming can extend them with zeros. Reject absent required stores, dirty builders and failed merges before publishing. |
| `surch-api/src/state.rs` | `append_to_index`, `apply_document_write_batch`, `finalize_terms_for_refresh`, `refresh_index` | Stop the failed compaction, keep indexed inserts, and propagate refresh failure before persisting or marking the index finalized. |
| Same | `IdMapRegions::to_heap`, `DenseIdMaps::materialize`, `maybe_densify_by_budget`, `densify`, `try_densify`, `densify_full` | Reject failed reads, invalid FSTs, undecodable UIDs and mismatched source slots. Preserve the old forward map and epoch until inputs validate. |
| Same | `trim_and_sync`, `sync_source_file`, `persist_generation` | Fail on a short source or a metadata read error. Keep the append-only committed prefix intact. |
| Same | `persist`, `persist_index`, `persist_mapping_change`, `create_index`, `set_mapping`, `merge_field_mappings`, `update_index_settings`, `auto_commit_idle_small_indices` | Retry pending compaction even with empty overlays. Stop persistence on failure, revert the settings update and exclude failed auto-commits from reported successes. |
| `surch-api/src/{index,index_settings,snapshot}.rs` | `refresh_index_handler`, `put_settings_handler`, `restore_index_tarball_for_es_snapshot` | Return failure to HTTP or logical restore callers instead of acknowledging a failed commit. |

`surch-index/Cargo.toml` and the workspace lockfile reuse the workspace
`metrics` dependency. Callers in the following test files and test modules
now assert that sealing or refresh succeeds.

- `surch-index/src/{document_index,document_index/persist,document_index/range_ordinal_tests,memory,postings}.rs`
- `surch-search/tests/fuzzy_automaton.rs`
- `surch-api/src/{count,persist,search,search_cost_led_tests,search_fuzzy_disk_profile,search_fuzzy_union_tests,search_l7_score_tests,state}.rs`
- `surch-api/tests/persistence.rs`

## Sites checked and retained

| Site | Reason |
| --- | --- |
| `postings.rs` — `PostingsBuilder`, `dedup_merge_postings`, `persist_or_keep_term_directory` | Deduplication runs in memory. Disk builds discard the resident postings. A failed encode at seal leaves a `(0, 0)` descriptor and the original count, which the merge checks even when the descriptor checksum is valid. A failed metadata spill keeps the tables in memory. Merge output has a separate checked writer. |
| `postings.rs` — `block_directory_entries_checked`, `read_verified_range`, `PostingsSegment::read_checked` | Already propagate read failures. Merge uses them for resident metadata or verified page reads and exact payload reads. The historical lossy query helpers are outside the merge. |
| `document_index.rs` — `find_eligible_merge_run`, `materialize_active_segment_terms`, `start_new_active_segment_if_nonempty`, `seal_subfield_columns` | Selection and sealing use resident state. Failed ordinary column spills retain their resident values. The new active segment keeps subsequent writes separate from sealed inputs. |
| Same — `dict_only`, `codes_only`, `materialized_result`, `write_subfield_dict_header`, `append_codes_chunk` | Already signal failures. Their merge consumers now propagate them. The empty-column fallback in `materialized` is no longer used by merges. |
| `document_index/segment_list.rs` — `fuzzy_union`, `build_union` | A search cache over resident FSTs. Budget refusal leaves the individual dictionaries available. |
| `stored_fields.rs`, `live_docs.rs`, `segment_manifest.rs`, `segment_infos.rs` | Resident field and deletion helpers and standalone commit codecs. They do not perform the tiered merge or replace the persistent API manifest. |
| `document_index/persist.rs`, `postings/persist.rs` — `link_data_file`, segment and dictionary encoders/decoders, `encode_index_state`, prefix `encode`, `SegmentPersistCache::lookup` | Copy, hash, framed I/O and disk prefix reads already propagate errors. Cached immutable segments are reused by identity. |
| `surch-api/src/state_doc_values.rs` — `FieldValueKinds::merge` | Only combines resident classification bits. The actual spilled columns are handled in the index crate. |
| `state.rs` — `rebuild_index`, `delete_document_deferred`, `parse_source_blob` | Updates and deletes replay live sources outside segment compaction. This separate path already stops on source read or decode failures and can panic on invalid JSON. |
| Same — `merge_forward_fst`, `densify_append_only` | The forward merge consumes heap FSTs. Append-only gaps represent documents created and deleted in the same batch. |
| Same — `bring_id_maps_to_heap`, `write_store_for`, `encode_id_maps`, `encode_meta` | Write admission already refuses failed read-back. ID and prefix serialization propagate errors. |
| Same — `pin_index_for_snapshot`, `install_restored_index`, `open_persisted` | Snapshot pin and staged restore already require successful persistence. Reopen checks the referenced generation and its data files. |
| `surch-api/src/persist.rs` — `IndexManifest::write`, `collect_garbage`. `surch-store/src/persist.rs` — `atomic_replace_framed` | The existing rename is the commit point. All merge reads finish before it. Cleanup runs afterward and can be retried independently. |

## Regression evidence

The `document_index::persist::tests::merge_integrity` fixtures damage an
independent on-disk input because committed files can be hard links.
They compare the sealed segment identities, file bytes, search fingerprint
and reopened index, then retry with a healthy reader. The API test
`failed_merge_blocks_refresh_snapshot_and_idle_commit` faults a new spill
and checks the actual manifest, counter, snapshot, settings, auto-commit,
search and restart. The ID map test exercises malformed UTF-8 and retry.
