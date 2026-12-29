// deces-backend-load-test.mjs — light black-box tests for
// scripts/bench/deces-backend-load.ts (B1 fail-closed gate).
//
// Spawns the loader against a local stub HTTP server (no container, no
// engine build) and asserts: offered/completed accounting, timeout
// classification (counted, not dropped or hanging), warm-up errors
// invalidating the run, nonempty-page reporting separated from offered
// rows, all-empty link pages invalidating the run, scroll-clear
// failures, chunk-of-50 validation, and argument validation.
//
// Usage: node scripts/bench/tests/deces-backend-load-test.mjs
import { spawn, spawnSync } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtempSync, readFileSync, rmSync, writeFileSync, existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const loader = join(here, '..', 'deces-backend-load.ts');
const tmp = mkdtempSync(join(here, '.tmp-load-'));

let failures = 0;
function check(label, condition, detail = '') {
  if (condition) {
    process.stdout.write(`ok   ${label}\n`);
  } else {
    failures += 1;
    process.stdout.write(`FAIL ${label} ${detail}\n`);
  }
}

let mode = 'ok';
// URLs observed by the stub, per family (T2 wiring assertions below).
const seen = { msearch: [], search: [] };
const server = createServer((req, res) => {
  const chunks = [];
  req.on('data', (c) => chunks.push(c));
  req.on('end', () => {
    const body = Buffer.concat(chunks).toString('utf8');
    const send = (status, obj) => {
      res.writeHead(status, { 'content-type': 'application/json' });
      res.end(JSON.stringify(obj));
    };
    if (req.method === 'DELETE' && req.url.startsWith('/_search/scroll')) {
      if (mode === 'scrollfail') return send(500, { error: 'cannot clear' });
      return send(200, { succeeded: true });
    }
    if (req.url.includes('/_msearch')) {
      seen.msearch.push(req.url);
      const headers = body.split('\n').filter((l) => l.includes('"index"')).length;
      const hits = mode === 'linkempty' ? [] : [{ _id: 'd1' }];
      return send(200, { responses: Array.from({ length: headers }, () => ({ hits: { hits } })) });
    }
    if (req.url.includes('/_search')) {
      seen.search.push(req.url);
      if (mode === 'http500') return send(500, { error: 'boom' });
      if (mode === 'delay') {
        const t = setTimeout(() => send(200, searchBody()), 3000);
        t.unref();
        return;
      }
      return send(200, searchBody());
    }
    return send(404, { error: 'not found' });
  });
});
function searchBody() {
  const body = { hits: { hits: [{ _id: 'd1' }] } };
  if (mode === 'scrollfail') body._scroll_id = 'scroll-1';
  return body;
}

function chunk50() {
  const lines = [];
  for (let i = 0; i < 50; i += 1) {
    lines.push({ index: 'deces' });
    lines.push({ query: { match_all: {} } });
  }
  return lines;
}
function corpus(linkEntries) {
  return {
    requests: [
      ...[0, 1, 2].map((i) => ({
        name: `q_name#${i}`,
        request: { method: 'POST', path: '/deces/_search', body: { query: { match_all: {} } } },
      })),
      ...linkEntries.map((lines, i) => ({
        name: `bulk_link_chunk_50#${i}`,
        request: { method: 'POST', path: '/_msearch', body_ndjson: lines },
      })),
    ],
    generator: { script: 'test', sets: 1, seed: 42 },
  };
}

function corpusCustom(linkSpecs) {
  return {
    requests: [
      ...[0, 1, 2].map((i) => ({
        name: `q_name#${i}`,
        request: { method: 'POST', path: '/deces/_search', body: { query: { match_all: {} } } },
      })),
      ...linkSpecs.map((spec, i) => ({
        name: `bulk_link_chunk_50#${i}`,
        request: { method: 'POST', path: spec.path, body_ndjson: spec.lines },
      })),
    ],
    generator: { script: 'test', sets: 1, seed: 42 },
  };
}

const goodCorpus = join(tmp, 'load.json');
writeFileSync(goodCorpus, JSON.stringify(corpus([chunk50(), chunk50()])));
const badCorpus = join(tmp, 'load-bad.json');
writeFileSync(badCorpus, JSON.stringify(corpus([chunk50().slice(0, 98)])));

// Runner resolution: prefer tsx (production path), then node type
// stripping, then a tsc transpile into the temp dir (this workstation's
// node has no TypeScript support compiled in).
function resolveLoaderCommand() {
  if (spawnSync('tsx', ['--version'], { encoding: 'utf8' }).status === 0) {
    return ['tsx', [loader]];
  }
  const probe = spawnSync(process.execPath, ['--experimental-strip-types', loader], { encoding: 'utf8' });
  if (!(probe.stderr || '').includes('ERR_NO_TYPESCRIPT')) {
    return [process.execPath, ['--experimental-strip-types', loader]];
  }
  const buildDir = join(tmp, 'build');
  spawnSync('tsc', [loader, '--outDir', buildDir, '--module', 'es2022', '--target', 'es2022', '--skipLibCheck'], { encoding: 'utf8' });
  const built = join(buildDir, 'deces-backend-load.js');
  if (!existsSync(built)) throw new Error('no tsx, no node type-stripping, and tsc produced no JS');
  return [process.execPath, [built]];
}
let loaderCmd = null;

// Async spawn is essential: this process hosts the stub server, so a
// synchronous spawn would block the event loop and starve responses.
function runLoader(extra, corpusPath = goodCorpus) {
  const outPath = join(tmp, `report-${Math.random().toString(36).slice(2)}.json`);
  const started = Date.now();
  return new Promise((resolve) => {
    const child = spawn(loaderCmd[0], [...loaderCmd[1], '--url', baseUrl, '--replay', corpusPath, '--out', outPath, ...extra]);
    let stderr = '';
    const killer = setTimeout(() => child.kill('SIGTERM'), 20000);
    child.stderr.on('data', (c) => { stderr += c; });
    child.on('error', (e) => { clearTimeout(killer); resolve({ status: -1, stderr: String(e), report: null, elapsedMs: Date.now() - started }); });
    child.on('close', (status) => {
      clearTimeout(killer);
      let report = null;
      if (existsSync(outPath)) report = JSON.parse(readFileSync(outPath, 'utf8'));
      resolve({ status, stderr, report, elapsedMs: Date.now() - started });
    });
  });
}

let baseUrl = '';
try {
  loaderCmd = resolveLoaderCommand();
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  baseUrl = `http://127.0.0.1:${server.address().port}`;

  mode = 'ok';
  seen.msearch.length = 0;
  seen.search.length = 0;
  let r = await runLoader(['--concurrency', '2', '--link-concurrency', '1', '--timeout-ms', '5000']);
  check('valid run (link-concurrency 1) exits 0', r.status === 0, `status=${r.status} stderr=${r.stderr}`);
  check('valid run reports valid/pass', r.report?.valid === true && r.report?.verdict === 'pass');
  check('search offered==completed==3', r.report?.search.offered === 3 && r.report?.search.completed === 3);
  check('warmup search accounted (offered 3)', r.report?.warmup.search.offered === 3 && r.report?.warmup.search.completed === 3);
  check('link offered 2 chunks / rows 100', r.report?.link.offered === 2 && r.report?.link.rows === 100 && r.report?.link.completed_rows === 100);
  check('link nonempty pages 100/100 reported separately', r.report?.link.all.nonempty_pages === 100 && r.report?.link.all.pages === 100 && r.report?.link.all.empty_pages === 0);
  check('search nonempty pages 3/3', r.report?.search.all.nonempty_pages === 3 && r.report?.search.all.pages === 3);
  // T2: link_max_concurrent_searches journalized and actually sent (=1 here),
  // on warm-up and measured _msearch alike; _search untouched.
  const msearchParam = (u) => new URL(u, 'http://stub').searchParams.get('max_concurrent_searches');
  check('report link_max_concurrent_searches === 1', r.report?.link_max_concurrent_searches === 1, JSON.stringify(r.report?.link_max_concurrent_searches));
  check('every _msearch carried max_concurrent_searches=1', seen.msearch.length > 0 && seen.msearch.every((u) => msearchParam(u) === '1'), seen.msearch.join(','));
  check('no _search carried max_concurrent_searches', seen.search.length > 0 && seen.search.every((u) => msearchParam(u) === null), seen.search.join(','));

  seen.msearch.length = 0;
  r = await runLoader(['--concurrency', '2', '--link-concurrency', '3', '--timeout-ms', '5000']);
  check('valid run (link-concurrency 3) exits 0', r.status === 0 && r.report?.link_concurrency === 3, `status=${r.status}`);
  check('report link_max_concurrent_searches === 3', r.report?.link_max_concurrent_searches === 3, JSON.stringify(r.report?.link_max_concurrent_searches));
  check('every _msearch carried max_concurrent_searches=3', seen.msearch.length > 0 && seen.msearch.every((u) => msearchParam(u) === '3'), seen.msearch.join(','));

  // T2 review P1-2: a contradictory pre-existing value is overwritten, not
  // kept — with --link-concurrency 3 the stub must see exactly one key, =3,
  // and sibling parameters survive the set.
  const contraCorpus = join(tmp, 'load-contra.json');
  writeFileSync(contraCorpus, JSON.stringify(corpusCustom([
    { path: '/_msearch?max_concurrent_searches=7&foo=bar', lines: chunk50() },
  ])));
  seen.msearch.length = 0;
  seen.search.length = 0;
  r = await runLoader(['--concurrency', '2', '--link-concurrency', '3', '--timeout-ms', '5000'], contraCorpus);
  check('contradictory corpus run (C=3) exits 0', r.status === 0, `status=${r.status} stderr=${r.stderr}`);
  check('report announces 3 (not the corpus 7)', r.report?.link_max_concurrent_searches === 3, JSON.stringify(r.report?.link_max_concurrent_searches));
  const allParams = (u) => new URL(u, 'http://stub').searchParams;
  check('stub saw exactly one max_concurrent_searches=3, foo preserved',
    seen.msearch.length > 0 && seen.msearch.every((u) => {
      const p = allParams(u);
      return p.getAll('max_concurrent_searches').join(',') === '3' && p.get('foo') === 'bar';
    }), seen.msearch.join(','));

  // T2 review P1-1 (negatives): terminal-segment detection — `/_msearch`
  // appearing only inside a query value, or as a `/_msearch_extra` prefix,
  // must not gain the parameter.
  const negativeCorpus = join(tmp, 'load-negative.json');
  writeFileSync(negativeCorpus, JSON.stringify(corpusCustom([
    { path: '/_msearch_extra', lines: chunk50() },
    { path: '/_search?x=/_msearch', lines: chunk50() },
  ])));
  seen.msearch.length = 0;
  seen.search.length = 0;
  r = await runLoader(['--concurrency', '2', '--link-concurrency', '2', '--timeout-ms', '5000'], negativeCorpus);
  check('negative corpus run exits 0', r.status === 0, `status=${r.status} stderr=${r.stderr}`);
  check('no parameter added to /_msearch_extra nor /_search?x=/_msearch',
    seen.msearch.length > 0 && seen.search.length > 0
      && [...seen.msearch, ...seen.search].every((u) => msearchParam(u) === null), seen.msearch.join(','));

  // T2 review P1-1 (fragment): the parameter goes into the query BEFORE any
  // #fragment — the fragment itself never reaches the server, so the stub
  // receiving the parameter in its query proves the insertion point.
  const fragmentCorpus = join(tmp, 'load-fragment.json');
  writeFileSync(fragmentCorpus, JSON.stringify(corpusCustom([
    { path: '/_msearch#frag', lines: chunk50() },
  ])));
  seen.msearch.length = 0;
  r = await runLoader(['--concurrency', '2', '--link-concurrency', '1', '--timeout-ms', '5000'], fragmentCorpus);
  check('fragment corpus run (C=1) exits 0', r.status === 0, `status=${r.status} stderr=${r.stderr}`);
  check('stub received max_concurrent_searches=1 in query (before #frag)',
    seen.msearch.length > 0 && seen.msearch.every((u) => msearchParam(u) === '1'), seen.msearch.join(','));

  mode = 'http500';
  r = await runLoader(['--concurrency', '2', '--link-concurrency', '1', '--timeout-ms', '5000']);
  check('HTTP 500 exits 1', r.status === 1, `status=${r.status}`);
  check('HTTP 500: valid=false verdict=fail', r.report?.valid === false && r.report?.verdict === 'fail');
  check('HTTP 500: measured errors=3 offered==completed==3', r.report?.search.all.errors === 3 && r.report?.search.offered === 3 && r.report?.search.completed === 3);
  check('HTTP 500: warmup errors counted too', r.report?.warmup.search.errors === 3);

  mode = 'delay';
  r = await runLoader(['--concurrency', '2', '--link-concurrency', '1', '--timeout-ms', '200']);
  check('timeout exits 1 promptly (not hung, not censored)', r.status === 1 && r.elapsedMs < 8000, `status=${r.status} elapsed=${r.elapsedMs}`);
  check('timeouts counted (measured search=3)', r.report?.search.all.timeouts === 3, JSON.stringify(r.report?.search.all));
  check('timeout run keeps offered==completed==3', r.report?.search.offered === 3 && r.report?.search.completed === 3);

  mode = 'linkempty';
  r = await runLoader(['--timeout-ms', '5000']);
  check('all-empty link pages exit 1', r.status === 1 && r.report?.valid === false, `status=${r.status}`);
  check('all-empty link: nonempty 0/100 reported', r.report?.link.all.nonempty_pages === 0 && r.report?.link.all.pages === 100 && r.report?.link.all.empty_pages === 100);

  mode = 'scrollfail';
  r = await runLoader(['--timeout-ms', '5000']);
  check('scroll-clear failure exits 1', r.status === 1 && r.report?.valid === false, `status=${r.status}`);
  check('scroll_clear_errors counted (measured search=3)', r.report?.search.all.scroll_clear_errors === 3, JSON.stringify(r.report?.search.all));

  mode = 'ok';
  r = await runLoader(['--timeout-ms', '5000'], badCorpus);
  check('chunk of 49 rows rejected with exit 2 and no report', r.status === 2 && r.report === null && r.stderr.includes('exactly 50 rows'), `status=${r.status} stderr=${r.stderr}`);

  r = await runLoader(['--concurrency', '0']);
  check('--concurrency 0 rejected exit 2', r.status === 2 && r.stderr.includes('--concurrency must be a positive integer'), `status=${r.status} stderr=${r.stderr}`);
  r = await runLoader(['--rounds', 'abc']);
  check('--rounds abc rejected exit 2', r.status === 2 && r.stderr.includes('--rounds must be a positive integer'), `status=${r.status} stderr=${r.stderr}`);
} finally {
  server.close();
  rmSync(tmp, { recursive: true, force: true });
}

process.stdout.write(failures === 0 ? 'deces-backend-load-test: PASS\n' : `deces-backend-load-test: ${failures} FAILURES\n`);
process.exit(failures === 0 ? 0 : 1);
