// Tests of the verdicts, on made-up outputs: no engine, no process, no network.
// Run: node --test scripts/bench/proto-final/*.test.mjs
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { FROZEN, GATES, LIMITS, compare, cut, deviations, evaluate, exitCode, renderMarkdown } from './gates.mjs';
import { readings } from './evidence.mjs';
import { CONTAINER, uncached } from './plan.mjs';
import { goodEvidence, withCutoffs } from './fixtures.mjs';

const judge = (evidence) => {
  const found = readings(evidence);
  return evaluate({ mode: evidence.run.mode, readings: found.readings, problems: found.problems, unclosed: found.unclosed });
};
/** The summary of a good run once "change" was made to it. */
const after = (change) => {
  const evidence = goodEvidence();
  change(evidence);
  return judge(evidence);
};
const gate = (summary, id) => summary.gates.find((g) => g.id === id);
const verdict = (summary, id) => gate(summary, id).verdict;
const stageB = GATES.filter((g) => g.stage === 'B').map((g) => g.id);
const allVoid = (summary, pattern) => {
  for (const id of stageB) {
    assert.equal(verdict(summary, id), 'INVALID', id);
    assert.match(gate(summary, id).observed, pattern);
  }
  assert.equal(summary.twice_everywhere, false);
};

test('a run exactly twice as good everywhere is accepted', () => {
  const summary = judge(goodEvidence());
  assert.deepEqual(summary.gates.filter((g) => g.verdict !== 'MET'), []);
  assert.equal(summary.gates.length, 18);
  assert.deepEqual([...new Set(summary.gates.map((g) => g.criterion))], [1, 2, 3, 4, 5, 6, 7]);
  assert.equal(summary.twice_everywhere, true);
  assert.equal(exitCode(summary), 0);
});

test('the frozen values are those of the protocol', () => {
  assert.equal(FROZEN.expectCount, 29_357_141);
  assert.equal(FROZEN.surchImage, 'ghcr.io/rhanka/surch:sha-2cd74e6cbb60058429d4e1864cbcdf465346b7bc');
  assert.equal(FROZEN.surchDigest, 'sha256:dc6b080cf1ea93a50286db32ebb0ed8867fd5956a51f24d78bab1f372962ddec');
  assert.deepEqual([FROZEN.esVersion, FROZEN.cpus, FROZEN.memoryBytes], ['8.6.1', 3.5, 10_737_418_240]);
});

test('no rounding: 1.98x and 1.99999x are NOT_MET, 2.05x is MET, both within the noise margin', () => {
  const higher = GATES.find((g) => g.id === 'c4-rows');
  const lower = GATES.find((g) => g.id === 'c6-disk');
  for (const [ratio, expected] of [[1.98, 'NOT_MET'], [1.99999, 'NOT_MET'], [2, 'MET'], [2.05, 'MET'], [1.8, 'NOT_MET'], [2.2, 'MET']]) {
    for (const found of [compare(higher, 100, 100 * ratio), compare(lower, 100 * ratio, 100)]) {
      assert.equal(found.verdict, expected, String(ratio));
      assert.match(found.notes.join(), /within the noise margin/);
    }
  }
  assert.deepEqual([compare(higher, 100, 179.9).notes, compare(higher, 100, 220.1).notes], [[], []]);
  assert.equal(cut(1.99999), '1.9999');
  assert.equal(cut(2.05), '2.0500');
});

test('a missed target publishes its ratio and its standing', () => {
  const summary = after((e) => { e.engines.surch.record.restore.disk_bytes = 10_000_000_000 / 1.98; });
  assert.deepEqual([verdict(summary, 'c6-disk'), gate(summary, 'c6-disk').standing], ['NOT_MET', 'smaller']);
  assert.match(gate(summary, 'c6-disk').observed, /^1\.98/);
  assert.equal(summary.criteria.find((c) => c.criterion === 6).verdict, 'NOT_MET');
  assert.deepEqual([summary.verdict, exitCode(summary)], ['NOT_MET', 1]);
  const standing = (surch) => compare(GATES.find((g) => g.id === 'c2-p95'), 100, surch).standing;
  assert.deepEqual([standing(80), standing(100), standing(120)], ['faster', 'equal', 'slower']);
});

test('a wrong count on either engine voids stage B, the former corpus included', () => {
  for (const engine of ['es', 'surch']) {
    for (const [holder, count] of [['restore', 28_917_511], ['restore', FROZEN.expectCount - 1], ['final', FROZEN.expectCount + 1], ['restore', null]]) {
      allVoid(after((e) => { e.engines[engine].record[holder].count = count; }), /expected exactly 29357141/);
    }
  }
  // Asking for the former count does not make it right.
  allVoid(after((e) => {
    e.run.parameters.expectCount = 28_917_511;
    for (const engine of ['es', 'surch']) for (const holder of ['restore', 'final']) e.engines[engine].record[holder].count = 28_917_511;
  }), /former corpus/);
  assert.equal(verdict(after((e) => { e.stageA.indexing.docs = 28_917_511; }), 'c1-indexing'), 'INVALID');
  assert.equal(verdict(after((e) => { e.parity.engines.surch.doc_count -= 1; }), 'c7-queries'), 'INVALID');
});

test('any deviation from the frozen versions, limits and caches is INVALID', () => {
  for (const key of Object.keys(FROZEN)) {
    assert.equal(deviations({ ...FROZEN, [key]: 'other' }).length, 1, key);
    allVoid(after((e) => { delete e.run.parameters[key]; }), /the protocol freezes/);
  }
  const record = (engine, change) => (e) => change(e.engines[engine].record);
  const changes = [
    record('surch', (r) => { r.image.repo_digests = ['some/image@sha256:other']; }),
    record('surch', (r) => { r.image.repo_digests = []; }),
    record('surch', (r) => { r.image.revision = 'other'; }),
    record('surch', (r) => { r.image.container_image_id = 'sha256:2'; }),
    record('es', (r) => { r.version = '8.6.2'; }),
    record('es', (r) => { r.heap_max_bytes = 1; }),
    record('es', (r) => { r.settings.requests_cache_enabled = true; }),
    record('es', (r) => { delete r.settings; }),
    record('es', (r) => { r.limits.cpu_max = 'max 100000'; }),
    record('surch', (r) => { r.limits.memory_max = 'max'; }),
    record('surch', (r) => { r.limits.memory_swap_max = 'max'; }),
    record('surch', (r) => { r.caches_dropped = false; }),
    (e) => { e.run.series['h-legs.mjs'] = 'other'; },
    (e) => { e.engines.es.record = undefined; },
  ];
  for (const change of changes) allVoid(after(change), /the run is void/);
});

test('OOM and restart void the run', () => {
  for (const [key, value] of [['oom_kill', 1], ['oom_kill', null], ['oom_killed', true], ['restarts', 1], ['running', false]]) {
    allVoid(after((e) => { e.engines.surch.record.final[key] = value; }), /out of memory|restarted/);
  }
  const summary = after((e) => { e.sampler.findLast((r) => r.container === 'proto-surch').oom_kill = 1; });
  // The last reading, while the engine stops, counts for the memory as any other.
  assert.equal(verdict(summary, 'c5-search-memory'), 'INVALID');
  assert.equal(verdict(after((e) => { e.sampler.filter((r) => r.container === 'proto-surch')[200].oom_kill = 1; }), 'c5-search-memory'), 'INVALID');
});

test('the chronology must be whole, in order and within the hard bound', () => {
  for (const key of ['uploaded_at', 'server_deleted_at', 'volume_deleted_at', 'ip_deleted_at']) {
    allVoid(after((e) => { delete e.chronology.stage_b[key]; }), /incomplete chronology/);
  }
  allVoid(after((e) => { e.chronology = undefined; }), /incomplete chronology/);
  allVoid(after((e) => { e.chronology.stage_b.server_deleted_at = e.run.timeline.started_at; }), /before the upload/);
  allVoid(after((e) => { e.run.timeline.created_at = '2026-12-24T08:00:00Z'; }), /hard bound/);
  allVoid(after((e) => { e.run.problems = ['hard bound reached before surch traffic']; }), /hard bound reached/);
  assert.equal(verdict(after((e) => { delete e.chronology.stage_a; }), 'c1-indexing'), 'INVALID');
});

test('a run that is not closed is INVALID as a whole, a valid miss included', () => {
  const missA = (e) => { e.stageA.indexing.wall_s = 400; };
  const missB = (e) => { e.engines.surch.record.restore.disk_bytes = 9e9; };
  const cases = [
    [(e) => { missA(e); delete e.chronology.stage_b; }, 'c1-indexing', /stage B: incomplete chronology/],
    [(e) => { missA(e); delete e.run.timeline.measure_ended_at; }, 'c1-indexing', /stage B: incomplete chronology \(measure_ended_at\)/],
    [(e) => { missB(e); delete e.chronology.stage_a.ip_deleted_at; }, 'c6-disk', /stage A: incomplete chronology \(ip_deleted_at\)/],
  ];
  for (const [change, id, pattern] of cases) {
    const summary = after(change);
    // The miss stays published, by gate and by criterion.
    const { criterion } = gate(summary, id);
    assert.deepEqual([verdict(summary, id), summary.criteria.find((c) => c.criterion === criterion).verdict], ['NOT_MET', 'NOT_MET']);
    assert.deepEqual([summary.verdict, summary.twice_everywhere, exitCode(summary)], ['INVALID', false, 3]);
    assert.match(summary.unclosed.join(), pattern);
    assert.match(renderMarkdown(summary), /not closed, so it is INVALID whatever/);
  }
  // Closed, the same misses settle the run. Stage A is not waited for when it is not supplied.
  for (const change of [missA, missB, (e) => { missB(e); e.stageA = null; delete e.chronology.stage_a; }]) {
    const summary = after(change);
    assert.deepEqual([summary.unclosed, summary.verdict, exitCode(summary)], [[], 'NOT_MET', 1]);
  }
});

test('a gap of more than 10 s in the readings is INVALID for the phases it touches', () => {
  const at = (e, engine, id) => Date.parse(e.run.steps.find((s) => s.engine === engine && s.id === id).started_at);
  const without = (kind, seconds, id = 'types') => (e) => {
    const from = at(e, 'surch', id) + 20_000;
    e.sampler = e.sampler.filter((r) => r.kind !== kind || !(Date.parse(r.t) > from && Date.parse(r.t) < from + seconds * 1_000));
  };
  assert.equal(judge(goodEvidence()).verdict, 'MET');
  assert.equal(after(without('container', 10)).verdict, 'MET');
  for (const kind of ['container', 'host']) {
    const summary = after(without(kind, 12));
    for (const id of ['c3-fuzzy', 'c3-no-fuzzy', 'c5-search-memory']) assert.match(gate(summary, id).observed, /a gap of 12 s/, id);
    assert.equal(verdict(summary, 'c4-rows'), 'MET');
  }
  assert.match(gate(after((e) => { e.sampler = []; }), 'c5-search-memory').observed, /no sample/);
  // A sampler that dies before the end of a phase leaves a gap as well.
  assert.match(gate(after((e) => { const end = at(e, 'surch', 'stop') - 20_000; e.sampler = e.sampler.filter((r) => Date.parse(r.t) < end); }), 'c7-traffic').observed, /a gap of 22 s/);
});

test('CPU steal over 10 % at p95 voids the phase, and only it', () => {
  const steal = (pct, share) => (e) => {
    const s = e.run.steps.find((x) => x.engine === 'es' && x.id === 'lot');
    const rows = e.sampler.filter((r) => r.kind === 'host' && r.t >= s.started_at && r.t <= s.ended_at);
    rows.slice(0, Math.ceil(rows.length * share)).forEach((r) => { r.steal_pct = pct; });
  };
  const summary = after(steal(10.01, 0.1));
  for (const id of ['c3-msearch', 'c4-rows', 'c4-rows-cpu', 'c7-lot']) assert.match(gate(summary, id).observed, /CPU steal of 10.01 %/, id);
  assert.equal(verdict(summary, 'c2-p95'), 'MET');
  assert.equal(after(steal(10, 1)).verdict, 'MET');
  assert.equal(after(steal(90, 0.02)).verdict, 'MET');
  assert.equal(verdict(after(steal(null, 0.02)), 'c4-rows'), 'INVALID');
});

test('memory: a missing or zero reading is INVALID, never a small one', () => {
  for (const [key, value] of [['anon', 0], ['anon', undefined], ['anon', null], ['mem_peak', 0], ['oom_kill', null]]) {
    const summary = after((e) => { e.sampler.filter((r) => r.container === 'proto-surch')[200][key] = value; });
    assert.equal(verdict(summary, 'c5-search-memory'), 'INVALID', `${key} ${value}`);
  }
  assert.equal(verdict(after((e) => { delete e.engines.es.record.final.memory_peak_bytes; }), 'c5-search-memory'), 'INVALID');
  // The highest reading is judged, wherever it stands.
  assert.equal(verdict(after((e) => { e.sampler.filter((r) => r.container === 'proto-surch')[200].anon = 1.6e9; }), 'c5-search-memory'), 'NOT_MET');
});

test('memory: the start and the stop of the engine are inside the window, with the same bounds for both', () => {
  // A peak in one reading, the first or the last of the life of the engine.
  const peak = (engine, pick) => gate(after((e) => { pick(e.sampler.filter((r) => r.container === CONTAINER[engine])).anon = 6e9; }), 'c5-search-memory');
  for (const pick of [(rows) => rows[0], (rows) => rows.at(-1)]) {
    const [es, surch] = [peak('es', pick), peak('surch', pick)];
    assert.deepEqual([es.es, es.surch, es.verdict], [6e9, 1.5e9, 'MET']);
    assert.deepEqual([surch.es, surch.surch, surch.verdict], [3e9, 6e9, 'NOT_MET']);
  }
  const step = (e, engine, id) => e.run.steps.find((s) => s.engine === engine && s.id === id);
  for (const engine of ['es', 'surch']) {
    const record = (e) => e.engines[engine].record;
    // Without these dates, or with dates that narrow the window, the former window is not used instead.
    for (const change of [
      (e) => { delete record(e).engine_started_at; }, (e) => { delete record(e).engine_stopped_at; }, (e) => { record(e).engine_stopped_at = null; },
      (e) => { record(e).engine_started_at = step(e, engine, 'lot').started_at; }, (e) => { record(e).engine_stopped_at = step(e, engine, 'traffic').started_at; },
      (e) => { e.run.steps = e.run.steps.filter((s) => s !== step(e, engine, 'start')); }, (e) => { e.run.steps = e.run.steps.filter((s) => s !== step(e, engine, 'stop')); },
    ]) {
      const summary = after(change);
      assert.match(gate(summary, 'c5-search-memory').observed, new RegExp(`^${engine}: the start and the stop of the engine are not dated`));
      assert.deepEqual([verdict(summary, 'c5-search-memory'), verdict(summary, 'c4-rows')], ['INVALID', 'MET']);
    }
    // The sampler has to cover both phases.
    for (const id of ['start', 'stop']) {
      const summary = after((e) => {
        const { started_at: from, ended_at: to } = step(e, engine, id);
        e.sampler = e.sampler.filter((r) => !(r.container === CONTAINER[engine] && r.t >= from && r.t < to));
      });
      assert.match(gate(summary, 'c5-search-memory').observed, /a gap of \d+ s in the readings/);
      assert.equal(verdict(summary, 'c4-rows'), 'MET');
    }
  }
});

test('disk: zero, missing or measured after a query is INVALID', () => {
  for (const change of [
    (r) => { r.disk_bytes = 0; }, (r) => { delete r.disk_bytes; }, (r) => { r.disk_bytes = null; },
    (r) => { r.disk_at = '2026-12-24T23:00:00Z'; }, (r) => { delete r.disk_at; },
  ]) assert.equal(verdict(after((e) => change(e.engines.es.record.restore)), 'c6-disk'), 'INVALID');
});

test('simple search: an error, a missing stage or no saturation is INVALID', () => {
  for (const change of [
    ({ throughput }) => { throughput.stages[2].errors.timeout = 1; }, ({ throughput }) => { throughput.stages[3].drain_errors.http = 1; },
    ({ throughput }) => { throughput.stages.pop(); }, ({ throughput }) => { delete throughput.stages[1].errors; },
    ({ throughput }) => { throughput.saturation = { concurrency: null, status: 'not_observed' }; }, ({ throughput }) => { throughput.stages[0].duration_ms = 10_000; },
    ({ legs }) => { legs.throughput.cache.valid = false; }, (data) => { data.throughput = undefined; },
  ]) {
    const summary = after((e) => change(e.engines.es));
    for (const id of ['c2-throughput', 'c2-p50', 'c2-p95']) assert.equal(verdict(summary, id), 'INVALID');
  }
  const summary = after((e) => { e.engines.surch.throughput.stages[0].p95_ms = null; });
  assert.deepEqual(['c2-throughput', 'c2-p50', 'c2-p95'].map((id) => verdict(summary, id)), ['MET', 'MET', 'INVALID']);
});

test('p95 by type: at least 50 samples per engine, the same requests, no error', () => {
  const byId = (r) => r.route === 'GET /deces/api/v1/id/:id';
  const drop = (n) => (e) => {
    for (const engine of ['es', 'surch']) {
      const gone = new Set(e.engines[engine].traffic.filter(byId).slice(0, n));
      e.engines[engine].traffic = e.engines[engine].traffic.filter((r) => !gone.has(r));
    }
  };
  assert.match(gate(after(drop(3)), 'c3-by-id').observed, /49 samples, at least 50/);
  const fifty = gate(after(drop(2)), 'c3-by-id');
  assert.deepEqual([fifty.verdict, fifty.notes.includes('the protocol announces 52')], ['MET', true]);
  assert.match(gate(after((e) => { e.engines.surch.traffic.shift(); }), 'c3-post-search').observed, /same requests/);
  const failed = after((e) => { Object.assign(e.engines.es.traffic.find(byId), { ok: false, status: 0, error: 'timeout' }); });
  assert.deepEqual(['c3-by-id', 'c3-post-search', 'c7-traffic'].map((id) => verdict(failed, id)), ['INVALID', 'MET', 'INVALID']);
  // The first two types are a mix set by the protocol: one sample less is another mix.
  assert.equal(verdict(after((e) => { e.engines.es.types.pop(); e.engines.surch.types.pop(); }), 'c3-fuzzy'), 'MET');
  for (const engine of [['es', 'surch'], ['es']]) {
    const short = after((e) => { for (const x of engine) e.engines[x].types = e.engines[x].types.filter((r) => !(r.pass === 1 && r.i === 30)); });
    assert.deepEqual([verdict(short, 'c3-fuzzy'), verdict(short, 'c3-no-fuzzy')], ['INVALID', 'MET']);
  }
  assert.equal(verdict(after((e) => { e.engines.es.typesMeta.stop_reason = 'budget'; }), 'c3-fuzzy'), 'INVALID');
  assert.equal(verdict(after((e) => { e.engines.es.types.find((r) => r.pass === 2 && r.i === 1).wall_ms = null; }), 'c3-no-fuzzy'), 'INVALID');
});

test('CSV lot: 10 000 answered rows, a CPU reading and the control B1, or INVALID', () => {
  const rows = ['c4-rows', 'c4-rows-cpu'];
  const lotMeta = (e) => e.engines.surch.lot.at(-1);
  for (const change of [
    (e) => { e.engines.surch.lot.shift(); }, (e) => { e.engines.surch.lot[3].itemStatuses[7] = 500; },
    (e) => { Object.assign(e.engines.surch.lot[3], { ok: false, error: 'timeout', status: 0 }); },
    (e) => { e.engines.surch.lot.forEach((r) => r.itemTopKHashes?.fill(e.run.lot.empty_page_hash)); }, (e) => { delete e.run.lot.empty_page_hash; },
    // Without a total, unless the pack proves that no request asked for one.
    (e) => { e.run.lot.totals_requested = true; }, (e) => { delete e.run.lot; }, (e) => { e.engines.surch.lot[0].itemTopKHashes[4] = null; },
    (e) => { lotMeta(e).cpuUsecDelta = null; }, (e) => { lotMeta(e).cpuUsecDelta = 0; }, (e) => { lotMeta(e).restarts = null; }, (e) => { lotMeta(e).parityKeyed = false; },
    (e) => { e.engines.es.legs.msearch_concurrent = { status: 'skipped_insufficient_budget', cache: null }; }, (e) => { delete e.engines.es.legs.msearch_concurrent; },
    (e) => { e.run.steps.find((s) => s.id === 'lot').cache.valid = false; }, (e) => { delete e.run.steps.find((s) => s.id === 'lot').cache; },
    (e) => { e.run.steps.find((s) => s.id === 'lot').reasons = ['exit code 1']; }, (e) => { e.run.steps = e.run.steps.filter((s) => s.id !== 'lot'); },
  ]) for (const id of rows) assert.equal(verdict(after(change), id), 'INVALID');
  // 9 000 rows matched something, out of 10 000 answered.
  assert.match(gate(judge(goodEvidence()), 'c4-rows-cpu').notes.join(), /matched rows: ES 9000, Surch 9000/);
  const slower = after((e) => { lotMeta(e).wallMs = 80_001; });
  assert.deepEqual(rows.map((id) => verdict(slower, id)), ['NOT_MET', 'MET']);
});

test('parity: a real gap is NOT_MET, a missing answer or cut-off score is INVALID', () => {
  const query = (change) => gate(after((e) => change(e.parity.results[15], e.parity)), 'c7-queries');
  assert.equal(query((r) => { r.class = 'total_diff'; }).verdict, 'NOT_MET');
  assert.equal(query((r) => { r.tie_equivalent = false; }).verdict, 'NOT_MET');
  assert.equal(query((r) => { Object.assign(r, { class: 'order_score', tie_equivalent: false }); }).verdict, 'NOT_MET');
  assert.equal(query((r) => { r.class = 'incomplete'; }).verdict, 'INVALID');
  assert.match(query((r) => { r.boundary.surch = { ...r.boundary.surch, last_score: null }; }).observed, /no cut-off score/);
  assert.equal(query((_, p) => { p.results.pop(); }).verdict, 'INVALID');
  assert.equal(query((_, p) => { p.cache.es.valid = false; }).verdict, 'INVALID');
  assert.equal(query((_, p) => { p.results.forEach((r) => { r.page_size_es = 0; }); }).verdict, 'INVALID');
  assert.equal(verdict(after((e) => { e.parity = undefined; }), 'c7-queries'), 'INVALID');

  const row = (change) => gate(after((e) => change(e.engines.surch.lot[4])), 'c7-lot');
  assert.equal(row((r) => { r.itemTotals[1].value = 4; }).verdict, 'NOT_MET');
  assert.match(gate(judge(goodEvidence()), 'c7-lot').notes.join(), /no total to compare/);
  assert.equal(verdict(after((e) => { e.run.lot.totals_requested = true; }), 'c7-lot'), 'INVALID');
  assert.equal(row((r) => { r.itemTopKHashes[1] = 'other'; }).verdict, 'MET');
  assert.match(row((r) => { r.itemTopKHashes[1] = 'other'; r.itemTopKMultisetHashes[1] = 'other'; }).observed, /no cut-off score/);
  assert.equal(row((r) => { r.itemTopKHashes = null; }).verdict, 'INVALID');

  const real = (change) => gate(after((e) => change(e.engines.surch.traffic[4], e)), 'c7-traffic');
  assert.equal(real((r) => { r.totalValue = 5; }).verdict, 'NOT_MET');
  assert.equal(real((r) => { r.totalRelation = 'gte'; }).verdict, 'NOT_MET');
  assert.equal(real((_, e) => { e.engines.surch.traffic.splice(4, 1); }).verdict, 'INVALID');
  assert.equal(real((r) => { r.topKOrderedHash = null; }).verdict, 'INVALID');
});

/** The gates of the replayed parity once "change" was made to a row of the lot and to a request of the traffic of Surch. */
const replayed = (change, traffic = change) => {
  const summary = after((e) => {
    withCutoffs(e);
    const r = e.engines.surch.lot[4];
    // One row of the lot, seen as one page.
    const names = { ordered: 'itemTopKHashes', multiset: 'itemTopKMultisetHashes', score: 'itemCutoffScores', state: 'itemCutoffStates', hash: 'itemCutoffHashes' };
    change(new Proxy({}, { set(_, key, value) { r[names[key]][1] = value; return true; } }));
    const t = e.engines.surch.traffic[4];
    const fields = { ordered: 'topKOrderedHash', multiset: 'topKMultisetHash', score: 'cutoffScore', state: 'cutoffState', hash: 'cutoffHash' };
    traffic(new Proxy({}, { set(_, key, value) { t[fields[key]] = value; return true; } }));
  });
  return ['c7-lot', 'c7-traffic'].map((id) => gate(summary, id));
};
const moved = { ordered: 'other' };
const others = { ordered: 'other', multiset: 'other' };

test('cut-off hashes: equal is a tie at the cut, different is a real gap, null is INVALID', () => {
  for (const g of replayed(() => {})) assert.deepEqual([g.verdict, /cut_tie 0, real 0/.test(g.observed)], ['MET', true]);
  for (const g of replayed((p) => Object.assign(p, others))) {
    assert.equal(g.verdict, 'MET');
    assert.match(g.observed, /, 0 gap\(s\) \(.*cut_tie 1, real 0/);
    assert.match(g.notes.join(), /9 decimals/);
  }
  for (const g of replayed((p) => Object.assign(p, others, { hash: 'other' }))) {
    assert.equal(g.verdict, 'NOT_MET');
    assert.match(g.observed, /, 1 gap\(s\) \(.*cut_tie 0, real 1/);
  }
  // Whatever is missing or unknown in the cut-off, nothing is classified. An equal score alone proves nothing.
  for (const cut of [{ hash: null }, { hash: null, state: 'unclassifiable', score: null }, { hash: undefined }, { hash: '' }, { score: null }, { state: 'unclassifiable' }, { state: 'new' }, { state: undefined }]) {
    for (const g of replayed((p) => Object.assign(p, others, cut))) {
      assert.equal(g.verdict, 'INVALID', JSON.stringify(cut));
      assert.match(g.observed, /0 on a full page whose cut is not proven, 1 without a usable cut-off/);
    }
  }
  // Identical pages need no cut-off.
  for (const g of replayed((p) => Object.assign(p, { hash: null, state: 'unclassifiable', score: null }))) assert.equal(g.verdict, 'MET');
});

test('a full page without a total is never a tie at the cut', () => {
  const both = (change) => {
    const summary = after((e) => {
      withCutoffs(e);
      for (const engine of ['es', 'surch']) {
        e.engines[engine].lot[4].itemCutoffStates[1] = 'full_page';
        e.engines[engine].traffic[4].cutoffState = 'full_page';
      }
      const [r, t] = [e.engines.surch.lot[4], e.engines.surch.traffic[4]];
      r.itemTopKHashes[1] = t.topKOrderedHash = 'other';
      change(r, t);
    });
    return ['c7-lot', 'c7-traffic'].map((id) => gate(summary, id));
  };
  const other = (r, t) => { r.itemTopKMultisetHashes[1] = t.topKMultisetHash = 'other'; };
  for (const g of [...both(other), ...both((r, t) => { other(r, t); r.itemCutoffHashes[1] = t.cutoffHash = 'other'; })]) {
    assert.equal(g.verdict, 'INVALID');
    assert.match(g.observed, /1 on a full page whose cut is not proven, 0 without/);
  }
  // One engine is enough.
  for (const g of replayed((p) => Object.assign(p, others, { state: 'full_page' }))) assert.equal(g.verdict, 'INVALID');
  // The same documents in another order do not depend on what follows the page.
  for (const g of both(() => {})) assert.equal(g.verdict, 'MET');
});

test('another order of the same documents: a tie needs equal cut-off hashes when they are published', () => {
  for (const g of replayed((p) => Object.assign(p, moved))) assert.deepEqual([g.verdict, /, tie 1, cut_tie 0/.test(g.observed)], ['MET', true]);
  for (const cut of [{ hash: 'other' }, { hash: null, state: 'unclassifiable', score: null }]) {
    for (const g of replayed((p) => Object.assign(p, moved, cut))) assert.equal(g.verdict, 'INVALID');
  }
  // The earlier runner publishes none: nothing changes.
  const before = after((e) => {
    Object.assign(e.engines.surch.traffic[4], { topKOrderedHash: 'other' });
    Object.assign(e.engines.surch.traffic[5], { topKOrderedHash: 'other', topKMultisetHash: 'other' });
    e.engines.surch.lot[4].itemTopKHashes[1] = 'other';
  });
  assert.equal(gate(before, 'c7-lot').observed, '10000/10000, 0 gap(s) (same 9999, tie 1, status 0, total 0, no_content 0)');
  assert.match(gate(before, 'c7-traffic').observed, /^1 comparison\(s\) differ and carry no cut-off score to classify them/);
});

test('the same documents in the same order with other scores are never the same page', () => {
  const rescored = { multiset: 'other' };
  // The earlier runner: nothing classifies them.
  const lot = after((e) => { e.engines.surch.lot[4].itemTopKMultisetHashes[1] = 'other'; });
  const traffic = after((e) => { e.engines.surch.traffic[4].topKMultisetHash = 'other'; });
  for (const g of [gate(lot, 'c7-lot'), gate(traffic, 'c7-traffic')]) {
    assert.equal(g.verdict, 'INVALID');
    assert.match(g.observed, /^1 comparison\(s\) differ and carry no cut-off score to classify them/);
  }
  // The corrected runner: the cut-off hashes do, as for any other page.
  for (const g of replayed((p) => Object.assign(p, rescored))) assert.deepEqual([g.verdict, /cut_tie 1, real 0/.test(g.observed)], ['MET', true]);
  for (const g of replayed((p) => Object.assign(p, rescored, { hash: 'other' }))) assert.deepEqual([g.verdict, /cut_tie 0, real 1/.test(g.observed)], ['NOT_MET', true]);
  for (const cut of [{ hash: null }, { hash: null, state: 'unclassifiable', score: null }, { hash: undefined }, { state: 'new' }]) {
    for (const g of replayed((p) => Object.assign(p, rescored, cut))) assert.match(`${g.verdict} ${g.observed}`, /^INVALID .*1 without a usable cut-off/);
  }
  for (const hash of [{}, { hash: 'other' }]) {
    for (const g of replayed((p) => Object.assign(p, rescored, { state: 'full_page' }, hash))) assert.match(`${g.verdict} ${g.observed}`, /^INVALID .*1 on a full page/);
  }
  // Same ids, same order, same scores: unchanged with either runner.
  for (const summary of [judge(goodEvidence()), judge(withCutoffs(goodEvidence()))]) {
    assert.match(gate(summary, 'c7-lot').observed, /^10000\/10000, 0 gap\(s\) \(same 10000,/);
    assert.equal(verdict(summary, 'c7-traffic'), 'MET');
  }
});

test('cut-offs published by one engine, or by a part of the records, are expected everywhere', () => {
  const bare = (r) => { for (const key of Object.keys(r)) if (/cutoff/i.test(key)) delete r[key]; };
  for (const strip of [(e) => e.engines.es.traffic.forEach(bare), (e) => bare(e.engines.surch.traffic[4]), (e) => { for (const x of ['es', 'surch']) e.engines[x].traffic.filter((r) => r.type === 'req').forEach(bare); }]) {
    for (const change of [moved, others]) {
      const summary = after((e) => { withCutoffs(e); strip(e); Object.assign(e.engines.surch.traffic[4], { topKOrderedHash: change.ordered, ...(change.multiset ? { topKMultisetHash: change.multiset } : {}) }); });
      assert.match(gate(summary, 'c7-traffic').observed, /1 without a usable cut-off/);
    }
  }
});

test('an _msearch of the traffic is classified page by page', () => {
  const pages = (change) => gate(after((e) => {
    withCutoffs(e);
    for (const engine of ['es', 'surch']) {
      Object.assign(e.engines[engine].traffic.find((r) => r.endpoint === '/_cat/indices/deces'), {
        endpoint: '/_msearch', totalValue: 8, totalRelation: 'eq', topKOrderedHash: ['a', 'b'], topKMultisetHash: ['a', 'b'],
        cutoffScore: [2, 2], cutoffState: ['cut', 'cut'], cutoffReason: [null, null], cutoffHash: ['a', 'b'],
      });
    }
    change(e.engines.surch.traffic.find((r) => r.endpoint === '/_msearch'), e.engines.es.traffic.find((r) => r.endpoint === '/_msearch'));
  }), 'c7-traffic');
  const second = (r) => { r.topKOrderedHash[1] = r.topKMultisetHash[1] = 'other'; };
  assert.equal(pages(() => {}).verdict, 'MET');
  assert.match(pages(second).observed, /cut_tie 1, real 0/);
  assert.match(pages((r) => { second(r); r.cutoffHash[1] = 'other'; }).observed, /cut_tie 0, real 1/);
  assert.equal(pages((r) => { second(r); r.cutoffHash[1] = null; }).verdict, 'INVALID');
  assert.equal(pages((r) => { second(r); r.cutoffState[1] = 'full_page'; }).verdict, 'INVALID');
  // A page that cannot be classified is not hidden by the real gap of another one.
  assert.equal(pages((r) => { second(r); r.cutoffHash[1] = null; r.topKOrderedHash[0] = r.topKMultisetHash[0] = r.cutoffHash[0] = 'other'; }).verdict, 'INVALID');
  // An answer missing on one side, or on both.
  const short = (r) => { r.topKOrderedHash.pop(); r.topKMultisetHash.pop(); };
  assert.match(pages(short).observed, /without an answer/);
  assert.match(pages((r, es) => { short(r); short(es); }).observed, /without an answer/);
});

test('stage A: not supplied is NOT_COVERED, supplied and incomplete is INVALID', () => {
  const ids = ['c1-indexing', 'c5-indexing-memory'];
  const absent = after((e) => { e.stageA = null; });
  assert.deepEqual(ids.map((id) => verdict(absent, id)), ['NOT_COVERED', 'NOT_COVERED']);
  assert.deepEqual([absent.verdict, absent.twice_everywhere, exitCode(absent)], ['NOT_COVERED', false, 3]);
  const changes = [
    (a) => { a.indexing = undefined; }, (a) => { a.image = undefined; }, (a) => { a.snapshot = undefined; }, (a) => { a.sampler = []; },
    (a) => { a.indexing.bulk_ok = false; }, (a) => { a.indexing.failed_subchunks = 1; }, (a) => { a.indexing.es_threads = 8; }, (a) => { a.indexing.recipe_log_wall_s = null; },
    (a) => { a.indexing.wall_s = 721; }, (a) => { a.image.pinned.digest = 'sha256:other'; }, (a) => { a.snapshot.snapshot.state = 'IN_PROGRESS'; }, (a) => { a.indexing.oom_kill = null; },
  ];
  for (const change of changes) {
    const summary = after((e) => change(e.stageA));
    for (const id of ids) assert.equal(verdict(summary, id), 'INVALID', String(change));
  }
  assert.equal(verdict(after((e) => { e.stageA.indexing.wall_s = 0; }), 'c1-indexing'), 'INVALID');
  assert.equal(verdict(after((e) => { e.stageA.indexing.memory_peak_readable = false; }), 'c5-indexing-memory'), 'INVALID');
  // 84 199 docs/s, the best synthetic run so far, is 1.98x.
  const close = gate(after((e) => { e.stageA.indexing.wall_s = FROZEN.expectCount / 84_199; }), 'c1-indexing');
  assert.deepEqual([close.verdict, close.notes[0]], ['NOT_MET', 'within the noise margin (1.8x to 2.2x)']);
});

test('INVALID never becomes a partial success', () => {
  const summary = after((e) => { e.engines.es.types.length = 0; });
  assert.equal(summary.criteria.find((c) => c.criterion === 3).verdict, 'INVALID');
  assert.deepEqual([summary.verdict, summary.twice_everywhere, exitCode(summary)], ['INVALID', false, 3]);
  // A gate nobody reads, or a reading that is not a number, is not a pass.
  const empty = evaluate({ mode: 'protocol', readings: {} });
  assert.ok(empty.gates.every((g) => g.verdict === 'INVALID'));
  for (const bad of [undefined, null, 0, -1, NaN, Infinity, '1']) assert.throws(() => compare(GATES[0], 690, bad), /missing or zero/);
  assert.match(renderMarkdown(summary), /\| 3 \| p95 by search type \| \*\*INVALID\*\* \|/);
});

test('a rehearsal accepts nothing, and still sees what is missing', () => {
  const small = (e) => {
    e.run.mode = 'rehearsal';
    e.run.parameters.expectCount = 27_005;
    e.chronology = undefined;
    e.stageA = null;
    for (const engine of ['es', 'surch']) {
      for (const holder of ['restore', 'final']) e.engines[engine].record[holder].count = 27_005;
      e.engines[engine].record.caches_dropped = false;
      e.parity.engines[engine].doc_count = 27_005;
    }
  };
  const summary = after(small);
  assert.ok(summary.gates.every((g) => g.verdict === 'NOT_COVERED'), JSON.stringify(summary.gates.find((g) => g.verdict !== 'NOT_COVERED')));
  assert.deepEqual([summary.twice_everywhere, exitCode(summary)], [false, 4]);
  assert.equal(exitCode(after((e) => { small(e); e.engines.es.lot.shift(); })), 3);
  // Only the count may differ.
  assert.equal(exitCode(after((e) => { small(e); e.run.parameters.cpus = 4; })), 3);
});

/** Every value of an object, with its path. */
const leaves = (value, path = []) => (value === null || typeof value !== 'object' ? [path] : Object.entries(value).flatMap(([key, v]) => leaves(v, [...path, key])));

test('no reading can go missing in silence', () => {
  // Read, published, and judged by nothing: their absence changes no verdict.
  const free = /^(run\.(timeline\.expires_at|steps\.\d+\.(engine|id))|engines\.surch\.record\.(version|heap_max_bytes|settings)|engines\.es\.record\.image\.revision)/;
  const roots = {
    run: (e) => e.run, 'engines.es.record': (e) => e.engines.es.record, 'engines.surch.record': (e) => e.engines.surch.record,
    'chronology': (e) => e.chronology, 'stageA.indexing': (e) => ({ ...e.stageA.indexing, bulk_fail_reasons: undefined }), 'engines.es.legs': (e) => e.engines.es.legs,
  };
  let checked = 0;
  for (const [name, root] of Object.entries(roots)) {
    for (const path of leaves(root(goodEvidence()))) {
      const full = `${name}.${path.join('.')}`;
      if (free.test(full) || path[0] === 'bulk_fail_reasons') continue;
      // The start and the stop are not judged: only the dates that bound the memory window are read.
      const at = name === 'run' && path[0] === 'steps' ? `${goodEvidence().run.steps[path[1]].id} ${path[2]}` : '';
      if (/^(start|stop) /.test(at) && !['start started_at', 'stop ended_at'].includes(at)) continue;
      const summary = after((e) => {
        const holder = path.slice(0, -1).reduce((o, key) => o[key], name.split('.').reduce((o, key) => o[key], e));
        delete holder[path.at(-1)];
      });
      assert.notEqual(summary.verdict, 'MET', full);
      checked += 1;
    }
  }
  assert.ok(checked > 120, String(checked));
});

test('the response cache is switched off on searches only', () => {
  assert.equal(uncached('/deces/_search'), '/deces/_search?request_cache=false');
  assert.equal(uncached('/deces/_search?request_cache=true'), '/deces/_search?request_cache=false');
  for (const same of ['/deces/_search?scroll=1m', '/_search/scroll', '/deces/_count', '/_cat/indices/deces']) assert.equal(uncached(same), same);
  assert.equal(LIMITS.minSamples, 50);
});
