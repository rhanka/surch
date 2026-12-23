// gates.mjs — the single final protocol, Surch against Elasticsearch, as pure
// code: what is frozen, the target of every criterion, how a verdict is given.
// No process is started and no file is read here (evidence.mjs reads the raw
// files, proto-final.mjs runs the series).
//
// Verdicts (section 3 of the protocol):
//   MET          valid measure, target reached
//   NOT_MET      valid measure, target missed: the ratio is published
//   INVALID      a proof is missing. Never a partial success, never run again
//   NOT_COVERED  not measured, and said so
// Ratios are compared unrounded and printed cut, never rounded: 1.98x is
// NOT_MET, and so is 1.99999x. No mean is taken between criteria.

export const GIB = 1024 ** 3;

/** Section 2 of the protocol. Any other value is another protocol: INVALID. */
export const FROZEN = Object.freeze({
  expectCount: 29_357_141,
  surchImage: 'ghcr.io/rhanka/surch:sha-2cd74e6cbb60058429d4e1864cbcdf465346b7bc',
  surchDigest: 'sha256:dc6b080cf1ea93a50286db32ebb0ed8867fd5956a51f24d78bab1f372962ddec',
  esVersion: '8.6.1',
  cpus: 3.5,
  memoryBytes: 10 * GIB,
  esHeapBytes: 3 * GIB,
  resultCaches: 'disabled',
});
export const SURCH_COMMIT = FROZEN.surchImage.split(':sha-')[1];
/** The corpus of the earlier campaigns. A run that expects it, or finds it, is INVALID. */
export const FORMER_COUNT = 28_917_511;
/** The protocol freezes the version only; this is the digest matchID ran it from (campaign/bundle.sh). */
export const ES_DIGEST = 'sha256:159534b0af912835c708face6c4620029adbbd0d27c8cccd34968d2dba8d74b8';

export const LIMITS = Object.freeze({
  targetRatio: 2,
  noise: [1.8, 2.2],
  minSamples: 50,
  stealP95Pct: 10,
  samplerGapS: 10,
  hardBoundS: { A: 1_200, B: 4_500 },
  dataprepMaxS: 720,
});

/** Elasticsearch in indexing, measured on 2026-12-21 on a PRO2-L. It is not run again. */
export const ES_INDEXING = Object.freeze({ wallS: 690.758, peakBytes: 93_273_055_232 });

/** Settings of the monthly dataprep, as matchID writes them in indexing-<engine>.json. */
export const DATAPREP = Object.freeze({
  build_method: 'dataprep', dataprep_input_prefix: 'campaign-v1-m/dataprep-input',
  dataprep_backend_image: 'matchid/matchid-backend:0.4.0-300ef7', wall_scope: 'recipe_trigger_to_poll_end',
  es_threads: 30, recipe_threads: 32, recipe_queue: 34, chunk_size: 75_000, es_chunk: 500,
});

export const SEARCH = Object.freeze({ clients: [1, 4, 8, 16], stageMs: 45_000 });
export const LOT = Object.freeze({ batches: 200, batchRows: 50, rows: 10_000, inFlight: 3 });
export const PARITY_QUERIES = 292;
/** Samples per engine written in the protocol. The first two are set by its own query mix. */
export const TYPES = Object.freeze({
  'no-fuzzy': { title: 'Search without fuzziness (prefix, range, sort)', samples: 75, exact: true },
  fuzzy: { title: 'Search with fuzziness', samples: 180, exact: true },
  'post-search': { title: 'Real POST /search', samples: 377 },
  'get-search': { title: 'Real GET /search', samples: 96 },
  'by-id': { title: 'Real record by id', samples: 52 },
  msearch: { title: '_msearch batch of 50, 3 in flight', samples: LOT.batches, exact: true },
});

const TWICE_FASTER = '<= 0.50x ES (2x)';
const TWICE_MORE = '>= 2x ES';
/**
 * Every verdict of the protocol. "better" says which way the measure improves;
 * "steps" are the judged phases, whose CPU steal and sampling gaps count.
 */
export const GATES = Object.freeze([
  { id: 'c1-indexing', criterion: 1, stage: 'A', better: 'lower', unit: 's', words: 'speed', title: 'Indexing, wall time of the dataprep', target: '<= 345.379 s, i.e. >= 85 000 docs/s (2x)' },
  { id: 'c2-throughput', criterion: 2, stage: 'B', better: 'higher', unit: 'req/s', words: 'speed', title: 'Simple search, throughput at saturation', target: TWICE_MORE, steps: ['search'] },
  { id: 'c2-p50', criterion: 2, stage: 'B', better: 'lower', unit: 'ms', words: 'speed', title: 'Simple search, p50 at 1 client', target: TWICE_FASTER, steps: ['search'] },
  { id: 'c2-p95', criterion: 2, stage: 'B', better: 'lower', unit: 'ms', words: 'speed', title: 'Simple search, p95 at 1 client', target: TWICE_FASTER, steps: ['search'] },
  ...Object.entries(TYPES).map(([type, { title }]) => ({
    id: `c3-${type}`, criterion: 3, stage: 'B', better: 'lower', unit: 'ms', words: 'speed', title: `p95: ${title}`, target: TWICE_FASTER,
    steps: [type === 'msearch' ? 'lot' : type.endsWith('fuzzy') ? 'types' : 'traffic'],
  })),
  { id: 'c4-rows', criterion: 4, stage: 'B', better: 'higher', unit: 'rows/s', words: 'speed', title: 'CSV lot, rows per second', target: TWICE_MORE, steps: ['lot'] },
  { id: 'c4-rows-cpu', criterion: 4, stage: 'B', better: 'higher', unit: 'rows/CPU-s', words: 'speed', title: 'CSV lot, matched rows per CPU second', target: TWICE_MORE, steps: ['lot'] },
  { id: 'c5-indexing-memory', criterion: 5, stage: 'A', better: 'lower', unit: 'bytes', words: 'size', title: 'Memory while indexing, memory.peak', target: '<= 46 636 527 616 bytes (2x)' },
  { id: 'c5-search-memory', criterion: 5, stage: 'B', better: 'lower', unit: 'bytes', words: 'size', title: 'Memory while searching, highest anonymous memory from the start to the stop of the engine', target: TWICE_FASTER, steps: ['restore', 'lot', 'types', 'search', 'parity', 'traffic'] },
  { id: 'c6-disk', criterion: 6, stage: 'B', better: 'lower', unit: 'bytes', words: 'size', title: 'Disk, du -sb of the restored index before any query', target: TWICE_FASTER, steps: ['restore'] },
  { id: 'c7-queries', criterion: 7, stage: 'B', better: 'none', title: 'Parity, 292 queries', target: '292/292, 0 gap', steps: ['parity'] },
  { id: 'c7-lot', criterion: 7, stage: 'B', better: 'none', title: 'Parity, 10 000 rows of the lot', target: '0 gap', steps: ['lot'] },
  { id: 'c7-traffic', criterion: 7, stage: 'B', better: 'none', title: 'Parity, fingerprints of the real traffic', target: '0 gap', steps: ['traffic'] },
]);

export const CRITERIA = Object.freeze({
  1: 'Indexing', 2: 'Simple search', 3: 'p95 by search type', 4: 'CSV lot', 5: 'Memory', 6: 'Disk', 7: 'Parity',
});

/** What the protocol leaves out, and says so in every summary. */
export const NOT_COVERED = Object.freeze({
  'indexing-writers': 'Indexing with 1 and 8 writers, and the ceiling of the dataprep itself.',
  'user-latency': 'Time seen by a user through the backend and the network.',
  phrase: 'Phrase search: the matchID backend sends none.',
  'aggregations-scroll': 'p95 of aggregations (25 samples) and of scroll pages (20): under 50 samples. Known warning: aggregations 1.48x slower on Surch on 2026-12-21, at 4x load.',
  'aggregation-parity': 'Content of aggregations in the real traffic: replay-run.mjs fingerprints hits and totals only.',
  'lot-totals': 'Total of each row of the CSV lot: the captured requests switch it off (track_total_hits: false), so only status and documents are compared.',
  'csv-application': 'Reading of the CSV, application score and writing of the result by the backend.',
  'smallest-memory': 'Smallest memory that is enough for each engine, and total memory of the machine.',
  'disk-peak': 'Disk peak while indexing, and growth after months of updates.',
  'es-self-parity': 'Elasticsearch compared with itself, and parity on all the production queries.',
});

export class Unusable extends Error {}

/** The finite number at a dotted path, or no answer at all. */
export function num(value, path) {
  const found = path.split('.').reduce((v, key) => (v !== null && typeof v === 'object' ? v[key] : undefined), value);
  if (typeof found !== 'number' || !Number.isFinite(found)) throw new Unusable(`missing measure: ${path}`);
  return found;
}
/** Same, for a quantity that is never 0 when it was measured. */
export function positive(value, path) {
  const n = num(value, path);
  if (n <= 0) throw new Unusable(`${path} is ${n}: nothing was measured`);
  return n;
}

/** Nearest-rank percentile, as the series of matchID compute theirs. */
export function percentile(values, p) {
  if (values.length === 0) throw new Unusable('no sample');
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.max(0, Math.ceil(sorted.length * p) - 1)];
}

/** Four decimals, cut: a ratio under the target never prints as the target. */
export const cut = (n) => /^-?\d+(\.\d{0,4})?/.exec(n.toFixed(15))?.[0] ?? String(n);

const WORDS = { speed: ['faster', 'equal', 'slower'], size: ['smaller', 'equal', 'larger'] };

/** Verdict on two valid measures. Doubling is exact in binary: nothing is rounded before the comparison. */
export function compare(gate, es, surch) {
  if (![es, surch].every((n) => typeof n === 'number' && Number.isFinite(n) && n > 0)) {
    throw new Unusable(`missing or zero measure (ES ${es}, Surch ${surch})`);
  }
  const [large, small] = gate.better === 'higher' ? [surch, es] : [es, surch];
  const ratio = large / small;
  const met = large >= LIMITS.targetRatio * small;
  const standing = WORDS[gate.words][large > small ? 0 : large === small ? 1 : 2];
  const notes = ratio >= LIMITS.noise[0] && ratio <= LIMITS.noise[1] ? ['within the noise margin (1.8x to 2.2x)'] : [];
  return { verdict: met ? 'MET' : 'NOT_MET', ratio, standing, notes };
}

/** Requested parameters that are not the frozen ones. */
export function deviations(parameters) {
  return Object.entries(FROZEN).flatMap(([key, want]) => {
    const got = parameters?.[key];
    if (got === want) return [];
    const former = key === 'expectCount' && got === FORMER_COUNT ? ' (the former corpus)' : '';
    return [`${key} is ${JSON.stringify(got)}${former}, the protocol freezes ${JSON.stringify(want)}`];
  });
}

const WORST = ['NOT_MET', 'INVALID', 'NOT_COVERED', 'MET'];
/** One valid miss settles "2x everywhere"; failing that, a missing proof does. evaluate() puts an unclosed run before both. */
export const worst = (verdicts) => WORST.find((v) => verdicts.includes(v)) ?? 'INVALID';

/**
 * readings: { [gate id]: () => reading }. A reading is { es, surch, notes? },
 * { gaps, observed, notes? } for parity, or { notCovered: reason }.
 * It throws when a proof is missing. A gate without a reading is INVALID.
 * unclosed: the dates still missing. While there is one the run is INVALID as a
 * whole, a valid miss included; gates and criteria keep their own verdicts.
 */
export function evaluate({ mode, readings, problems = [], unclosed = [], provenance = {} }) {
  const rehearsal = mode !== 'protocol';
  const gates = GATES.map((gate) => {
    const base = { id: gate.id, criterion: gate.criterion, title: gate.title, target: gate.target };
    const none = { es: null, surch: null, ratio: null, standing: null, notes: [] };
    let row;
    try {
      const read = readings[gate.id];
      if (!read) throw new Unusable('no reading for this gate');
      const { notCovered, es, surch, gaps, observed, notes = [] } = read();
      if (notCovered) row = { ...none, verdict: 'NOT_COVERED', observed: notCovered };
      else if (gate.better === 'none') {
        if (!Number.isSafeInteger(gaps) || gaps < 0) throw new Unusable('the gaps were not counted');
        row = { ...none, verdict: gaps === 0 ? 'MET' : 'NOT_MET', observed, notes };
      } else {
        const result = compare(gate, es, surch);
        row = {
          ...none, ...result, es, surch, notes: [...result.notes, ...notes],
          observed: `${cut(result.ratio)}x, ${result.standing} (Surch ${cut(surch)}, ES ${cut(es)} ${gate.unit})`,
        };
      }
    } catch (error) {
      row = { ...none, verdict: 'INVALID', observed: error instanceof Error ? error.message : String(error) };
    }
    // Nothing a rehearsal measures is a measure of the protocol.
    if (rehearsal && (row.verdict === 'MET' || row.verdict === 'NOT_MET')) {
      row = { ...row, verdict: 'NOT_COVERED', observed: `rehearsal, accepts nothing: ${row.observed}` };
    }
    return { ...base, ...row };
  });
  const criteria = Object.entries(CRITERIA).map(([n, title]) => ({
    criterion: Number(n), title, verdict: worst(gates.filter((g) => g.criterion === Number(n)).map((g) => g.verdict)),
  }));
  let verdict = worst(criteria.map((c) => c.verdict));
  if (unclosed.length > 0 || (verdict === 'MET' && problems.length > 0)) verdict = 'INVALID';
  return {
    schema: 'surch.bench.proto-final.v1', mode, verdict, twice_everywhere: !rehearsal && verdict === 'MET',
    problems, unclosed, criteria, gates, not_covered: Object.values(NOT_COVERED), provenance,
  };
}

/** 0 every criterion met; 1 a valid miss; 3 a proof is missing or a criterion was not measured; 4 a rehearsal where all was read. */
export function exitCode(summary) {
  if (summary.mode !== 'protocol') {
    return summary.problems.length === 0 && summary.gates.every((g) => g.verdict === 'NOT_COVERED') ? 4 : 3;
  }
  if (summary.twice_everywhere) return 0;
  return summary.verdict === 'NOT_MET' ? 1 : 3;
}

const text = (value) => String(value).replace(/\|/g, '\\|').replace(/\s*\n\s*/g, ' ');
const LABEL = { MET: 'MET', NOT_MET: '**NOT MET**', INVALID: '**INVALID**', NOT_COVERED: 'NOT COVERED' };

export function renderMarkdown(summary) {
  const lines = ['# Final protocol: Surch against Elasticsearch', '', `Is Surch twice as good on every criterion: ${LABEL[summary.verdict]} (${summary.mode}).`];
  if (summary.mode !== 'protocol') lines.push('', 'A rehearsal checks the harness only. It accepts nothing.');
  if (summary.unclosed.length > 0) lines.push('', `The run is not closed, so it is INVALID whatever the verdicts below: ${text(summary.unclosed.join('; '))}.`);
  if (summary.problems.length > 0) lines.push('', '## Problems of the run', '', ...summary.problems.map((p) => `- ${text(p)}`));
  lines.push('', '## Criteria', '', '| # | criterion | verdict |', '|---|---|---|');
  for (const c of summary.criteria) lines.push(`| ${c.criterion} | ${c.title} | ${LABEL[c.verdict]} |`);
  lines.push('', '## Gates', '', '| gate | target | observed | verdict | notes |', '|---|---|---|---|---|');
  for (const g of summary.gates) lines.push(`| ${[g.title, g.target, g.observed, LABEL[g.verdict], g.notes.join('; ')].map(text).join(' | ')} |`);
  lines.push('', 'INVALID is a missing proof. It is neither a success nor a failure, and it is not run again.');
  lines.push('', '## Not covered', '', ...summary.not_covered.map((n) => `- ${n}`));
  lines.push('', '## Provenance', '', '```json', JSON.stringify(summary.provenance, null, 2), '```', '');
  return lines.join('\n');
}
