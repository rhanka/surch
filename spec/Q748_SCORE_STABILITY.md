# Q748: score stability between starts

Date: 2026-12-25. Track D (matchID). This page records an owner decision and
the CI test that goes with it. It changes no scoring.

## Finding

The owner's sentence, kept word for word in French:

**« ES donne plusieurs scores selon le démarrage, surch rend l'un d'eux ; pas de correctif de parité »**

## Evidence

Elasticsearch was started eight times on the same local index of 2,000,000
documents, with the request cache off. q748 and q869 are two real matchID
queries. Their text is not published here.

**The identifiers, scores and totals below are invented.** They only show the
shape of the finding: which starts agree, and how many different scores were
seen. The measured values stay in the unpublished matchID files listed under
"Sources".

| Start | Document `example-a`, q748 | Document `example-b`, q869 |
|---:|---:|---:|
| 1 | 3.0 | 6.0 |
| 2 | 1.0 | 5.0 |
| 3 | 2.0 | 4.0 |
| 4 | 1.0 | 4.0 |
| 5 | 2.0 | 6.0 |
| 6 | 3.0 | 6.0 |
| 7 | 1.0 | 4.0 |
| 8 | 1.0 | 5.0 |

- Document `example-a`: 3.0 twice, 1.0 four times, 2.0 twice.
- Document `example-b`: 6.0 three times, 5.0 twice, 4.0 three times.
- The totals do not change from one start to the next (for example q748 = 100
  and q869 = 200 on every start).
- In the `explain` trees of these starts, the document frequency `n` is the
  only input that changes.
- In the recorded Surch replay (`replay-surch.json`), document `example-a` has
  the score that Elasticsearch gives on starts 1 and 6 (3.0 here).

## Sources

- Envelopes, as cited in the lane directive:
  `efc2676a-d8c0-4339-ada7-db8d105c35cc` (authorization for this page and the
  CI test) and `b5cd6717-23a5-42ef-8388-a20e42fe7ce7` (Elasticsearch evidence
  and corrected reporting). Status: `unverified`. Both identifiers are copied
  from the directive; the envelopes were not found or checked locally when this
  page was written.
- matchID files, under `tmp/matchid-lanes/` in the matchID workspace. They are
  not published. The limits section of `TABLEAU-FINAL.md` lifts the earlier 748
  block.
- `crates/surch-search/src/lucene_rewrite.rs`, "Which instance survives a
  deduplication": Surch keeps the first clause where the choice made by Lucene
  depends on a hash seeded per JVM.

SHA-256 of the matchID files as read on 2026-12-25:

```text
4fff2229fcaec09ed3807c09084a9552fef523d10747e3fd146109a125fc67e1  TABLEAU-FINAL.md
50ed135925cdabe7af838b1d9c367d4a0cfe8ea66939de4572e0cb95df946dae  diag2m/essai-es-1.json
ecd7a18a53ebff767268367d702dce60046a849d5390215b5fd59dda2d072168  diag2m/essai-es-2.json
0a4d38fe2cec3e55c8fa6123b463baf7e89fe8e8aa79fdbc85190f0f9a64b8df  diag2m/essai-es-3.json
807d63f67d0093ee9011d7272181ef78e8a0ee5936fa561183dee343b70c680f  diag2m/essai-es-4.json
b35a1ed6639ff509d1c819e0768973112bccd9e8b3bf9476b4034a63f1a49f47  diag2m/essai-es-5.json
c2d203f448a6386215951d39bae45dbb173b9cce4da9f9baf129cb7f350dd760  diag2m/essai-es-6.json
cf548baebcb0b7b3cebd29b2fdfa46804bbccd1f0921623fa6f4918a3a017a54  diag2m/essai-es-7.json
f868eb081ecf13700f19b79b7bafaade0674bf874df2e59a3c1d2da4672a33bb  diag2m/essai-es-8.json
dd0d0f9058df33a670c6f7af144dbe03f5577e1b347ba3f65f57bee62b5ad468  diag2m/replay-surch.json
7effb01526c3785c7a8d8bb66a20475f2c5205f0f0f3fe046572ec6b7521a6d3  diag2m/replay1000-surch.json
```

## Stability test in CI

The `q748-restart-stability` job of `.github/workflows/ci.yml` builds the
release binary and runs `scripts/bench/q748-restart-stability.sh`:

1. Load the committed synthetic slice once (1,000 documents, exact count).
2. Record the reference responses: a fuzzy query whose page ends inside a group
   of equal scores, two queries built like q748, every page of a `composite`
   aggregation, and the document count.
3. Restart the server three times on the same data directory. After each
   restart, send the same requests and compare every response with its
   reference, byte for byte. Only `took` is normalised.

One difference, a dead server or a read error fails the job.

The job then runs `scripts/bench/q748-restart-stability-negative.sh`, which
repeats the test with one fault at a time: a changed score, two exchanged hits
of equal score, a missing `composite` page, a server killed with SIGKILL, and an
unreadable response. Each run must fail with the expected message and leave no
server process. A run without a fault must pass.

## Limits

- The variation is shown for two queries, on this index and these eight starts.
  It does not prove that every score gap is harmless. Gaps are still counted
  and classified in every comparison.
- Eight starts may not show every score that Elasticsearch can give.
- The Surch score of document `example-b` is not covered: the document is outside
  the 10 hits recorded for q869 (`replay1000-surch.json`).
- The CI test checks Surch against itself, with one binary, one index and a
  synthetic fixture. It does not run Elasticsearch, does not index the
  documents again, and measures no speed.
- No general parity with Elasticsearch is claimed.
- This page does not authorize any production step, merge or release.
