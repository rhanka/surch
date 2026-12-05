# surch-ci campaign — 29.3 M deces under 4.5 GiB / 1 core (VM request)

Status: request drafted 2026-11-30, approved by the owner on 2026-12-03 on
Scaleway (not OVH): 2 x BASIC3-X4C-16G in fr-par-2, the production node
type, and an S3 bucket in fr-par. Creation is carried by matchid and k8s;
not yet provisioned. No Kubernetes cluster for Surch (owner decision
2026-11-16).

Plan of record: `plan/mvp-matchid.md`, exit criteria 1, 3 and 4.

## What the campaign must prove

| # | Exit criterion (plan/mvp-matchid.md)                         | Measured here |
|---|--------------------------------------------------------------|---------------|
| 1 | 29.3 M docs served under cgroup memory 4.5 GiB AND 1 CPU core | yes           |
| 2 | `deces_v2` parity gate vs ES 8.6.1                            | no (es-oracle on GitHub runners, 10 k slice) |
| 3 | search p95 and bulk-link rows/s vs ES 8.6.1, same caps        | yes           |
| 4 | S3 restore time and artefact size at 29.3 M                   | yes           |

Both engines run on the same VM, one after the other, under the same
caps, so each VM gives a paired Surch / ES comparison on its class.

## VM request

Naming prefix: `bench-engine-2026-11-surch-…`, phase `surch-ci`.
Envelope: at most 3 VMs and 145 EUR in total (owner decision 2026-11-16).

| VM                                   | Class | vCPU / RAM       | Block volume | Duration (est.) |
|--------------------------------------|-------|------------------|--------------|-----------------|
| `bench-engine-2026-12-surch-1`       | BASIC3-X4C-16G (fr-par-2) | 4 / 16 GB | 100 GB | 10 h |
| `bench-engine-2026-12-surch-2`       | BASIC3-X4C-16G (fr-par-2) | 4 / 16 GB | 100 GB | 10 h |

The class is the production node type, so the 1-core / 4.5 GiB cgroup cap
is what is measured, not the VM size. Two identical VMs give a repeat of
the same measure (VM 1: ES then Surch; VM 2: Surch then ES, to expose order
effects). Both VMs can run in parallel. Image: Ubuntu 22.04 or 24.04.

### Volume sizing (per VM)

| Item                                         | Size             | Source |
|----------------------------------------------|------------------|--------|
| `deces` source NDJSON, uncompressed          | 13.7 GiB         | 2026-07-29 campaign |
| Surch index at 28.9 M (before D1/D2)         | 12.0 GiB         | 2026-07-13 measure |
| ES 8.6.1 index at 28.9 M                     | 8.9 GiB          | 2026-07-13 measure |
| Surch snapshot v2 artefact (local staging)   | ~ index size     | estimate |
| Docker data-root (ES image)                  | ~1 GiB           | estimate |
| Headroom                                     | rest             | |

Total about 50 GiB at peak; 100 GB leaves room for a second Surch build
without deleting the first one.

### Duration estimate (per VM)

| Step                                           | Estimate | Basis |
|------------------------------------------------|----------|-------|
| Provision, packages, copy corpus and binaries  | 0.5 h    | |
| Surch bulk build 29.3 M at 1 core              | 2–3 h    | ~12 k doc/s at 8 cores on 2026-07-13; 1-core rate never measured |
| Surch query bench + bulk-link replay           | 0.5 h    | |
| Surch snapshot to S3 + restore                 | 0.5 h    | 200 k restore in 786 ms locally (L6.2) |
| ES 8.6.1 bulk 29.3 M at 1 core                 | 3–5 h    | never measured at 1 core |
| ES query bench + bulk-link replay              | 0.5 h    | |
| Collect artefacts, tear down                   | 0.5 h    | |

Total 8–10 h; requested 10 h per VM. Cost is computed by matchid from the
Scaleway price list (not verified here).

## Caps

Both engines run in Docker under `fair-ab.sh`, one after the other, with
the same caps:

- `--cpuset-cpus 0` (one core; the other vCPUs serve the host and the
  bulk feeder);
- `--memory 4608m --memory-swap 4608m` (page cache counted in the cap, as
  in the target pod; an overrun kills the container, not the host);
- ES 8.6.1 heap `-Xms`=`-Xmx` = half the cap, unless matchid gives the
  production `deces` heap value.

## Inputs needed from matchid

- The corpus: `deces-28M.ndjson.zst` (2.04 GiB, dataprep-shaped bulk
  NDJSON: `PRENOMS_NOM`, `UID`, `*_NORM`...) is on the conductor host at
  `~/surch-bench-data/`, rebuilt from the public INSEE annual files
  (`deces-annual-urls.txt`, `gen_ndjson.pl`, `build-28M.sh`). Copy it to
  each VM (scp) or upload it once to the bench bucket.
- An S3 bucket (Scaleway Object Storage, fr-par) with a scoped key pair for the
  snapshot and restore step, passed as `SURCH_S3_CLIENT_DEFAULT_*` in the
  VM environment, never committed.
- SSH access for the Surch session, or a runner that executes the
  campaign script and returns its artefacts.

## Outputs

Per VM, under `bench-reports/surch-ci-<class>-<sha>/`:

- `summary.md`: verdict pass / fail per criterion, both engines side by side;
- build time, docs/s, RSS peak and final, cgroup `memory.peak`, OOM events;
- search latency p50 / p95 / p99 / max on deces-backend query shapes;
- bulk-link rows/s;
- snapshot artefact size, restore duration, first-query time after restore;
- disk usage of each index.

## Harness

The campaign reuses `deploy/bench-local/fair-ab.sh`, the cgroup v2 A/B
harness already run at 28 M on Scaleway and OVH (2026-07): both engines
in Docker, in sequence, same `--cpuset-cpus`, same `--memory` =
`--memory-swap`, ES heap = half the cap, same raw corpus indexed from
scratch. It already measures indexing, disk, RSS / cgroup peak and warm /
cold probe latency. A thin VM wrapper (as `vm-l2-ovh.sh`) sets
`CPUSET=0 MEM_LIMIT=4608m BULK_FILE=deces-28M.ndjson
MAPPING_FILE=deces-mapping.json PROBE_FIELD_NOM=NOM
PROBE_FIELD_PRENOMS=PRENOMS`. The Surch image is published for the
campaign commit by dispatching `docker-build.yml`
(`ghcr.io/rhanka/surch:sha-<full 40-char sha>`, long-format tag).

Note: `fair-ab.sh` sets the ES heap to half the cap (2.25 GiB at 4.5 GiB)
unless matchID production uses another value.

## Running it

On the VM (Ubuntu, Docker, Node 22 + `npm i -g tsx@4.22.4`, jq, zstd):

```sh
git clone https://github.com/rhanka/surch && git clone https://github.com/matchID-project/matchID
zstd -d deces-28M.ndjson.zst -o deces-28M.ndjson        # bulk format, from matchid
CORPUS=$PWD/deces-28M.ndjson MATCHID_SRC=$PWD/matchID \
SURCH_IMAGE=ghcr.io/rhanka/surch:sha-<sha> \
S3_BUCKET=<bucket> S3_ENDPOINT=s3.fr-par.scw.cloud S3_REGION=fr-par S3_ENV_FILE=$HOME/.s3.env \
  nohup surch/deploy/bench-local/vm-surch-ci.sh > surch-ci.log 2>&1 &
```

`$HOME/.s3.env` (mode 600) holds `SURCH_S3_CLIENT_DEFAULT_ACCESS_KEY=` and
`SURCH_S3_CLIENT_DEFAULT_SECRET_KEY=`; the wrapper passes it to the Surch
container with `docker --env-file` only. Without `S3_BUCKET` the snapshot /
restore step is skipped.

Steps, per engine (ES 8.6.1 then Surch): `fair-ab.sh` with the caps
above and `HOLD_SECONDS`; during the hold,
`scripts/bench/deces-backend-load.ts` replays the load corpus
(`scripts/matchid/gen-deces-backend-load.ts`: `SETS` sets of the 17
deces-backend forms, inputs sampled from the indexed corpus, seed 42) —
latency p50 / p95 / p99 / max per form, bulk-link rows/s from 50-row
`_msearch` chunks; Surch only: snapshot to S3, then restore into a fresh
container under the same caps (restore time, time to first query,
restored count, cgroup `memory.peak`) and one more load round on the
restored index. Output: `$OUT/summary.md` and the raw reports.

## Not yet ready on the Surch side

- [x] Wrapper `deploy/bench-local/vm-surch-ci.sh` around `fair-ab.sh`
  (`SURCH_ENV_FILE` passthrough added to `fair-ab.sh`). Not run yet: it
  needs Docker and the VM. The load generator and the load driver were
  run locally against Surch (10 k slice, debug build: 80 searches + 5 link
  chunks, 0 error).
- [x] `deces_v2` query corpus generated from deces-backend `buildRequest.ts`:
  `tests/matchid_compat/replays/deces_backend.json`
  (also needed for exit criterion 2).
- [ ] Bulk-link replay shape confirmed with matchid (default here: 50
  rows per `_msearch`, deces-backend `chunkSize` default, 2 in flight).
- [ ] Artefact size in S3 (the wrapper records the restored data dir
  size as a proxy; an object listing needs credentials on the host).

## Results — run 1, 2026-12-05 (Scaleway fr-par-2, 2 x BASIC3-X4C-16G)

Corpus: `deces-28M.ndjson`, 28 917 511 documents (the July corpus, not
29.3 M). Caps: cpuset 0, 4608m including page cache. Surch image
`sha-26c14d7`, ES 8.6.1 heap 2304m. Raw reports kept on the conductor host
under `~/.cache-tmp/h2a-lanes/surch-cond/surch-ci-2026-12-05/`.

| Run | Engine / config | Outcome | Index docs/s | Disk | RSS / peak anon |
|---|---|---|---|---|---|
| VM1 | ES 8.6.1 | indexed 28.9 M | 14 728 | 9 763 MiB | RSS 2.98 GiB |
| VM2 run 1 | surch 26c14d7, no build budgets | thrash at cap (anon 4587 MiB, PSI full 24 %), stopped | — | — | — |
| VM2 run 2 | surch 26c14d7, budgets, data dir, real mapping | OOM at 21 990 000 docs | — | — | — |
| VM1 | surch 26c14d7, budgets, data dir, real mapping | OOM at 21 990 000 docs (same chunk) | — | — | — |
| VM2 diag | surch 26c14d7, budgets, no data dir, real mapping | OOM at 21 990 000 docs | — | — | anon 4.36 GiB at OOM |
| VM1 diag | surch 26c14d7, budgets, no data dir, July mapping | thrash at cap from ~22 M | — | — | anon 4.58 GiB |
| VM2 diag | surch July `b795b10`, budgets, no data dir, July mapping | indexed 28.9 M | 15 455 | 18 568 MiB | RSS 3.02 GiB / peak anon 3.51 GiB |

ES deces-backend load (50 sets, concurrency 4, link 50 rows x 2 in
flight): search p95 2 164 ms, bulk-link 30.5 rows/s, 0 error. No Surch
load or S3 restore result: the current Surch build never finished
indexing.

Verdict: exit criterion 1 fails with the current code. The cause is a
memory regression in Surch since `b795b10` (2026-07-06): about +1 GiB of
anonymous memory at ~18 M documents (current 3.3–3.4 GiB at ~17 M, July
2.35 GiB at 18.4 M), growing with the document count. Not the 1-core cap,
not the mapping, not persistence (each ruled out by a run above).

Next: bisect the regression locally on `deces-1.36M.ndjson` (anonymous
bytes per document, current vs `b795b10`), fix it, then rerun this
campaign for criteria 1, 3 and 4.
