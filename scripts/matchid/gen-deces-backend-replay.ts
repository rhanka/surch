// gen-deces-backend-replay.ts — freeze the deces-backend query corpus
// (`deces_backend.json`, the MVP "deces_v2" contract corpus) by running
// matchID's own `buildRequest` / `RequestInput` on synthetic inputs.
//
// Inputs are drawn deterministically from the public INSEE slice used by
// b1_oracle (`slice-10000.ndjson.gz`); no production query, no user CSV.
// The request bodies are exactly what deces-backend sends to Elasticsearch
// for the same inputs, so the corpus follows matchID when regenerated.
//
// Usage (repo root):
//   MATCHID_BACKEND_SRC=<matchID>/packages/deces-backend/src \
//   NODE_PATH=scripts/matchid/stubs \
//   tsx scripts/matchid/gen-deces-backend-replay.ts \
//     > tests/matchid_compat/replays/deces_backend.json
//
// NODE_PATH supplies a no-op `winston` so matchID's node_modules are not
// needed (deces-backend's logger is the only third-party runtime import on
// the buildRequest path).
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { gunzipSync } from 'node:zlib';
import { execFileSync } from 'node:child_process';

const SRC = process.env.MATCHID_BACKEND_SRC;
if (!SRC) {
  process.stderr.write('MATCHID_BACKEND_SRC must point to packages/deces-backend/src\n');
  process.exit(2);
}
const SLICE = process.env.SLICE || 'tests/matchid_compat/deces/slice-10000.ndjson.gz';
const INDEX = 'deces';

// eslint-disable-next-line @typescript-eslint/no-var-requires
const { buildRequest } = require(resolve(SRC, 'buildRequest.ts'));
// eslint-disable-next-line @typescript-eslint/no-var-requires
const { RequestInput } = require(resolve(SRC, 'models/requestInput.ts'));

let matchidCommit = 'unknown';
try {
  matchidCommit = execFileSync('git', ['-C', resolve(SRC), 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
} catch {
  // not a git checkout: keep `unknown`
}

interface Doc {
  NOM: string; PRENOMS: string; SEXE: string; DATE_NAISSANCE: string;
  COMMUNE_NAISSANCE?: string; DATE_DECES?: string;
}

const docs: Doc[] = gunzipSync(readFileSync(SLICE))
  .toString('utf8')
  .split('\n')
  .filter((line) => line.startsWith('{"NOM"'))
  .map((line) => JSON.parse(line));

// Deterministic seeds: a fixed stride over the slice, keeping documents
// with a complete name and a full birth date.
const seeds: Doc[] = [];
for (let i = 17; seeds.length < 12 && i < docs.length; i += 811) {
  const d = docs[i];
  if (d.NOM && d.PRENOMS && /^\d{8}$/.test(d.DATE_NAISSANCE) && !d.DATE_NAISSANCE.includes('00')) {
    seeds.push(d);
  }
}
if (seeds.length < 12) throw new Error(`only ${seeds.length} seeds in ${SLICE}`);

const ddmmyyyy = (yyyymmdd: string) => `${yyyymmdd.slice(6, 8)}/${yyyymmdd.slice(4, 6)}/${yyyymmdd.slice(0, 4)}`;
const first = (prenoms: string) => prenoms.split(/\s+/)[0];
// One adjacent transposition: what fuzzy / Damerau must absorb.
const typo = (s: string) => (s.length < 4 ? s : s.slice(0, 1) + s[2] + s[1] + s.slice(3));

type Entry = { name: string; request: { method: string; path: string; body?: unknown; body_ndjson?: unknown[] } };
const entries: Entry[] = [];

const search = (name: string, params: Record<string, unknown>, path = `/${INDEX}/_search`) => {
  const input = new RequestInput(params);
  if (input.errors && input.errors.length) throw new Error(`${name}: ${input.errors.join('; ')}`);
  entries.push({ name, request: { method: 'POST', path, body: buildRequest(input) } });
};

const [s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11] = seeds;

// GET/POST /search — simple (`q`) form, min_score 5.
search('q_name', { q: `${first(s0.PRENOMS)} ${s0.NOM}` });
search('q_name_birthdate', { q: `${first(s1.PRENOMS)} ${s1.NOM} ${ddmmyyyy(s1.DATE_NAISSANCE)}` });
search('q_name_typo', { q: `${first(s2.PRENOMS)} ${typo(s2.NOM)}` });
search('q_last_name_only', { q: s3.NOM });

// Advanced form (fuzzy on by default in requestInput.ts).
search('adv_name', { firstName: first(s4.PRENOMS), lastName: s4.NOM });
search('adv_name_no_fuzzy', { firstName: first(s4.PRENOMS), lastName: s4.NOM, fuzzy: 'false' });
search('adv_name_typo', { firstName: first(s5.PRENOMS), lastName: typo(s5.NOM) });
search('adv_name_birthdate', { firstName: first(s6.PRENOMS), lastName: s6.NOM, birthDate: ddmmyyyy(s6.DATE_NAISSANCE) });
search('adv_last_birthdate_range', { lastName: s7.NOM, birthDate: '01/01/1920-31/12/1940' });
search('adv_last_birth_year', { lastName: s7.NOM, birthDate: s7.DATE_NAISSANCE.slice(0, 4) });
search('adv_name_birthcity_sex', {
  firstName: first(s8.PRENOMS), lastName: s8.NOM, birthCity: s8.COMMUNE_NAISSANCE, sex: s8.SEXE,
});
search('adv_last_sort_birthdate', { lastName: s9.NOM, sort: [{ birthDate: 'asc' }] });
search('adv_last_page2', { lastName: s9.NOM, size: 10, page: 2 });
search('adv_last_scroll_first_page', { lastName: s10.NOM, scroll: '1m', size: 100 }, `/${INDEX}/_search?scroll=1m`);

// GET/POST /agg — size 0 with aggregations.
search('agg_last_sex_birthdate', { lastName: s11.NOM, size: 0, aggs: ['sex', 'birthDate'] });
search('agg_q_departments', { q: s3.NOM, size: 0, aggs: ['birthDepartment', 'deathDepartment', 'deathAge'] });

// Bulk link (/search/csv): one `_msearch` chunk of 50 rows (default
// chunkSize), default block {scope: [name, birthDate], minimum_match: 1,
// should: true}, dates in the default JJ/MM/AAAA format.
const block = { scope: ['name', 'birthDate'], minimum_match: 1, should: true };
const rows = [];
for (let i = 101; rows.length < 50 && i < docs.length; i += 197) {
  const d = docs[i];
  if (!d.NOM || !d.PRENOMS || !/^\d{8}$/.test(d.DATE_NAISSANCE)) continue;
  const lastName = rows.length % 5 === 4 ? typo(d.NOM) : d.NOM;
  rows.push({ firstName: first(d.PRENOMS), lastName, birthDate: ddmmyyyy(d.DATE_NAISSANCE), block });
}
const msearch: unknown[] = [];
for (const row of rows) {
  msearch.push({ index: INDEX });
  msearch.push(buildRequest(new RequestInput({ ...row, dateFormat: 'dd/MM/yyyy' })));
}
entries.push({ name: 'bulk_link_chunk_50', request: { method: 'POST', path: '/_msearch', body_ndjson: msearch } });

const replay = {
  name: 'deces_backend',
  dataset: INDEX,
  description:
    'MVP deces_v2 contract corpus: request bodies produced by deces-backend buildRequest/RequestInput ' +
    `(matchID ${matchidCommit}) on synthetic inputs drawn from ${SLICE.split('/').pop()}. ` +
    'Generated by scripts/matchid/gen-deces-backend-replay.ts; do not edit by hand.',
  generator: {
    script: 'scripts/matchid/gen-deces-backend-replay.ts',
    matchid_commit: matchidCommit,
    slice: SLICE,
  },
  requests: entries,
};
process.stdout.write(JSON.stringify(replay, null, 2) + '\n');
