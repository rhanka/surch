// Tests of the harness on a simulated machine: docker, HTTP, the clock and the
// series are all faked. Nothing is started and nothing leaves the process.
// Run: node --test scripts/bench/proto-final/*.test.mjs
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { after, test } from 'node:test';
import { ES_DIGEST, FROZEN, SURCH_COMMIT } from './gates.mjs';
import { CONTAINER, ENGINES, IMAGE, PORT, SERIES } from './plan.mjs';
import { main } from './proto-final.mjs';
import * as fixtures from './fixtures.mjs';

const root = mkdtempSync(join(tmpdir(), 'proto-final-test-'));
after(() => rmSync(root, { recursive: true, force: true }));
const iso = (ms) => new Date(ms).toISOString();
const ndjson = (rows) => rows.map((row) => `${JSON.stringify(row)}\n`).join('');
const SECRET = 'the-secret-of-the-repository';

/** main() with its output kept, instead of printed among the results of the tests. */
async function call(argv, host) {
  const text = { stdout: '', stderr: '' };
  const kept = {};
  for (const name of ['stdout', 'stderr']) {
    kept[name] = process[name].write;
    process[name].write = (chunk, ...rest) => { if (typeof chunk !== 'string') return kept[name].call(process[name], chunk, ...rest); text[name] += chunk; return true; };
  }
  try {
    return { code: await main(argv, host), ...text };
  } finally {
    for (const name of ['stdout', 'stderr']) process[name].write = kept[name];
  }
}

/** Batches of 50 requests that ask for no total, like the captured ones. */
const batches = (n, query = { track_total_hits: false }) => Array.from({ length: n }, () => ({ items: 50, body: `{}\n${JSON.stringify(query)}\n`.repeat(50) }));

/** The private inputs of a run, made up. */
function inputs(name) {
  const dir = join(root, name);
  mkdirSync(join(dir, 'pack'), { recursive: true });
  mkdirSync(join(dir, 'private'));
  const put = (file, text) => { writeFileSync(join(dir, file), text, { mode: 0o600 }); return join(dir, file); };
  put('pack/meta.json', JSON.stringify({ slices: { S1: { startMs: 0, endMs: 300_000 } } }));
  put('pack/bulk.ndjson', ndjson(batches(200)));
  put('pack/interactive.ndjson', ndjson([{ endpoint: '/deces/_search' }, { endpoint: '/deces/_search?scroll=1m' }]));
  const files = {
    bodies: put('bodies.jsonl', ndjson(fixtures.bodies())), extra: put('extra.jsonl', '{}\n'), salt: put('salt', 'ab'.repeat(32)),
    'es-repository': put('es.json', JSON.stringify({ type: 's3', settings: { secret: SECRET } })), 'surch-repository': put('surch.json', JSON.stringify({ secret: SECRET })),
  };
  const options = {
    out: join(dir, 'out'), series: '/series', pack: join(dir, 'pack'), ...files, 'es-snapshot': 'es-1', 'surch-snapshot': 'surch-1',
    'created-at': iso(fixtures.T0), 'expires-at': iso(fixtures.T0 + 4_500_000), 'private-dir': join(dir, 'private'),
  };
  return { dir, out: options.out, options, argv: (more = {}) => ['--run', ...Object.entries({ ...options, ...more }).filter(([, v]) => v !== undefined).flatMap(([k, v]) => [`--${k}`, v])] };
}

/** A machine where everything works, and where Surch is twice as good. "fake" changes one part of it. */
function machine(fake = {}) {
  let now = fixtures.T0 + 50_000;
  const calls = [];
  const alive = new Set();
  const volumes = new Set();
  const engineOf = (text) => ENGINES.find((e) => text.includes(CONTAINER[e]) || text.includes(IMAGE[e]) || text.includes(`:${PORT[e]}`));
  const ok = (value = '') => ({ code: 0, timedOut: false, stdout: typeof value === 'string' ? value : JSON.stringify(value), stderr: '' });
  const failure = { code: 1, timedOut: false, stdout: '', stderr: 'no such object' };

  const docker = (args) => {
    const line = args.join(' ');
    const engine = engineOf(line);
    if (args[0] === 'image') {
      return ok([{ Id: `sha256:${engine}`, RepoDigests: [`x@${engine === 'es' ? ES_DIGEST : FROZEN.surchDigest}`], Config: { Labels: { 'org.opencontainers.image.revision': SURCH_COMMIT } } }]);
    }
    if (args[0] === 'container') {
      return alive.has(engine) ? ok([{ Id: engine, Image: `sha256:${engine}`, RestartCount: 0, State: { OOMKilled: false, Running: true } }]) : failure;
    }
    if (args[0] === 'volume') { volumes[args[1] === 'create' ? 'add' : 'delete'](args[2]); return ok(); }
    if (args[0] === 'rm') { alive.delete(engine); return ok(); }
    if (args.includes('du')) return ok(`${fixtures.disk(/proto-final-(es|surch)/.exec(line)[1])}\t/data\n`);
    if (args.includes('-d')) alive.add(engine);
    return ok();
  };

  const series = (file, args) => {
    const engine = engineOf(args.join(' '));
    const flag = (name) => args[args.indexOf(name) + 1];
    if (file === 'replay-run.mjs') {
      host.replayed = readFileSync(join(flag('--pack'), 'interactive.ndjson'), 'utf8');
      const traffic = flag('--workloads') === 'S1';
      now += traffic ? 300_000 : 100_000;
      writeFileSync(flag('--out'), ndjson(traffic ? fixtures.trafficRows(engine) : fixtures.lotRows(engine)));
    } else if (file === 'g-cpu.mjs') {
      now += 60_000;
      writeFileSync(args[2], ndjson(fixtures.typesRows(engine)));
      writeFileSync(args[3], JSON.stringify(fixtures.typesMeta()));
    } else if (file === 'h-legs.mjs' && args[0] === 'measure') {
      now += 200_000;
      writeFileSync(join(args[3], `h-throughput-${engine}.json`), JSON.stringify(fixtures.throughput(engine)));
      writeFileSync(join(args[3], `h-p1-${engine}.json`), JSON.stringify(fixtures.legs()));
      // As for real: a leg this protocol does not judge was cut.
      return { ...ok(), code: 1 };
    } else if (file === 'i-parity.mjs' && args[0] === 'measure') now += 30_000;
    else if (file === 'i-parity.mjs') writeFileSync(args.at(-1), JSON.stringify(fixtures.parityReport(fake.count ?? FROZEN.expectCount)));
    return ok();
  };

  const host = {
    calls, alive, volumes, interrupted: undefined, uid: () => 0, now: () => now, log: () => {}, sleep: async (ms) => { now += ms; },
    sha256: (path) => SERIES[basename(path)], dropCaches: () => calls.push('drop caches'),
    interrupt: (reason) => { host.interrupted = reason; },
    async exec(command, args) {
      const file = command === process.execPath ? basename(args[0]) : command;
      calls.push([file, ...(file === command ? args : args.slice(1))].join(' '));
      now += 1_000;
      const instead = fake.exec?.(file, args, host);
      if (instead) return { ...failure, ...instead };
      return command === 'docker' ? docker(args) : command === process.execPath ? series(file, args.slice(1)) : ok();
    },
    async http(method, url, body) {
      const engine = engineOf(url);
      const { pathname } = new URL(url);
      calls.push(`${method} ${engine} ${pathname}`);
      now += pathname.endsWith('_restore') ? 200_000 : 10;
      const instead = fake.http?.(engine, method, pathname, body);
      if (instead) return instead;
      const json = pathname === '/' ? { version: { number: '8.6.1' } }
        : pathname === '/_nodes/jvm' ? { nodes: { a: { jvm: { mem: { heap_max_in_bytes: FROZEN.esHeapBytes } } } } }
          : pathname.endsWith('_count') ? { count: fake.count ?? FROZEN.expectCount }
            : pathname.endsWith('_restore') ? { snapshot: { shards: { failed: 0 } } }
              : pathname.endsWith('_settings') ? { deces: { settings: { 'index.queries.cache.enabled': 'false', 'index.requests.cache.enable': 'false' }, defaults: {} } }
                : { status: 'yellow' };
      return { status: 200, json };
    },
    cgroup: (id) => ({
      dir: `/cgroup/${id}`,
      read: (file) => ({
        'cpu.max': '350000 100000', 'memory.max': String(FROZEN.memoryBytes), 'memory.swap.max': '0', 'memory.peak': '9000000000',
        'memory.stat': `anon ${fixtures.anon(id)}\nfile 5`, 'memory.events': 'oom 0\noom_kill 0',
      })[file],
    }),
    emptyPage: async () => fixtures.EMPTY_PAGE,
    caches: async () => ({ cacheSnapshot: async () => ({}), cacheReady: () => fake.cacheReady ?? true, cacheEvidence: () => ({ valid: fake.cacheValid ?? true }) }),
    sampler(_, dir) {
      const from = now;
      return {
        async stop() {
          const rows = [];
          for (let t = from; t <= now; t += 2_000) rows.push(fixtures.samplerRow.host(t), ...ENGINES.map((e) => fixtures.samplerRow.container(t, CONTAINER[e], fixtures.anon(e))));
          writeFileSync(join(dir, 'sampler.ndjson'), ndjson(rows));
        },
      };
    },
  };
  return host;
}

const read = (path) => JSON.parse(readFileSync(path, 'utf8'));
const verdicts = (out) => Object.fromEntries(read(join(out, 'summary.json')).gates.map((g) => [g.id, g.verdict]));
const seriesRun = (host) => host.calls.filter((c) => /^(replay-run|g-cpu|h-legs|i-parity)\.mjs/.test(c) && !/^h-legs\.mjs (check|key)/.test(c));
/** Whatever happened, the machine is left without a container, a volume or a private file of the run. */
const clean = (host, given) => {
  assert.deepEqual([[...host.alive], [...host.volumes], readdirSync(join(given.dir, 'private'))], [[], [], []]);
};

test('the dry run prints the plan and the gates, and touches nothing', async () => {
  const none = new Proxy({}, { get(_, name) { throw new Error(`the dry run used host.${String(name)}`); } });
  const { code, stdout } = await call(['--dry-run'], none);
  assert.equal(code, 0);
  for (const text of ['29357141', FROZEN.surchDigest, '8.6.1', 'Nothing is started', 'du -sb', 'R1b', 'S1', 'c1-indexing', 'c7-traffic']) assert.ok(stdout.includes(text), text);
  const former = await call(['--dry-run', '--expect-count', '28917511'], none);
  assert.equal(former.code, 3);
  assert.match(former.stdout, /DEVIATES from 29357141: INVALID/);
});

test('a missing or contradictory argument is a usage error', async () => {
  const given = inputs('usage');
  for (const argv of [[], ['--run'], ['--run', '--dry-run'], ['--unknown'], given.argv({ salt: undefined }), given.argv({ 'expires-at': undefined }), [...given.argv(), '--rehearsal'], ['--evaluate', given.dir]]) {
    const host = machine();
    assert.equal((await call(argv, host)).code, 2, argv.join(' '));
    assert.deepEqual(host.calls, []);
  }
  mkdirSync(given.out);
  writeFileSync(join(given.out, 'old.json'), '{}');
  assert.equal((await call(given.argv(), machine())).code, 2);
  assert.deepEqual(readdirSync(given.out), ['old.json']);
});

test('a whole run: INVALID until the machine is deleted, then judged', async () => {
  const given = inputs('whole');
  const host = machine();
  const first = await call(given.argv(), host);
  assert.equal(first.code, 3);
  const run = read(join(given.out, 'run.json'));
  assert.deepEqual(run.problems, []);
  assert.deepEqual(run.steps.map((s) => `${s.engine} ${s.id}`), ENGINES.flatMap((e) => ['start', 'restore', 'lot', 'types', 'search', 'parity', 'traffic', 'stop'].map((id) => `${e} ${id}`)));
  assert.match(read(join(given.out, 'summary.json')).gates.find((g) => g.id === 'c6-disk').observed, /incomplete chronology \(uploaded_at, server_deleted_at, volume_deleted_at, ip_deleted_at\)/);

  // The disk is read after the restore and before the first series, on both engines.
  for (const engine of ENGINES) {
    const at = (pattern) => host.calls.findIndex((c) => pattern.test(c));
    const order = [new RegExp(`^POST ${engine} .*_restore`), new RegExp(`proto-final-${engine}-.* du `), new RegExp(`^replay-run.mjs .*--engine ${engine} `), new RegExp(`^docker rm -f ${CONTAINER[engine]}`)].map(at);
    assert.ok(order.every((n, i) => n > (order[i - 1] ?? -1)), order.join());
  }
  // The life of each engine is dated around its container: created after the caches are dropped, removed in the step "stop".
  for (const engine of ENGINES) {
    const { engine_started_at: from, engine_stopped_at: to } = read(join(given.out, 'raw', engine, 'engine.json'));
    const [start, stop] = ['start', 'stop'].map((id) => run.steps.find((s) => s.engine === engine && s.id === id));
    assert.ok(start.started_at < from && from < start.ended_at && stop.started_at < to && to <= stop.ended_at, engine);
    assert.equal(host.calls.filter((c) => c === `docker rm -f ${CONTAINER[engine]}`).length, 1);
  }
  // One engine at a time.
  assert.ok(host.calls.findIndex((c) => c.startsWith('docker rm -f proto-es')) < host.calls.findIndex((c) => c.startsWith('docker run -d --name proto-surch')));
  assert.equal(host.calls.filter((c) => c === 'drop caches').length, 2);
  assert.equal(host.replayed, ndjson([{ endpoint: '/deces/_search?request_cache=false' }, { endpoint: '/deces/_search?scroll=1m' }]));
  clean(host, given);

  // Nothing private in an argument, or in what will be uploaded.
  assert.ok(!host.calls.join('\n').includes(SECRET));
  for (const file of readdirSync(given.out, { recursive: true }).map((f) => join(given.out, f)).filter((f) => statSync(f).isFile())) assert.ok(!readFileSync(file, 'utf8').includes(SECRET), file);

  const stageA = join(given.dir, 'stage-a');
  mkdirSync(stageA);
  const a = fixtures.stageA();
  for (const [name, value] of [['indexing-surch.json', a.indexing], ['surch-image.json', a.image], ['snapshot.json', a.snapshot]]) writeFileSync(join(stageA, name), JSON.stringify(value));
  writeFileSync(join(stageA, 'sampler.ndjson'), ndjson(a.sampler));
  const chronology = join(given.dir, 'chronology.json');
  writeFileSync(chronology, JSON.stringify({ stage_a: fixtures.goodEvidence().chronology.stage_a, stage_b: fixtures.closing(Date.parse(run.timeline.measure_ended_at)) }));
  const last = await call(['--evaluate', given.out, '--chronology', chronology, '--stage-a', stageA], undefined);
  assert.equal(last.code, 0, last.stdout);
  assert.ok(Object.values(verdicts(given.out)).every((v) => v === 'MET'));
  assert.match(readFileSync(join(given.out, 'summary.md'), 'utf8'), /MET/);
  // The dates and the evidence of stage A are given once.
  for (const more of [['--chronology', chronology], ['--stage-a', stageA]]) assert.equal((await call(['--evaluate', given.out, ...more])).code, 2);
  // Reading again changes nothing.
  assert.equal((await call(['--evaluate', given.out])).code, 0);
});

test('a miss of stage A does not settle a run whose machine is not deleted', async () => {
  const given = inputs('unclosed');
  await call(given.argv(), machine());
  const stageA = join(given.dir, 'stage-a');
  mkdirSync(stageA);
  const a = fixtures.stageA();
  for (const [name, value] of [['indexing-surch.json', { ...a.indexing, wall_s: 400 }], ['surch-image.json', a.image], ['snapshot.json', a.snapshot]]) writeFileSync(join(stageA, name), JSON.stringify(value));
  writeFileSync(join(stageA, 'sampler.ndjson'), ndjson(a.sampler));
  const chronology = join(given.dir, 'chronology.json');
  writeFileSync(chronology, JSON.stringify({ stage_a: fixtures.goodEvidence().chronology.stage_a }));
  const { code, stdout } = await call(['--evaluate', given.out, '--chronology', chronology, '--stage-a', stageA]);
  assert.equal(code, 3, stdout);
  assert.match(stdout, /^NOT_MET +c1-indexing/m);
  assert.match(stdout, /^UNCLOSED +stage B: incomplete chronology/m);
  assert.match(stdout, /^INVALID \(protocol\)/m);
  assert.equal(read(join(given.out, 'summary.json')).verdict, 'INVALID');
});

test('a wrong count stops the run before any measure', async () => {
  const given = inputs('count');
  const host = machine({ count: 28_917_511 });
  assert.equal((await call(given.argv(), host)).code, 3);
  assert.deepEqual(seriesRun(host), []);
  assert.match(read(join(given.out, 'run.json')).problems[0], /28917511 documents restored, expected exactly 29357141/);
  assert.ok(Object.entries(verdicts(given.out)).every(([id, v]) => v === (/^c1-|^c5-indexing/.test(id) ? 'NOT_COVERED' : 'INVALID')));
  clean(host, given);
});

test('a deviation or a bad input starts no engine', async () => {
  const cases = {
    count: [{ 'expect-count': '28917511' }, /expectCount/], digest: [{ 'surch-digest': 'sha256:0' }, /surchDigest/], cpus: [{ cpus: '4' }, /cpus/],
    late: [{ 'expires-at': iso(fixtures.T0 + 4_501_000) }, /expire within 4500 s/], over: [{ 'expires-at': iso(fixtures.T0 + 10_000) }, /not between/],
  };
  for (const [name, [more, pattern]] of Object.entries(cases)) {
    const given = inputs(`deviation-${name}`);
    const host = machine();
    assert.equal((await call(given.argv(more), host)).code, 3, name);
    assert.match(read(join(given.out, 'run.json')).problems.join(), pattern);
    assert.ok(!host.calls.some((c) => c.startsWith('docker run') || c.startsWith('docker rm')), name);
  }
  const files = {
    salt: ['salt', 'short', /64 lowercase hex/], bodies: ['bodies.jsonl', ndjson(fixtures.bodies().slice(1)), /frozen mix/],
    pack: ['pack/bulk.ndjson', ndjson(batches(1)), /1 batches/], totals: ['pack/bulk.ndjson', ndjson([...batches(199), ...batches(1, {})]), /do not all ask/], env: ['env', 'AWS_REGION=x\nSURCH_MERGE_FANIN=2\n', /SURCH_MERGE_FANIN/],
  };
  for (const [name, [file, text, pattern]] of Object.entries(files)) {
    const given = inputs(`input-${name}`);
    writeFileSync(join(given.dir, file), text, { mode: 0o600 });
    const host = machine();
    assert.equal((await call(given.argv(name === 'env' ? { 'surch-env-file': join(given.dir, file) } : {}), host)).code, 3, name);
    assert.match(read(join(given.out, 'run.json')).problems.join(), pattern);
    assert.ok(!host.calls.some((c) => c.startsWith('docker run')), name);
  }
});

test('a container of the same name is not touched', async () => {
  const given = inputs('existing');
  const host = machine();
  host.alive.add('es');
  assert.equal((await call(given.argv(), host)).code, 3);
  assert.deepEqual([...host.alive], ['es']);
  assert.match(read(join(given.out, 'run.json')).problems.join(), /already exists/);
});

test('a refused repository does not print its settings', async () => {
  const given = inputs('repository');
  const host = machine({ http: (_, method) => (method === 'PUT' ? { status: 400, json: { error: SECRET } } : null) });
  const { code, stdout, stderr } = await call(given.argv(), host);
  assert.equal(code, 3);
  assert.ok(!(stdout + stderr + readFileSync(join(given.out, 'run.json'), 'utf8')).includes(SECRET));
  assert.match(read(join(given.out, 'run.json')).problems.join(), /repository was refused \(400\)/);
  clean(host, given);
});

test('a series that fails is not run again, and voids its gates only', async () => {
  const given = inputs('failure');
  const host = machine({ exec: (file, args) => (file === 'g-cpu.mjs' && args.includes('surch') ? { code: 1 } : null) });
  assert.equal((await call(given.argv(), host)).code, 3);
  assert.equal(host.calls.filter((c) => c.startsWith('g-cpu.mjs')).length, 2);
  assert.deepEqual(read(join(given.out, 'run.json')).steps.find((s) => s.engine === 'surch' && s.id === 'types').reasons, ['exit code 1']);
  const chronology = join(given.dir, 'chronology.json');
  writeFileSync(chronology, JSON.stringify({ stage_b: fixtures.closing(host.now()) }));
  assert.equal((await call(['--evaluate', given.out, '--chronology', chronology])).code, 3);
  const found = verdicts(given.out);
  assert.deepEqual([found['c3-fuzzy'], found['c3-no-fuzzy'], found['c4-rows'], found['c6-disk']], ['INVALID', 'INVALID', 'MET', 'MET']);
});

test('an engine that cannot be stopped has no stop date, and the run is INVALID', async () => {
  const given = inputs('unstopped');
  let refused = false;
  const host = machine({ exec: (file, args) => (file === 'docker' && args[0] === 'rm' && !refused ? (refused = true, { code: 1 }) : null) });
  assert.equal((await call(given.argv(), host)).code, 3);
  assert.match(read(join(given.out, 'run.json')).problems.join(), /docker rm failed/);
  assert.equal(read(join(given.out, 'raw/es/engine.json')).engine_stopped_at, undefined);
  assert.ok(!host.calls.some((c) => c.startsWith('docker run -d --name proto-surch')));
  clean(host, given);
});

test('an active result cache stops the lot before it starts', async () => {
  const given = inputs('cache');
  const host = machine({ cacheReady: false });
  assert.equal((await call(given.argv(), host)).code, 3);
  assert.ok(!host.calls.some((c) => c.startsWith('replay-run.mjs')));
});

test('an interruption and the hard bound leave an INVALID summary and a clean machine', async () => {
  const stops = {
    interrupted: [(file, args, host) => { if (file === 'g-cpu.mjs') host.interrupt('interrupted by SIGTERM'); }, /interrupted by SIGTERM/],
    bound: [(file, args, host) => { if (file === 'g-cpu.mjs') host.sleep(4_500_000); }, /hard bound reached before es search/],
  };
  for (const [name, [exec, pattern]] of Object.entries(stops)) {
    const given = inputs(name);
    const host = machine({ exec });
    assert.equal((await call(given.argv(), host)).code, 3);
    assert.match(read(join(given.out, 'run.json')).problems.join(), pattern);
    assert.ok(!host.calls.some((c) => c.startsWith('docker run -d --name proto-surch')));
    assert.equal(verdicts(given.out)['c4-rows'], 'INVALID');
    clean(host, given);
  }
});

test('a crash of the harness itself leaves an INVALID summary', async () => {
  const given = inputs('crash');
  let seen;
  const host = machine({ exec: () => { seen ??= [existsSync(join(given.out, 'summary.json')), read(join(given.out, 'run.json')).problems]; } });
  await call(given.argv(), host);
  assert.deepEqual(seen, [true, ['the run did not end']]);
});

test('a rehearsal on a small index accepts nothing', async () => {
  const given = inputs('rehearsal');
  const host = machine({ count: 27_005 });
  host.uid = () => 1000;
  const argv = [...given.argv({ 'created-at': undefined, 'expires-at': undefined, 'expect-count': '27005' }), '--rehearsal'];
  const { code, stdout } = await call(argv, host);
  assert.equal(code, 4, stdout);
  assert.ok(Object.values(verdicts(given.out)).every((v) => v === 'NOT_COVERED'));
  assert.ok(!host.calls.includes('drop caches'));
  assert.equal(dirname(given.out), given.dir);
});
