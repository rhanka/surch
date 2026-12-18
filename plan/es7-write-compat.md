# Elasticsearch 7 Write Compatibility Plan

- Primary track: C - ops / packaging / snapshots, as the Elasticsearch 7
  write-surface compatibility of the shipped API. Track D carries the
  matchID impact note.
- Branch: `main` through PR #44 (`5e240ce`).
- Ownership: APIServer owns the write endpoints, the response envelopes and
  the id generation. StorageEngine owns the persisted `_version` / `_seq_no`
  and the META format. The matchID session confirms the `deces` indexing
  path stays untouched.

## Finality

A client written against Elasticsearch 7 must read one response shape for
every document write, get a real document id when it omits one, and see the
same `_version` / `_seq_no` values after a restart.

## Scope

`_bulk` items with and without `_id`, `PUT` and `POST /{index}/_doc`,
`_create`, `_update` and `DELETE`, the write response envelope, and the
persisted version and sequence number of a document.

## Out of scope

Search-side compatibility and query execution are in
[cpu-per-request.md](cpu-per-request.md), [exec-lot.md](exec-lot.md) and
[mvp-matchid.md](mvp-matchid.md). Base images and GHCR tags are in
[base-images.md](base-images.md). Snapshot and restore formats are unchanged.

## Lots

- [x] Lot 1 - Elasticsearch 7 auto-generated document ids, PR #43
  (`cbbee40`).
  - [x] `_bulk` `index` and `create` actions accept a missing `_id`, and
    `POST /{index}/_doc` still indexes without one.
  - [x] Generated ids are 20-character time-based URL-safe base64, matching
    the Elasticsearch 7 shape clients may parse.
  - [x] `update` and `delete` without an id fail closed with
    `action_request_validation_exception` instead of inventing a target.
  - [x] No impact on matchID `deces` indexing, which sets `_id` to the UID.
  - [x] DeepSeek review GO.

- [x] Lot 2 - One response shape for every document write, PR #44.
  - [x] Emit the same Elasticsearch 7 item envelope for `_bulk` explicit-id
    items, `PUT`/`POST _doc`, `_create`, `_update` and `DELETE`.
  - [x] Persist real `_version` and `_seq_no` (META format 5) and keep
    reading formats 2–4.
  - [x] Measure the response cost on the explicit-id bulk path: a
    1 000-item response costs `+211 %` bytes and `+6.8 ms` wall.
  - [x] Validate conditional writes and write parameters (`9980837`,
    `5a129fd`). Bound write history by live documents (`1b828fe`).
  - [x] PR CI green. GPT rounds 1–2 and DeepSeek round 3 completed.

## Gates

- [x] Auto-id path: a write without `_id` indexes and returns the generated
  id in the Elasticsearch 7 item/envelope shape.
- [x] No-id `update` and `delete` return
  `action_request_validation_exception`, not a silent no-op.
- [x] Unify the response envelope across the five write paths.
- [x] Write META 5 and read META 2–4 as documented in
  [persistence](../docs/ops/persistence.md).
- [x] Record the bulk response size and wall time below.
- [x] Complete the persistence review. C3 retains the upgrade and
  rollback drill on a separate copy of the old volume.

## Evidence

- PR #43 (`cbbee40`): auto-generated ids on `_bulk` `index`/`create` and
  `POST /{index}/_doc`; 20-character time-based URL-safe base64;
  `action_request_validation_exception` for `update`/`delete` without an id.
  DeepSeek review GO. `deces` indexing unaffected because it sets `_id` to
  the UID.
- PR #44 (`5e240ce`) unified the Elasticsearch 7 shape for each document
  write, with real persisted `_version` / `_seq_no` (META format 5, reads
  formats 2–4). A 1 000-item explicit-id `_bulk` response grows
  `+211 %` in bytes for `+6.8 ms` wall. CI green.

## Merge status

- [x] PR #43 merged to `main` at `cbbee40` on DeepSeek review GO.
- [x] PR #44 merged to `main` at `5e240ce` after review GO.
  Run I on that SHA ingested 15 325 documents/s vs ES 13 239, with
  zero OOMs. The [MVP plan](mvp-matchid.md) records parity separately.
