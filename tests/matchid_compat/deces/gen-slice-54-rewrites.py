#!/usr/bin/env python3
"""Generate tests/matchid_compat/deces/slice-54-rewrites.ndjson.gz deterministically.

Source normative: dossier correctif §3.2, §3.7, §4.3/T3b (Pass 7).
Production observed 0.54% duplicate lines (159,812 / ~29.36M), which maps to
54 rewrites on the 10,000-document slice-10000-backend.ndjson.gz.

Deterministic selection and rewrite rule (zero RNG, byte-reproducible):
- Select 54 documents uniformly across slice-10000-backend.ndjson.gz at
  indices idx = k * STRIDE (k = 0..53, STRIDE = 185, covering ins_0000001
  through ins_0009806).
- Replace each selected document's body with the realistic INSEE backend
  record at (idx + DONOR_OFFSET) % N (DONOR_OFFSET = 7), keeping the target's
  _id and UID and setting SOURCE_LINE = 10001 + k (second bulk batch).
- Every rewritten document has strictly different NOM and PRENOMS while
  remaining 100% schema-valid against mapping_real.json.
"""

import argparse
import gzip
import hashlib
import json
import sys
from pathlib import Path

REWRITE_COUNT = 54
STRIDE = 185
DONOR_OFFSET = 7
SOURCE_LINE_BASE = 10_001

DEFAULT_INPUT = Path("tests/matchid_compat/deces/slice-10000-backend.ndjson.gz")
DEFAULT_OUTPUT = Path("tests/matchid_compat/deces/slice-54-rewrites.ndjson.gz")


def load_slice(path: Path) -> list[tuple[dict, dict]]:
    with gzip.open(path, "rt", encoding="utf-8") as fh:
        lines = [line for line in fh.read().splitlines() if line]
    if len(lines) % 2 != 0:
        raise ValueError(f"{path}: expected even NDJSON line count, got {len(lines)}")
    docs: list[tuple[dict, dict]] = []
    for i in range(0, len(lines), 2):
        action = json.loads(lines[i])
        source = json.loads(lines[i + 1])
        docs.append((action, source))
    return docs


def build_rewrites(docs: list[tuple[dict, dict]]) -> bytes:
    total = len(docs)
    if (REWRITE_COUNT - 1) * STRIDE >= total:
        raise ValueError(f"slice too small ({total} docs) for {REWRITE_COUNT}x{STRIDE}")

    seen_ids: set[str] = set()
    out_lines: list[str] = []
    for k in range(REWRITE_COUNT):
        idx = k * STRIDE
        donor_idx = (idx + DONOR_OFFSET) % total
        action, orig_source = docs[idx]
        _, donor_source = docs[donor_idx]

        doc_id = action["index"]["_id"]
        if doc_id in seen_ids:
            raise ValueError(f"duplicate target _id: {doc_id}")
        seen_ids.add(doc_id)

        rewritten = dict(donor_source)
        rewritten["UID"] = doc_id
        rewritten["SOURCE_LINE"] = SOURCE_LINE_BASE + k

        if rewritten.get("NOM") == orig_source.get("NOM"):
            raise ValueError(f"rewrite {doc_id} kept identical NOM")
        if rewritten.get("PRENOMS") == orig_source.get("PRENOMS"):
            raise ValueError(f"rewrite {doc_id} kept identical PRENOMS")
        if rewritten == orig_source:
            raise ValueError(f"rewrite {doc_id} produced identical source")

        out_lines.append(json.dumps(action, ensure_ascii=False, separators=(",", ":")))
        out_lines.append(json.dumps(rewritten, ensure_ascii=False, separators=(",", ":")))

    if len(seen_ids) != REWRITE_COUNT:
        raise ValueError(f"expected {REWRITE_COUNT} rewrites, got {len(seen_ids)}")

    return ("\n".join(out_lines) + "\n").encode("utf-8")


def write_reproducible_gz(path: Path, payload: bytes) -> str:
    with path.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as gz:
            gz.write(payload)
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate slice-54-rewrites.ndjson.gz")
    parser.add_argument("--input", type=Path, default=DEFAULT_INPUT)
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    args = parser.parse_args()

    docs = load_slice(args.input)
    payload = build_rewrites(docs)
    digest = write_reproducible_gz(args.output, payload)
    print(
        f"gen-slice-54-rewrites: {REWRITE_COUNT} docs ({len(payload)} raw bytes) -> "
        f"{args.output} (sha256:{digest})",
        file=sys.stderr,
    )


if __name__ == "__main__":
    main()
