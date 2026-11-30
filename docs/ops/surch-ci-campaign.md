# surch-ci campaign — 29.3 M deces under 4.5 GiB / 1 core (VM request)

Status: request drafted 2026-11-30, not yet provisioned. Provisioning is
carried by the matchid session on the OVH GRA11 engine-bench project
(owner decision 2026-11-16: no Kubernetes cluster for Surch).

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
| `bench-engine-2026-11-surch-b3-8`    | b3-8  | 2 / 8 GB         | 100 GB       | 10 h            |
| `bench-engine-2026-11-surch-d2-8`    | d2-8  | 4 shared / 8 GB  | 100 GB       | 10 h            |

The third allowed VM is kept in reserve for a rerun; it is not requested.
Both VMs can run in parallel. Image: Ubuntu 22.04 or 24.04.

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
OVH price list (not verified here).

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

- Location of the `deces` source NDJSON (public INSEE data) reachable
  from GRA11, or a public download URL.
- An S3 bucket (OVH Object Storage, GRA) with a scoped key pair for the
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
(`ghcr.io/rhanka/surch:sha-<sha>`).

Note: `fair-ab.sh` sets the ES heap to half the cap (2.25 GiB at 4.5 GiB)
unless matchID production uses another value.

## Not yet ready on the Surch side

- [ ] Wrapper `deploy/bench-local/vm-surch-ci.sh` around `fair-ab.sh`
  with the caps above, plus the three steps `fair-ab.sh` lacks:
  deces-backend query shapes, bulk-link replay, S3 snapshot / restore.
- [x] `deces_v2` query corpus generated from deces-backend `buildRequest.ts`:
  `tests/matchid_compat/replays/deces_backend.json`
  (also needed for exit criterion 2).
- [ ] Bulk-link replay shape (rows per request, concurrency) confirmed
  with matchid.
