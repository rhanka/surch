import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { createReadStream, readFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
import { createGunzip } from 'node:zlib';

// Use dedicated local servers. An optional ES endpoint enables differential
// tests and records previously unverified semantics from its actual replies.
const [surch, elastic = '-', fixture = 'tests/matchid_compat/deces/slice-10000.ndjson.gz', layout] =
  process.argv.slice(2);
assert(surch && (!layout || layout === 'dense'),
  'Usage: node scripts/matchid/span-first-qualification.mjs SURCH_URL [ES_URL|-] [NDJSON[.gz]] [dense]');
const es = elastic === '-' ? null : elastic;
assert(!es || new URL(es).origin !== new URL(surch).origin, 'Surch and ES must be separate endpoints');
const suffix = randomUUID().slice(0, 8);
const batchSize = 20;
const queryCount = 240;
const oracleVersion = es ? (await ok(es, 'GET', '/')).version.number : null;
assert(!es || /^(7\.17|8\.)/.test(oracleVersion), `Unsupported ES version: ${oracleVersion}`);

async function request(base, method, path, payload) {
  const ndjson = typeof payload === 'string';
  const response = await fetch(base + path, {
    method,
    signal: AbortSignal.timeout(60_000),
    headers: { 'content-type': ndjson ? 'application/x-ndjson' : 'application/json' },
    body: ndjson ? payload : JSON.stringify(payload),
  });
  return { status: response.status, json: await response.json() };
}

async function ok(base, method, path, body) {
  const result = await request(base, method, path, body);
  assert(result.status >= 200 && result.status < 300,
    `${method} ${path}: ${result.status} ${JSON.stringify(result.json).slice(0, 500)}`);
  return result.json;
}

const fold = (value) => String(value ?? '').normalize('NFKD').replace(/\p{M}/gu, '')
  .toLowerCase().replace(/[^\p{L}\p{N}]+/gu, ' ').trim();
const hash = (text) => [...text].reduce((value, part) =>
  Math.imul(value ^ part.charCodeAt(0), 16777619) >>> 0, 2166136261);

function withDataprepFields(id, doc) {
  const last = fold(doc.NOM);
  const first = fold(doc.PRENOMS ?? doc.PRENOM);
  const firstNames = first.split(' ').slice(0, 2).join(' ');
  // Python's set order varies with its process seed. Pick a reproducible
  // order for each document so both engines receive the same material.
  const nameParts = hash(`name:${id}`) % 2 === 0 ? [last, first] : [first, last];
  const date = layout === 'dense'
    ? new Date(Date.UTC(1940, 0, 1 + hash(`birth:${id}`) % 240)).toISOString().slice(0, 10).replaceAll('-', '')
    : String(doc.DATE_NAISSANCE ?? '');
  return {
    ...doc, PRENOM: doc.PRENOM ?? firstNames, DATE_NAISSANCE: date,
    matchid_name_match: [...new Set(nameParts)].join(' ').trim(),
    matchid_name_last_match: last, matchid_name_first_match: firstNames,
    matchid_date_birth_str: date,
    matchid_location_city: fold(doc.COMMUNE_NAISSANCE),
    matchid_location_country: fold(doc.PAYS_NAISSANCE),
  };
}

function mapping(deaths) {
  const body = JSON.parse(readFileSync(new URL(
    '../../tests/matchid_compat/deces/mapping_dataprep.json', import.meta.url)));
  const text = { type: 'text', analyzer: 'norm' };
  const keyword = { type: 'keyword' };
  Object.assign(body.mappings.properties, {
    matchid_name_match: deaths ? { type: 'text' } : text,
    matchid_date_birth_str: deaths ? keyword : { type: 'text' },
    matchid_location_city: deaths ? keyword : text,
    matchid_location_country: deaths ? keyword : text,
  });
  return body;
}

async function ingest(base, index, deaths) {
  await ok(base, 'PUT', `/${index}`, mapping(deaths));
  const stream = createReadStream(fixture);
  const lines = createInterface({
    input: fixture.endsWith('.gz') ? stream.pipe(createGunzip()) : stream,
    crlfDelay: Infinity,
  });
  const started = performance.now();
  let id;
  let docs = 0;
  const buffer = [];
  const samples = [];
  const flush = async () => {
    const result = await ok(base, 'POST', `/${index}/_bulk`, buffer.join('\n') + '\n');
    assert.equal(result.errors, false, JSON.stringify(result.items?.find((item) => item.index?.error)));
    buffer.length = 0;
  };
  for await (const line of lines) {
    if (!line) continue;
    if (id === undefined) {
      id = JSON.parse(line).index._id;
      assert.equal(typeof id, 'string');
      continue;
    }
    const doc = withDataprepFields(id, JSON.parse(line));
    buffer.push(JSON.stringify({ index: { _id: id } }), JSON.stringify(doc));
    if (doc.matchid_name_last_match && doc.matchid_date_birth_str &&
        doc.matchid_name_last_match !== doc.matchid_name_last_match.toUpperCase()) {
      samples.push({
        name: doc.matchid_name_last_match, date: doc.matchid_date_birth_str,
        first: doc.matchid_name_first_match, city: doc.matchid_location_city,
        country: doc.matchid_location_country,
      });
    }
    docs++;
    id = undefined;
    if (buffer.length === 2000) await flush();
  }
  assert.equal(id, undefined, 'Unpaired bulk action');
  if (buffer.length) await flush();
  await ok(base, 'POST', `/${index}/_refresh`);
  assert.equal((await ok(base, 'GET', `/${index}/_count`)).count, docs);
  assert(samples.length >= queryCount, 'Insufficient records with surname and birth date');
  return {
    docs,
    ingest_ms: performance.now() - started,
    rows: Array.from({ length: queryCount },
      (_, i) => samples[Math.floor(i * samples.length / queryCount)]),
  };
}

const fields = {
  N: ['NOM', 'DATE_NAISSANCE', 'PRENOM', 'COMMUNE_NAISSANCE', 'PAYS_NAISSANCE'],
  D: ['matchid_name_match', 'matchid_date_birth_str', 'matchid_name_match',
    'matchid_location_city', 'matchid_location_country'],
};
const match = (field, value, fuzziness) =>
  ({ match: { [field]: fuzziness === undefined ? value : { query: value, fuzziness } } });
const span = (field, value, end = 1) =>
  ({ span_first: { match: { span_term: { [field]: value } }, end } });

function query(form, row, casing, variant) {
  const [name, date, first, city, country] = fields[form];
  const term = casing === 'upper' ? row.name.toUpperCase() : row.name;
  const optional = [match(first, row.first), match(city, row.city), match(country, row.country)];
  if (variant === 'match') optional.unshift(match(name, term));
  if (variant === 'span' || variant === 'general') optional.unshift(span(name, term));
  return {
    size: 10, track_total_hits: true, _source: false,
    ...(variant === 'general' ? { highlight: { fields: { missing: {} } } } : {}),
    query: { bool: {
      must: [{ bool: { minimum_should_match: 1, should: [
        { bool: { must: [match(name, row.name, 'AUTO'), match(date, row.date)] } },
        { bool: { must: [match(name, row.name), match(date, row.date, 1)] } },
      ] } }],
      should: [{ bool: { minimum_should_match: 2, should: optional } }],
    } },
  };
}

function scoreBits(score) {
  if (score === null) return null;
  assert(Number.isFinite(score), 'Expected a finite score');
  return new Uint32Array(new Float32Array([score]).buffer)[0];
}

function signature(hits) {
  return {
    total: typeof hits.total === 'number' ? { value: hits.total, relation: 'eq' } : hits.total,
    max: scoreBits(hits.max_score),
    hits: hits.hits.map((hit) => [hit._id, scoreBits(hit._score)]),
  };
}

async function replay(base, index, form, casing, variant, rows) {
  const latencies = [];
  const results = [];
  for (let offset = 0; offset < rows.length; offset += batchSize) {
    const batch = rows.slice(offset, offset + batchSize);
    const body = batch.map((row) =>
      `{"request_cache":false}\n${JSON.stringify(query(form, row, casing, variant))}\n`).join('');
    const started = performance.now();
    const { responses } = await ok(base, 'POST', `/${index}/_msearch`, body);
    latencies.push(performance.now() - started);
    assert.equal(responses.length, batch.length);
    for (const response of responses) {
      assert.equal(response.status, 200, JSON.stringify(response.error ?? {}));
      assert(!response.error);
      results.push(signature(response.hits));
    }
  }
  return { results, latencies };
}

function latencySummary(latencies) {
  const sorted = [...latencies].sort((a, b) => a - b);
  const pct = (p) => sorted[Math.ceil(p * sorted.length) - 1];
  return { p50: pct(0.50), p95: pct(0.95), p99: pct(0.99), max: sorted.at(-1) };
}

async function pairedLatency(index, form, casing, reference, rows) {
  const samples = { span: [], [reference]: [] };
  // Correctness probes have already warmed both variants. Time the two
  // variants in alternating order to reduce ingest and ordering effects.
  for (const variant of ['span', reference, reference, 'span']) {
    const result = await replay(surch, index, form, casing, variant, rows);
    samples[variant].push(...result.latencies);
  }
  const spanMs = latencySummary(samples.span);
  const referenceMs = latencySummary(samples[reference]);
  return {
    span_ms: spanMs,
    reference_ms: referenceMs,
    p50_change_pct: 100 * (spanMs.p50 / referenceMs.p50 - 1),
    p95_change_pct: 100 * (spanMs.p95 / referenceMs.p95 - 1),
  };
}

async function counters() {
  const response = await fetch(surch + '/_prometheus_metrics', { signal: AbortSignal.timeout(10_000) });
  assert(response.ok);
  const lines = (await response.text()).split('\n');
  const read = (key) => Number(lines.find((line) => line.startsWith(key + ' '))?.split(' ').at(-1) ?? 0);
  return {
    lazy: read('surch_span_first_requests_total{regime="lazy_topk"}'),
    absent: read('surch_span_first_requests_total{regime="dict_miss_noop"}'),
    topk: read('surch_search_path_total{path="topk_exact_bool"}'),
    scans: read('surch_dbg_full_scan_fallback_total'),
    reads: read('surch_span_first_reads_total{outcome="window_hit"}') +
      read('surch_span_first_reads_total{outcome="discarded"}'),
  };
}

function rss() {
  const pid = process.env.SURCH_QUALIFICATION_PID;
  if (!pid) return null;
  const status = readFileSync(`/proc/${pid}/status`, 'utf8');
  const kb = (name) => Number(new RegExp(`^${name}:\\s+(\\d+) kB`, 'm').exec(status)[1]);
  return { peak_kib: kb('VmHWM'), final_kib: kb('VmRSS') };
}

function oracleEquivalent(local, expected) {
  if (local.total.value !== expected.total.value || local.max !== expected.max ||
      local.hits.length !== expected.hits.length) return false;
  const scores = new Map(expected.hits);
  const boundary = local.hits.at(-1)?.[1];
  return local.hits.every(([id, bits], offset) =>
    bits === expected.hits[offset][1] && (scores.get(id) === bits ||
      (bits === boundary && local.total.value > local.hits.length && !scores.has(id))));
}

async function qualify(deaths) {
  const index = `span-qualification-${suffix}-${deaths ? 'deaths' : 'dataprep'}`;
  try {
    const { docs, rows, ingest_ms } = await ingest(surch, index, deaths);
    if (es) assert.equal((await ingest(es, index, deaths)).docs, docs);
    console.log(JSON.stringify({ index, fixture, layout: layout || 'original', docs, ingest_ms }));
    for (const form of deaths ? ['D'] : ['N', 'D']) {
      for (const casing of ['upper', 'lower']) {
        const targetRssBefore = rss();
        const before = await counters();
        const fast = await replay(surch, index, form, casing, 'span', rows);
        const after = await counters();
        const general = await replay(surch, index, form, casing, 'general', rows);
        assert.deepEqual(fast.results, general.results, `${form}/${casing}: top-K and general score parity`);
        assert.equal(after.topk - before.topk, rows.length, 'Exact bool Top-K coverage');
        assert.equal(after.scans - before.scans, 0, 'Full scans');
        const baseline = await replay(surch, index, form, casing, 'absent', rows);
        const changes = (other) => fast.results.filter((result, i) =>
          JSON.stringify(result) !== JSON.stringify(other.results[i])).length;
        let changedVsMatch;
        if (casing === 'upper') {
          assert.deepEqual(fast.results, baseline.results);
          assert.equal(after.absent - before.absent, rows.length);
          assert.equal(after.lazy - before.lazy, 0);
          assert.equal(after.reads - before.reads, 0);
        } else {
          assert(after.lazy > before.lazy);
          assert.equal(after.lazy - before.lazy + after.absent - before.absent, rows.length);
          const substitute = await replay(surch, index, form, casing, 'match', rows);
          changedVsMatch = changes(substitute);
          if (form === 'D') {
            assert(changes(baseline) > 0, 'Lowercase control with the span omitted differs');
            assert(changedVsMatch > 0, 'Lowercase control with match substituted differs');
          }
        }
        const timing = await pairedLatency(index, form, casing, casing === 'upper' ? 'absent' : 'match', rows);
        const targetRssAfter = rss();
        let comparison = 'unverified';
        if (es) {
          const expected = await replay(es, index, form, casing, 'span', rows);
          comparison = {
            matching: fast.results.filter((result, i) => oracleEquivalent(result, expected.results[i])).length,
            queries: rows.length, es_ms: latencySummary(expected.latencies),
          };
        }
        console.log(JSON.stringify({
          index, form, casing, queries: rows.length, local_parity: rows.length,
          lazy_topk: after.lazy - before.lazy, dict_miss_noop: after.absent - before.absent,
          scans: after.scans - before.scans, tie_break_reads: after.reads - before.reads,
          changed_vs_absent: changes(baseline), changed_vs_match: changedVsMatch,
          ...timing,
          rss_before: targetRssBefore, rss_after: targetRssAfter, oracle: comparison,
        }));
        if (es) assert.equal(comparison.matching, comparison.queries, 'ES score and hit parity');
      }
    }
  } finally {
    for (const base of [surch, es].filter(Boolean)) await request(base, 'DELETE', `/${index}`);
  }
}

async function semanticCases(base, engine) {
  const index = `span-semantics-${suffix}`;
  const empty = index + '-empty';
  const body = mapping(false);
  body.settings.analysis.analyzer.arret = { tokenizer: 'standard', filter: ['lowercase', 'mots'] };
  body.settings.analysis.filter = { mots: { type: 'stop', stopwords: ['the'] } };
  body.mappings.properties = {
    t: body.mappings.properties.NOM, stop: { type: 'text', analyzer: 'arret' },
    k: { type: 'keyword' }, f: { type: 'text', index_options: 'freqs' },
    docs: { type: 'text', index_options: 'docs' }, b: { type: 'boolean' },
    o: { type: 'object' }, n: { type: 'integer' }, d: { type: 'date' },
    g: { type: 'geo_point' },
  };
  try {
    for (const target of [index, empty]) await ok(base, 'PUT', `/${target}`, body);
    for (const [id, doc] of Object.entries({
      leading: { t: '-Martin', stop: ['Martin the', 'Martin'], k: 'martin',
        f: 'martin', docs: 'martin', b: true, o: { x: 'yes' }, n: 1 },
      hyphen: { t: 'Jean-Martin' }, apostrophe: { t: "D'Artagnan" },
      emptyValue: { t: ['---', 'Martin'] },
    })) await ok(base, 'PUT', `/${index}/_doc/${id}?refresh=true`, doc);
    const cases = [
      ['alphanum-martin-1', span('t', 'martin')],
      ['alphanum-martin-2', span('t', 'martin', 2)],
      ['alphanum-martin-101', span('t', 'martin', 101)],
      ['alphanum-artagnan', span('t', 'artagnan', 2)],
      ['span-term-boost', { span_term: { t: { value: 'martin', boost: 2 } } }],
      ['keyword-present', span('k', 'martin')],
      ['keyword-absent', span('k', 'absent')],
      ['keyword-empty-value', span('k', '')],
      ['keyword-empty-index', span('k', 'martin'), empty],
      ['freqs-present', span('f', 'martin')],
      ['docs-present', span('docs', 'martin')],
      ['numeric-empty-index', span('n', 1), empty],
      ['date-empty-index', span('d', '2020-01-01'), empty],
      ['geo-empty-index', span('g', '0,0'), empty],
      ['type-error-before-dictionary', { bool: { should: [span('k', 'martin'), span('n', 1)] } }],
      ['boolean', span('b', true)], ['object', span('o', 'yes')],
      ['must-absent', { bool: { must: { term: { t: 'absent' } }, should: span('k', 'martin') } }],
      ...[1.5, '1.5', 'abc', 2147483648].map((end) => [`end-${JSON.stringify(end)}`, span('t', 'martin', end)]),
      ['no-match', { span_first: { end: 1 } }],
      ['span-name', { span_term: { t: { value: 'martin', _name: 'named' } } }],
      ['span-alias', { span_term: { t: { term: 'martin' } } }],
      ['span-unknown-key', { span_term: { t: { value: 'martin', unknown: true } } }],
      ['span-empty-value', span('t', '')],
      ...[101, 102, 103].map((end) => [`trailing-stop-end-${end}`, span('stop', 'martin', end)]),
    ];
    for (const [name, query, target = index] of cases) {
      const { status, json } = await request(base, 'POST', `/${target}/_search`, {
        size: 20, query, _source: false,
      });
      assert([200, 400, 500].includes(status), `${name}: unexpected HTTP ${status}`);
      console.log(JSON.stringify({
        case: name, engine, oracle: engine === 'elasticsearch' ? oracleVersion : 'unverified', status,
        result: status === 200 ? signature(json.hits) : json.error,
      }));
    }
  } finally {
    for (const target of [index, empty]) await request(base, 'DELETE', `/${target}`);
  }
}

if (es) await semanticCases(es, 'elasticsearch');
else console.log(JSON.stringify({ semantic_oracle: 'unverified', reason: 'No ES endpoint supplied' }));
await semanticCases(surch, 'surch');
await qualify(false);
await qualify(true);
