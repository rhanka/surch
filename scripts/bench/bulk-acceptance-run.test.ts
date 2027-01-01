// Tests of the runs of the acceptance harness, with stand-ins for the two
// binaries: no compilation, no engine. Run: see bulk-acceptance.test.ts.
import assert from 'node:assert/strict';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, test } from 'node:test';
import { buildProfile, evaluate, exitCode, type BenchCell, type Cell, type CellResult, type ServerCell } from './bulk-acceptance-gates.ts';
import { main, readBinaries, reevaluate, runCell } from './bulk-acceptance.ts';

const smoke = buildProfile('smoke');
const root = mkdtempSync(join(tmpdir(), 'bulk-acceptance-'));
after(() => rmSync(root, { recursive: true, force: true }));

const FAKE_SERVER = `#!/usr/bin/env node
const { createServer } = require('node:http');
const fault = process.env.FAKE_FAULT;
if (process.env.SURCH_POSTINGS_DISK !== '1' || process.env.SURCH_STRAY || !process.env._RJEM_MALLOC_CONF) process.exit(9);
const indices = new Map();
let bulks = 0;
createServer((req, res) => {
  const chunks = [];
  req.on('data', (c) => chunks.push(c)).on('end', () => {
    const body = Buffer.concat(chunks).toString();
    const [, index, action] = req.url.split('?')[0].split('/');
    const answer = (value, status = 200) => { res.writeHead(status); res.end(JSON.stringify(value)); };
    if (req.method === 'PUT') { indices.set(index, { ids: new Set(), held: Buffer.alloc(1 << 20, 1) }); return answer({ acknowledged: true }); }
    if (index === '_bulk') {
      bulks += 1;
      if (fault === 'die' && bulks > 3) process.exit(1);
      if (fault === 'hang' && bulks > 3) return;
      const lines = body.trimEnd().split('\\n');
      for (let i = fault === 'drop' ? 2 : 0; i < lines.length; i += 2) { const { _index, _id } = JSON.parse(lines[i]).index; indices.get(_index).ids.add(_id); }
      return answer({ took: 1, errors: fault === 'refuse' && bulks > 3, items: [] });
    }
    if (action === '_count') return answer({ count: indices.get(index).ids.size });
    if (action === '_search') return answer({ timed_out: false, hits: { hits: fault === 'empty' ? [] : [{}] } });
    return answer({});
  });
}).listen(Number(process.env.SURCH_PORT), process.env.SURCH_HOST);
process.on('SIGTERM', () => process.exit(0));
`;
const FAKE_BENCH = `#!/usr/bin/env node
if (process.env.FAKE_FAULT === 'bench-panic') { console.error("thread 'main' panicked at x"); process.exit(101); }
const at = (name) => process.argv[process.argv.indexOf(name) + 1];
const out = (o) => console.log(JSON.stringify({ scale: 'smoke', ...o }));
const seq = { sequencer: { n: 100, p99: 1 }, seal: { n: 1, max: 5 } };
const mode = at('--mode');
if (mode === 'throughput') { console.log('bulk_bench: docs=20000 dup_docs=20000'); for (const d of [0, 10]) console.log('  publish (w4-duppm' + d + '): ' + JSON.stringify(seq)); }
if (mode === 'g1') out({ mode: 'G1', docs: 20000, writers: 2, searchers: 2, refresh_interval: '1s', request_cache: false, search_queries: 5, search_max_ms: 9, bulk_docs_per_s: 9, bulk_alone_docs_per_s: 9, visibility_probes: 2, visibility_lag_p99_ms: 9, publish: seq });
if (mode === 'g2') for (const p of [50, 100]) out({ mode: 'G2', writers: 4, partial_update_pct: p, ops: 10000, docs_per_s: 9, p99_ms: 9, publish: seq });
if (mode === 'g3') out({ mode: 'G3', writers: 4, ops: 10000, docs_per_s: 9, p99_ms: 9 });
if (mode === 'g4') out({ mode: 'G4', indices: 20, threads_before: 9, threads_after: 12, idle_threads: 12 });
if (mode === 'g5') for (const a of [false, true]) out({ mode: 'G5', writers: 4, auto_id: a, docs_per_s: 9 });
if (mode === 'g6') out({ mode: 'G6', put: { n: 1, p99_ms: 1 }, get: { n: 1, p99_ms: 1 }, delete: { n: 1, p99_ms: 1 } });
if (mode === 'http-timeout') out({ mode, docs: 10000, writers: 4, dup_permille: 10, timeout_ms: 10000, max_tries: 3, docs_per_s: 9, docs_per_s_by_third: [9, 9, 9], refresh_s: 1, max_ms: 9, lost_docs: 0, lost_batches: 0, retried_batches: 0, count: 9, expected_count: 9, settled: true, publish: seq });
`;
function fakeBuild(name: string, commit: string): string {
  const dir = join(root, name);
  mkdirSync(dir);
  for (const [file, source] of [['surch-api', FAKE_SERVER], ['bulk_bench', FAKE_BENCH]]) {
    writeFileSync(join(dir, file), `${source}// ${name}\n`);
    chmodSync(join(dir, file), 0o755);
  }
  writeFileSync(join(dir, 'COMMIT'), `${commit}\n`);
  return dir;
}
const candidate = fakeBuild('candidate', 'a'.repeat(40));
const baseline = fakeBuild('baseline', 'b'.repeat(40));

test('candidate and Lot C cannot be the same build', () => {
  assert.deepEqual(readBinaries({ candidate, baseline }).problems, []);
  assert.equal(readBinaries({ candidate, baseline: candidate }).problems.length, 3);
});

test('a whole smoke run, then its raw files read again', async () => {
  const out = join(root, 'run');
  process.env.SURCH_STRAY = '1';
  assert.equal(await main(['--out', out, '--profile', 'smoke', '--candidate-dir', candidate, '--baseline-dir', baseline]), 4);
  delete process.env.SURCH_STRAY;
  const summary = JSON.parse(readFileSync(join(out, 'summary.json'), 'utf8'));
  assert.deepEqual(summary.cells.filter((c: CellResult) => !c.valid), []);
  assert.deepEqual(summary.problems, []);
  assert.equal(summary.acceptance, false);
  assert.equal(await main(['--evaluate', out]), 4);
  // A file of the run goes missing, another is cut short.
  rmSync(join(out, 'raw/rss-29m/cell.json'));
  writeFileSync(join(out, 'raw/g5-candidate/cell.json'), '{"id":"g5-');
  assert.deepEqual(reevaluate(out).cells.filter((c) => !c.valid).map((c) => c.id), ['g5-candidate', 'rss-29m']);
  assert.equal(await main(['--evaluate', out]), 3);
  // The directory of another run is not written over.
  assert.equal(await main(['--out', out, '--profile', 'smoke', '--candidate-dir', candidate, '--baseline-dir', baseline]), 2);
});

test('a run that may not start is INVALID and runs no cell', async () => {
  const out = join(root, 'same');
  assert.equal(await main(['--out', out, '--profile', 'smoke', '--candidate-dir', candidate, '--baseline-dir', candidate]), 3);
  const summary = JSON.parse(readFileSync(join(out, 'summary.json'), 'utf8'));
  assert.equal(summary.verdict, 'INVALID');
  assert.ok(summary.cells.every((c: CellResult) => !c.valid));
});

test('usage errors do not look like a result', async () => {
  for (const argv of [[], ['--out', join(root, 'x'), '--profile', 'fast'], ['--out', join(root, 'x'), '--candidate-dir', candidate], ['--nope']]) assert.equal(await main(argv), 2);
});

test('each fault of the engine makes its cell INVALID', async () => {
  const { binaries } = readBinaries({ candidate, baseline });
  const server = smoke.cells.find((c) => c.id === 'rss-candidate') as ServerCell;
  const bench = smoke.cells.find((c) => c.id === 'g3-candidate') as BenchCell;
  const run = async (fault: string, cell: Cell) => {
    process.env.FAKE_FAULT = fault;
    const dir = join(root, `fault-${fault}`);
    try {
      return await runCell(cell, smoke, binaries, dir, join(dir, 'work'));
    } finally {
      delete process.env.FAKE_FAULT;
    }
  };
  assert.match((await run('hang', { ...server, timeoutS: 2 })).reasons.join(), /stopped after 2 s/);
  assert.equal((await run('die', server)).valid, false);
  assert.match((await run('bench-panic', bench)).reasons.join(), /exit code 101.*panicked/);
  // These carry on to the end of the cell: the gate is what refuses them.
  for (const [fault, reason] of [['empty', /empty page/], ['refuse', /failed or timed out/], ['drop', /count \d+ is not/]] as const) {
    const cell = await run(fault, server);
    assert.equal(cell.valid, true, cell.reasons.join());
    const summary = evaluate(smoke, [{ ...cell, id: 'rss-29m' }], {}, [], '- [ ] Peak RSS ≤ 7.5 GiB');
    const gate = summary.gates.find((g) => g.id === 'peak-rss-29m')!;
    assert.equal(gate.verdict, 'INVALID', fault);
    assert.match(gate.observed, reason);
    assert.equal(exitCode(summary), 3);
  }
});
