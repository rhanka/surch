import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { closeSync, createReadStream, mkdirSync, openSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { createGunzip } from 'node:zlib';

// Use dedicated servers. With an ES URL, only the invented semantic fixture
// is sent to either server. The file-backed qualification is Surch-only.
const [surch, elastic = '-', fixture = 'tests/matchid_compat/deces/slice-10000.ndjson.gz', layout] =
  process.argv.slice(2);
const benchmark = surch === '--release-abba' || surch === '--release-main-pr';
const es = benchmark || elastic === '-' ? null : elastic;
const suffix = randomUUID().slice(0, 8);
const batchSize = 20;
const queryCount = 240;
const releaseRepeats = 2;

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

function withDataprepFields(id, doc, dense) {
  const last = fold(doc.NOM);
  const first = fold(doc.PRENOMS ?? doc.PRENOM);
  const firstNames = first.split(' ').slice(0, 2).join(' ');
  // Python's set order varies with its process seed. Pick a reproducible
  // order for each document so both engines receive the same material.
  const nameParts = hash(`name:${id}`) % 2 === 0 ? [last, first] : [first, last];
  const date = dense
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

async function* fileDocuments() {
  const stream = createReadStream(fixture);
  const lines = createInterface({
    input: fixture.endsWith('.gz') ? stream.pipe(createGunzip()) : stream,
    crlfDelay: Infinity,
  });
  let id;
  for await (const line of lines) {
    if (!line) continue;
    if (id === undefined) {
      id = JSON.parse(line).index._id;
      assert.equal(typeof id, 'string');
      continue;
    }
    yield [id, JSON.parse(line)];
    id = undefined;
  }
  assert.equal(id, undefined, 'Unpaired bulk action');
}

async function ingest(base, index, deaths, documents = fileDocuments(), dense = layout === 'dense') {
  await ok(base, 'PUT', `/${index}`, mapping(deaths));
  const started = performance.now();
  let docs = 0;
  const buffer = [];
  const samples = [];
  const flush = async () => {
    const result = await ok(base, 'POST', `/${index}/_bulk`, buffer.join('\n') + '\n');
    assert.equal(result.errors, false, JSON.stringify(result.items?.find((item) => item.index?.error)));
    buffer.length = 0;
  };
  for await (const [id, source] of documents) {
    const doc = withDataprepFields(id, source, dense);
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
    if (buffer.length === 2000) await flush();
  }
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

async function counters(base = surch) {
  const response = await fetch(base + '/_prometheus_metrics', { signal: AbortSignal.timeout(10_000) });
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

function rss(pid = process.env.SURCH_QUALIFICATION_PID) {
  if (!pid) return null;
  const status = readFileSync(`/proc/${pid}/status`, 'utf8');
  const kb = (name) => Number(new RegExp(`^${name}:\\s+(\\d+) kB`, 'm').exec(status)[1]);
  return { peak_kib: kb('VmHWM'), final_kib: kb('VmRSS') };
}

function assertOracleHits(local, expected, label) {
  // A single shard and fewer than 10 synthetic documents guarantee that
  // top-10 contains every match. A tie can reorder IDs, never replace one.
  for (const result of [local, expected]) {
    assert.equal(result.total.relation, 'eq', label);
    assert.equal(result.hits.length, result.total.value, label);
    assert.equal(new Set(result.hits.map(([id]) => id)).size, result.hits.length, label);
  }
  const canonical = (result) => ({
    ...result,
    hits: [...result.hits].sort(([idA, bitsA], [idB, bitsB]) =>
      bitsB - bitsA || idA.localeCompare(idB)),
  });
  assert.deepEqual(local.hits.map(([, bits]) => bits), expected.hits.map(([, bits]) => bits), label);
  assert.deepEqual(canonical(local), canonical(expected), label);
}

async function qualify(deaths) {
  const index = `span-qualification-${suffix}-${deaths ? 'deaths' : 'dataprep'}`;
  try {
    const { docs, rows, ingest_ms } = await ingest(surch, index, deaths);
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
        console.log(JSON.stringify({
          index, form, casing, queries: rows.length, local_parity: rows.length,
          lazy_topk: after.lazy - before.lazy, dict_miss_noop: after.absent - before.absent,
          scans: after.scans - before.scans, tie_break_reads: after.reads - before.reads,
          changed_vs_absent: changes(baseline), changed_vs_match: changedVsMatch,
          ...timing,
          rss_before: targetRssBefore, rss_after: targetRssAfter, oracle: 'unverified',
        }));
      }
    }
  } finally {
    await request(surch, 'DELETE', `/${index}`);
  }
}

async function semanticCases(base, engine, oracleVersion = null) {
  const index = `span-semantics-${suffix}`;
  const empty = index + '-empty';
  const body = mapping(false);
  body.settings.index.number_of_shards = 1;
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
    assert.equal(cases.length, 30);
    if (oracleVersion) {
      const required = match('t', 'martin');
      cases.push(
        ['uppercase-span', { bool: { must: required, should: span('t', 'MARTIN') } }],
        ['uppercase-omitted', required],
        ['lowercase-span-control', { bool: { must: required, should: span('t', 'martin') } }],
      );
    }
    const results = new Map();
    for (const [name, query, target = index] of cases) {
      const { status, json } = await request(base, 'POST', `/${target}/_search`, {
        size: oracleVersion ? 10 : 20, query, _source: false,
      });
      assert([200, 400, 500].includes(status), `${name}: unexpected HTTP ${status}`);
      console.log(JSON.stringify({
        case: name, engine, oracle: engine === 'elasticsearch' ? oracleVersion : 'unverified', status,
        result: status === 200 ? signature(json.hits) : json.error,
      }));
      results.set(name, { status, result: status === 200 ? signature(json.hits) : json.error });
    }
    return results;
  } finally {
    for (const target of [index, empty]) await request(base, 'DELETE', `/${target}`);
  }
}

async function compareSemantics() {
  assert.notEqual(new URL(es).origin, new URL(surch).origin, 'Surch and ES must be separate endpoints');
  const version = (await ok(es, 'GET', '/')).version.number;
  assert.equal(version, '8.6.1', 'Expected the matchID Elasticsearch oracle');
  const expected = await semanticCases(es, 'elasticsearch', version);
  const actual = await semanticCases(surch, 'surch', version);
  const failures = [];
  for (const [name, oracle] of expected) {
    try {
      const local = actual.get(name);
      assert.equal(local.status, oracle.status, 'HTTP status');
      if (oracle.status === 200) {
        assertOracleHits(local.result, oracle.result, name);
      } else {
        // ES may wrap the same cause in a shard-execution envelope.
        const cause = ({ result }) => result.root_cause?.[0]?.type ?? result.type;
        assert.equal(typeof cause(oracle), 'string', 'ES error type');
        assert.equal(cause(local), cause(oracle), 'Error cause type');
      }
    } catch (error) {
      failures.push(`${name}: ${error.message}`);
    }
  }
  for (const [engine, cases] of [['Elasticsearch', expected], ['Surch', actual]]) {
    try {
      const omitted = cases.get('uppercase-omitted');
      const upper = cases.get('uppercase-span');
      const lower = cases.get('lowercase-span-control');
      assert.equal(omitted.status, 200);
      assert.equal(upper.status, 200);
      assert.equal(lower.status, 200);
      assert(omitted.result.total.value > 0, 'Uppercase comparison needs matching hits');
      assertOracleHits(upper.result, omitted.result, 'Uppercase span has no bonus');
      assert(lower.result.max > omitted.result.max, 'Lowercase span adds a bonus');
    } catch (error) {
      failures.push(`${engine} casing: ${error.message}`);
    }
  }
  assert.equal(failures.length, 0, failures.join('\n'));
  console.log('30 semantic cases and uppercase/omitted/lowercase controls match Elasticsearch 8.6.1');
}

function* denseDocuments(count) {
  const names = ['Varel', 'Solane', 'Tavin', 'Lorvel', 'Darnel', 'Minorel'];
  const firstNames = ['Alven', 'Talia', 'Rovan', 'Ivara'];
  for (let i = 0; i < count; i++) {
    const id = String(i);
    yield [id, {
      NOM: names[hash(`last:${id}`) % names.length],
      PRENOM: firstNames[hash(`first:${id}`) % firstNames.length],
      COMMUNE_NAISSANCE: hash(`city:${id}`) % 2 ? 'Valerin' : 'Montavel',
      PAYS_NAISSANCE: 'Elarie',
    }];
  }
}

async function releasePass(binary, directory, name, form, docs, variant = 'span') {
  const port = process.env.SURCH_BENCH_PORT ?? '17700';
  const url = `http://127.0.0.1:${port}`;
  const log = openSync(join(directory, `${name}.log`), 'w');
  const child = spawn(binary, [], {
    env: { ...process.env, SURCH_HOST: '127.0.0.1', SURCH_PORT: port, SURCH_DATA_DIR: '' },
    stdio: ['ignore', log, log],
  });
  closeSync(log);
  let spawnError;
  child.on('error', (error) => { spawnError = error; });
  const closed = new Promise((resolve) => child.once('close', resolve));
  try {
    let ready = false;
    for (let attempt = 0; attempt < 60; attempt++) {
      if (spawnError) throw spawnError;
      assert.equal(child.exitCode, null, `Surch exited during startup. See ${name}.log`);
      try {
        ready = (await fetch(url, { signal: AbortSignal.timeout(1000) })).ok;
      } catch {
        // Retry while the child is starting.
      }
      if (ready) break;
      await delay(500);
    }
    assert(ready, `Surch did not become healthy. See ${name}.log`);
    const index = 'span-dense';
    const { rows, ingest_ms } = await ingest(url, index, false, denseDocuments(docs), true);
    const warmup = await replay(url, index, form, 'upper', variant, rows);
    assert(warmup.results.every(({ total }) => total.value > 10), 'Dense queries must exceed top-10');
    const rssBefore = rss(child.pid);
    const before = variant === 'span' ? await counters(url) : null;
    const samples = [];
    for (let repeat = 0; repeat < releaseRepeats; repeat++) {
      const { latencies, results } = await replay(url, index, form, 'upper', variant, rows);
      assert.deepEqual(results, warmup.results, 'Repeated queries must return identical hits and scores');
      samples.push(...latencies);
    }
    const rssAfter = rss(child.pid);
    if (before) {
      const after = await counters(url);
      assert.equal(after.absent - before.absent, rows.length * releaseRepeats, 'Dictionary-miss path coverage');
      assert.equal(after.topk - before.topk, rows.length * releaseRepeats, 'Exact bool Top-K coverage');
      assert.equal(after.scans - before.scans, 0, 'Full scans');
      assert.equal(after.reads - before.reads, 0, 'Tie-break reads');
    }
    return {
      ingest_ms, samples_ms: samples, latency_ms: latencySummary(samples),
      rss_before: rssBefore, rss_after: rssAfter,
      result_sha256: createHash('sha256').update(JSON.stringify(warmup.results)).digest('hex'),
    };
  } finally {
    child.kill();
    const forceKill = setTimeout(() => child.kill('SIGKILL'), 5000);
    await closed;
    clearTimeout(forceKill);
  }
}

async function releaseAbba(before, after, directory) {
  assert(before && after && directory,
    'Usage: node scripts/matchid/span-first-qualification.mjs --release-abba BEFORE_BIN AFTER_BIN REPORT_DIR');
  const docs = Number(process.env.SURCH_BENCH_DOCS ?? 60_000);
  assert(Number.isSafeInteger(docs) && docs >= queryCount);
  const revisions = { before: process.env.SURCH_BEFORE_SHA, after: process.env.SURCH_AFTER_SHA };
  const binaries = { before, after };
  const order = ['before', 'after', 'after', 'before'];
  const runs = [];
  mkdirSync(directory, { recursive: true });
  const summary = [
    '# Span-first P2-2 release ABBA', '',
    `Before: ${revisions.before ?? before} · After: ${revisions.after ?? after}`,
    `${docs} invented dense documents. Forms N and D, dataprep mapping, uppercase dictionary miss.`,
    'Each pass starts one Surch process, ingests the same corpus, warms 240 queries and measures 480.',
    'Latency is in ms per 20-item _msearch. Peak RSS is the process high-water mark, including ingestion.',
    '', '| Form | Pass | Revision | p50 | p95 | p99 | max | RSS peak MiB | RSS final MiB |',
    '| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |',
  ];
  const ms = ({ p50, p95, p99, max }) => [p50, p95, p99, max].map((value) => value.toFixed(2));
  const mib = (kib) => (kib / 1024).toFixed(1);
  for (const form of ['N', 'D']) {
    for (const [position, revision] of order.entries()) {
      const pass = position + 1;
      const result = await releasePass(binaries[revision], directory, `${form}-${pass}-${revision}`, form, docs);
      const first = runs.find((run) => run.form === form);
      if (first) assert.equal(result.result_sha256, first.result_sha256, `${form}: before/after result parity`);
      runs.push({ form, pass, revision, ...result });
      writeFileSync(join(directory, 'runs.json'), JSON.stringify({ docs, revisions, order, batchSize, runs }, null, 2) + '\n');
      summary.push(`| ${[form, pass, revision, ...ms(result.latency_ms),
        mib(result.rss_after.peak_kib), mib(result.rss_after.final_kib)].join(' | ')} |`);
    }
  }
  summary.push('', 'Pooled after vs before latency changes by form', '');
  for (const form of ['N', 'D']) {
    const pooled = (ref) => latencySummary(runs.filter(({ form: shape, revision }) =>
      shape === form && revision === ref).flatMap(({ samples_ms }) => samples_ms));
    const baseline = pooled('before');
    const candidate = pooled('after');
    const change = (key) => (100 * (candidate[key] / baseline[key] - 1)).toFixed(2);
    summary.push(`- ${form} p50 ${change('p50')}%, p95 ${change('p95')}%, p99 ${change('p99')}%, max ${change('max')}%.`);
  }
  const markdown = summary.join('\n') + '\n';
  writeFileSync(join(directory, 'summary.md'), markdown);
  process.stdout.write(markdown);
}

const ms = (value) => value.toFixed(2);
const mib = (kib) => (kib / 1024).toFixed(1);
const changePct = (before, after) => 100 * (after / before - 1);
const signedPct = (value) => `${value >= 0 ? '+' : ''}${value.toFixed(2)} %`;

function passageP95(runs, revision) {
  const values = runs.filter((run) => run.revision === revision)
    .map((run) => run.latency_ms.p95).sort((a, b) => a - b);
  const middle = Math.floor(values.length / 2);
  const median = values.length % 2 ? values[middle] : (values[middle - 1] + values[middle]) / 2;
  return { median, min: values[0], max: values.at(-1) };
}

async function releaseMainPr(before, after, directory) {
  assert(before && after && directory,
    'Usage: node scripts/matchid/span-first-qualification.mjs --release-main-pr BEFORE_BIN AFTER_BIN REPORT_DIR');
  const revisions = { before: process.env.SURCH_BEFORE_SHA, after: process.env.SURCH_AFTER_SHA };
  for (const revision of Object.values(revisions)) assert.match(revision ?? '', /^[0-9a-f]{40}$/);
  const docs = Number(process.env.SURCH_BENCH_DOCS ?? 60_000);
  assert(Number.isSafeInteger(docs) && docs >= queryCount);
  const binaries = { before, after };
  const abba = ['before', 'after', 'after', 'before'];
  const order = [...abba, ...abba];
  const measuredQueries = queryCount * releaseRepeats;
  const threshold = 5;
  const runs = [];
  const summary = [
    '# Mesure release main vs PR (sans span_first)', '',
    `- Avant (A, origin/main) : \`${revisions.before}\``,
    `- Après (B, HEAD de la PR) : \`${revisions.after}\``,
    `- ${docs} documents denses inventés et mapping dataprep. Ordre ABBAABBA par forme.`,
    `- Par passage : processus neuf, ingestion, ${queryCount} requêtes d’échauffement, ${measuredQueries} mesurées.`,
    `- Latence en ms par lot de ${batchSize} requêtes. Le RSS pic inclut l’ingestion.`,
  ];
  mkdirSync(directory, { recursive: true });
  for (const [form, label] of [['D', 'dense'], ['N', 'forme N']]) {
    const passages = [];
    summary.push('', `## ${label}`, '',
      '| Passage | Ref | p50 | p95 | p99 | max | RSS pic MiB | RSS final MiB | Ingestion s |',
      '| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |');
    for (const [position, revision] of order.entries()) {
      const pass = position + 1;
      const result = await releasePass(binaries[revision], directory, `${form}-${pass}-${revision}`, form, docs, 'omit');
      const run = { form, pass, revision, ...result };
      passages.push(run);
      runs.push(run);
      writeFileSync(join(directory, 'runs.json'), JSON.stringify({
        docs, revisions, order, batchSize, warmupQueries: queryCount, measuredQueries, runs,
      }, null, 2) + '\n');
      const { p50, p95, p99, max } = result.latency_ms;
      const ref = revision === 'before' ? 'A (main)' : 'B (PR)';
      summary.push(`| ${[pass, ref, ...[p50, p95, p99, max].map(ms),
        mib(result.rss_after.peak_kib), mib(result.rss_after.final_kib),
        (result.ingest_ms / 1000).toFixed(1)].join(' | ')} |`);
    }
    const baseline = passageP95(passages, 'before');
    const candidate = passageP95(passages, 'after');
    const change = changePct(baseline.median, candidate.median);
    summary.push('',
      `${label} médiane p95 : avant ${ms(baseline.median)} ms, après ${ms(candidate.median)} ms, Δ ${signedPct(change)} (seuil swarm ${threshold} %).`,
      `- Min/max des p95 avant : ${ms(baseline.min)} / ${ms(baseline.max)} ms.`,
      `- Min/max des p95 après : ${ms(candidate.min)} / ${ms(candidate.max)} ms.`);
    if (change >= threshold) {
      summary.push('', `Écarts entre passages consécutifs pour ${label}`, '',
        '| Passage avant | Passage après | p95 avant (ms) | p95 après (ms) | Δ p95 |',
        '| ---: | ---: | ---: | ---: | ---: |');
      for (let i = 0; i < passages.length; i += 2) {
        const pair = passages.slice(i, i + 2);
        const a = pair.find((run) => run.revision === 'before');
        const b = pair.find((run) => run.revision === 'after');
        const beforeP95 = a.latency_ms.p95;
        const afterP95 = b.latency_ms.p95;
        summary.push(`| ${a.pass} | ${b.pass} | ${ms(beforeP95)} | ${ms(afterP95)} | ${signedPct(changePct(beforeP95, afterP95))} |`);
      }
    }
    writeFileSync(join(directory, 'summary.md'), summary.join('\n') + '\n');
  }
  process.stdout.write(summary.join('\n') + '\n');
}

if (surch === '--release-main-pr') {
  await releaseMainPr(elastic, fixture, layout);
} else if (benchmark) {
  await releaseAbba(elastic, fixture, layout);
} else {
  assert(surch && (!layout || layout === 'dense'),
    'Usage: node scripts/matchid/span-first-qualification.mjs SURCH_URL [ES_URL|-] [NDJSON[.gz]] [dense]');
  if (es) {
    await compareSemantics();
  } else {
    console.log(JSON.stringify({ semantic_oracle: 'unverified', reason: 'No ES endpoint supplied' }));
    await semanticCases(surch, 'surch');
    await qualify(false);
    await qualify(true);
  }
}
