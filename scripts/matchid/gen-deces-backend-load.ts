// gen-deces-backend-load.ts — load corpus for the surch-ci campaign: SETS
// independent sets of every deces-backend form (deces-backend-forms.ts),
// with inputs sampled from the corpus actually indexed (29.3 M on the VM),
// so the replay measures deces-backend's real query shapes on real names.
//
// One streaming pass over the corpus (NDJSON, plain or .gz; bulk action
// lines are skipped) with a seeded reservoir: the output only depends on
// the corpus and SEED, never on timing.
//
// Usage:
//   MATCHID_BACKEND_SRC=<matchID>/packages/deces-backend/src \
//   NODE_PATH=scripts/matchid/stubs SETS=50 SEED=42 \
//   tsx scripts/matchid/gen-deces-backend-load.ts <corpus.ndjson[.gz]> > load.json
import { createReadStream } from 'node:fs';
import { createInterface } from 'node:readline';
import { createGunzip } from 'node:zlib';
import { buildFormSet, Doc, INDEX, isLinkRow, isSeed, LINK_ROWS, loadBackend, SEEDS_PER_SET } from './deces-backend-forms';

const corpus = process.argv[2];
if (!corpus) {
  process.stderr.write('usage: gen-deces-backend-load.ts <corpus.ndjson[.gz]>\n');
  process.exit(2);
}
const SETS = Number(process.env.SETS || 50);
const SEED = Number(process.env.SEED || 42);
const backend = loadBackend(process.env.MATCHID_BACKEND_SRC);

// mulberry32: small, seeded, deterministic.
let state = SEED >>> 0;
const random = () => {
  state = (state + 0x6d2b79f5) >>> 0;
  let t = state;
  t = Math.imul(t ^ (t >>> 15), t | 1);
  t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};

const wanted = SETS * (SEEDS_PER_SET + LINK_ROWS);
const reservoir: Doc[] = [];
let seen = 0;

async function main() {
  const raw = createReadStream(corpus);
  const input = corpus.endsWith('.gz') ? raw.pipe(createGunzip()) : raw;
  const lines = createInterface({ input, crlfDelay: Infinity });
  for await (const line of lines) {
    if (!line.startsWith('{') || line.startsWith('{"index"') || line.startsWith('{"create"')) continue;
    const doc = JSON.parse(line) as Doc;
    if (!isSeed(doc)) continue;
    seen += 1;
    if (reservoir.length < wanted) {
      reservoir.push(doc);
    } else {
      const j = Math.floor(random() * seen);
      if (j < wanted) reservoir[j] = doc;
    }
  }
  if (reservoir.length < wanted) throw new Error(`only ${reservoir.length} usable documents in ${corpus}, need ${wanted}`);

  const requests = [];
  for (let k = 0; k < SETS; k += 1) {
    const base = k * (SEEDS_PER_SET + LINK_ROWS);
    const seeds = reservoir.slice(base, base + SEEDS_PER_SET);
    const rows = reservoir.slice(base + SEEDS_PER_SET, base + SEEDS_PER_SET + LINK_ROWS).filter(isLinkRow);
    requests.push(...buildFormSet(backend, seeds, rows, `#${k}`));
  }
  const replay = {
    name: 'deces_backend_load',
    dataset: INDEX,
    description:
      `surch-ci load corpus: ${SETS} sets of every deces-backend form (matchID ${backend.commit}), ` +
      `inputs sampled (seed ${SEED}) from ${seen} usable documents of ${corpus.split('/').pop()}.`,
    generator: { script: 'scripts/matchid/gen-deces-backend-load.ts', matchid_commit: backend.commit, sets: SETS, seed: SEED },
    requests,
  };
  process.stdout.write(JSON.stringify(replay) + '\n');
}

main().catch((error) => {
  process.stderr.write(`gen-deces-backend-load: ${error.stack || error}\n`);
  process.exit(1);
});
