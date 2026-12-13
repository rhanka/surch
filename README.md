# Surch

Surch is being rebuilt as a Rust port of OpenSearch plus Lucene behavior.

The previous prototype has been archived under `archive/legacy-prototype/`. The active workspace is intentionally blank and will grow through upstream-traceable parity tickets.

## Current Status

- Agentic governance: `AGENTS.md`
- Planning baseline: `PLAN.md`
- Branch/lane plans: `plan/*.md`
- Historical portage execution plan:
  `plan/00_AUTONOMOUS_PORTAGE_EXECUTION.md`
- Upstream references and graphify reports: `docs/portage/`

Compatibility is not claimed until golden tests prove it against the pinned OpenSearch and Lucene references.

## Search execution

`_search`, `_count`, `_msearch`, and scroll pages share one dedicated
search pool. HTTP searches hydrate results on their assigned worker,
including when `SURCH_SOURCE_FETCH_PARALLEL` is enabled for in-process
callers.

| Environment variable | Default |
| --- | --- |
| `SURCH_SEARCH_THREADS` | Available CPU budget, rounded down to at least one worker. On Linux this accounts for CPU affinity and cgroup quota. |
| `SURCH_SEARCH_QUEUE_CAPACITY` | Twice the worker count. Set `0` to reject whenever all worker slots are reserved. |
| `SURCH_SEARCH_QUEUE_BYTES` | 16 MiB of request bodies waiting for workers. |

Invalid values use the defaults. A request that would exceed either queue
limit receives HTTP 429 with `es_rejected_execution_exception` and a
reason naming the limit. Dropping a request while it waits frees its queue
slot and bytes. A scroll page dropped while it waits leaves its cursor
available for retry.

`_msearch` admits the envelope for parsing, then submits individual
searches to the same FIFO queue. The positive integer query parameter
`max_concurrent_searches` limits the number of in-flight items per envelope
and defaults to `max(1, min(search workers, 10))`. Items outside this window
use no queue slots or bytes. When both concurrency and queue capacity use
their defaults, dispatch leaves one waiting slot available for other
requests and resumes as slots become free. An envelope rejected at
admission returns HTTP 429. A rejected item appears in its original
position in the HTTP 200 envelope with `status: 429` and
`error.type: es_rejected_execution_exception`. The
`surch_msearch_items_total` counter records admitted and rejected items.

`took` measures execution on a worker in milliseconds, from the start of
processing to response serialization. Admission queue wait is measured
separately, and cached `_search` responses report `took: 0`. The envelope's
`took` includes parsing and all child work and wait time after initial
admission. Queue depth, wait, rejections, active searches, and execution
duration are available from `/_prometheus_metrics`.

## Workspace

```text
crates/
  surch-types/
  surch-analysis/
  surch-codec/
  surch-store/
  surch-index/
  surch-search/
  surch-api/
```

## Development

```bash
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets --all-features
```

## Portage Rule

Every feature starts from an upstream reference and a golden parity test:

- upstream repository, commit, file, class, method or REST spec
- owner subagent
- allowed and forbidden paths
- failing Surch test before implementation
- passing oracle against upstream or recorded fixture
- verification gates

## Verifying releases

The Surch OCI image published to `ghcr.io/rhanka/surch` is signed via
[cosign](https://github.com/sigstore/cosign) keyless OIDC from the
`release.yml` GitHub Actions workflow. No static keys are involved; the
signature is anchored to the image digest in the Sigstore transparency log.

Verify a published tag with cosign 2.x:

```bash
cosign verify ghcr.io/rhanka/surch:<tag> \
  --certificate-identity-regexp 'https://github.com/rhanka/surch/.github/workflows/release\.yml@.*' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

`<tag>` can be any tag produced by the release workflow (semver
`X.Y.Z`, short `X.Y`, major `X`, or `sha-<short>`). All tags resolve to
the same signed manifest digest.

### Static binaries (minisign)

The static binaries produced by `cargo-dist` (linux gnu/musl x86_64 +
aarch64, darwin x86_64 + aarch64) are signed with
[minisign](https://jedisct1.github.io/minisign/). Each archive is
published next to its `.minisig` signature on the GitHub release page.
The public verification key lives at the repo root in `surch.pub` and
is also attached to every release as an asset.

Verify a downloaded archive:

```bash
# Extract the archive you want to verify, then:
minisign -Vm surch-api-<ver>-<triple>.tar.xz -p surch.pub
```

`minisign -Vm` exits 0 only if the signature is valid for the file
content and was produced by the holder of the matching private key
(stored as a GitHub Actions secret, never present in this repository).

## License

Apache-2.0
