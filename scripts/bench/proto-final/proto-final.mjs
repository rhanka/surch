#!/usr/bin/env node
// proto-final.mjs — the single final protocol, Surch against Elasticsearch, on
// the dataprep index restored from its snapshots. It calls the series of
// matchID on one engine, then on the other, on the same machine, and gives one
// verdict per target. The frozen values and the targets are in gates.mjs, the
// order and the arguments in plan.mjs, the rules of validity in evidence.mjs.
//
//   node scripts/bench/proto-final/proto-final.mjs --dry-run
//   node scripts/bench/proto-final/proto-final.mjs --run --out DIR ... (see README)
//   node scripts/bench/proto-final/proto-final.mjs --evaluate DIR [--chronology FILE] [--stage-a DIR]
//
// It rents nothing, uploads nothing and deletes no machine. Until the upload and
// the deletion are dated (--chronology), for stage B and for stage A once it is
// supplied, the verdict of the run is INVALID (exit 3), and so is every gate of
// the stage that lacks a date. A dated stage keeps its verdicts in the detail.
//
// Exit codes: 0 twice as good everywhere; 1 a target is missed by a valid
// measure; 2 usage; 3 a proof is missing or a criterion was not measured;
// 4 a rehearsal where all was measured (it accepts nothing).
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { closeSync, constants, copyFileSync, existsSync, mkdirSync, mkdtempSync, openSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { FROZEN, LIMITS, LOT, TYPES, deviations, evaluate, exitCode, renderMarkdown } from './gates.mjs';
import { engineProblems, loadEvidence, readings, typeOfFamily } from './evidence.mjs';
import { CONTAINER, ENGINES, IMAGE, INDEX, PORT, SERIES, STEPS, SURCH_USER, TOP_K, dockerRun, paritySummaryArgs, renderPlan, restoreBody, seriesArgs, step, uncached } from './plan.mjs';

const message = (error) => (error instanceof Error ? error.message : String(error));
const writeJson = (path, value) => writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);
const iso = (ms) => new Date(ms).toISOString();

// ---------------------------------------------------------------------------
// The machine. The tests put a simulated one in its place.

export function realHost() {
  const running = new Set();
  const host = {
    interrupted: undefined,
    now: () => Date.now(),
    sleep: (ms) => delay(ms),
    uid: () => process.getuid?.(),
    log: (line) => process.stderr.write(`[${new Date().toISOString()}] ${line}\n`),
    /** Runs a command to its end. With a log file its output goes there, else stdout is returned. */
    exec(command, args, { timeoutS = 60, logFile } = {}) {
      return new Promise((done) => {
        const fd = logFile ? openSync(logFile, 'a') : undefined;
        const child = spawn(command, args, { stdio: ['ignore', fd ?? 'pipe', fd ?? 'pipe'] });
        if (fd !== undefined) closeSync(fd);
        running.add(child);
        let stdout = '';
        let stderr = '';
        let timedOut = false;
        child.stdout?.on('data', (chunk) => { stdout += chunk; });
        child.stderr?.on('data', (chunk) => { stderr += chunk; });
        const timers = [setTimeout(() => { timedOut = true; child.kill('SIGTERM'); }, timeoutS * 1_000), setTimeout(() => child.kill('SIGKILL'), (timeoutS + 10) * 1_000)];
        const end = (code) => { timers.forEach(clearTimeout); running.delete(child); done({ code, timedOut, stdout, stderr }); };
        child.on('error', () => end(null));
        child.on('close', end);
      });
    },
    /** node:http and not fetch: fetch gives up after 300 s without headers, a restore takes longer. */
    http(method, url, body, timeoutS = 30) {
      return new Promise((done, failed) => {
        const req = request(url, { method, headers: body === undefined ? {} : { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) } }, (res) => {
          let text = '';
          res.setEncoding('utf8');
          res.on('data', (chunk) => { text += chunk; });
          res.on('error', failed);
          res.on('end', () => {
            clearTimeout(timer);
            let json = null;
            try { json = JSON.parse(text); } catch { /* the caller sees null */ }
            done({ status: res.statusCode, json });
          });
        });
        const timer = setTimeout(() => req.destroy(new Error(`no answer in ${timeoutS} s`)), timeoutS * 1_000);
        req.on('error', (error) => { clearTimeout(timer); failed(error); });
        req.end(body);
      });
    },
    sha256: (path) => createHash('sha256').update(readFileSync(path)).digest('hex'),
    dropCaches() {
      writeFileSync('/proc/sys/vm/drop_caches', '3');
    },
    cgroup(containerId) {
      const dir = [`/sys/fs/cgroup/system.slice/docker-${containerId}.scope`, `/sys/fs/cgroup/docker/${containerId}`].find((d) => existsSync(join(d, 'cpu.stat')));
      if (!dir) throw new Error('no cgroup v2 directory for the container');
      return { dir, read: (file) => readFileSync(join(dir, file), 'utf8').trim() };
    },
    /** cacheSnapshot, cacheReady and cacheEvidence of matchID. */
    caches: (series) => import(pathToFileURL(join(series, 'timed-search.mjs')).href),
    /** The fingerprint replay-run.mjs gives to a page without a hit, under the salt of the run. */
    emptyPage: async (series, salt) => (await import(pathToFileURL(join(series, 'replay-run.mjs')).href)).computeKeyedTopKHashes({ hits: [] }, TOP_K, salt).orderedHash,
    sampler(series, dir) {
      const child = spawn('bash', [join(series, 'sampler.sh'), '--out', dir, '--interval', '2', '--container-regex', `^(${Object.values(CONTAINER).join('|')})$`], { stdio: ['ignore', 'ignore', 'ignore'] });
      const ended = new Promise((done) => { child.on('exit', done); child.on('error', done); });
      return {
        async stop() {
          mkdirSync(join(dir, 'run'), { recursive: true });
          writeFileSync(join(dir, 'run/stop'), '');
          const timer = setTimeout(() => child.kill('SIGTERM'), 15_000);
          await ended;
          clearTimeout(timer);
        },
      };
    },
    interrupt(reason) {
      host.interrupted = reason;
      for (const child of running) child.kill('SIGTERM');
    },
  };
  return host;
}

// ---------------------------------------------------------------------------
// Before anything is started

const lines = (path) => readFileSync(path, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));

/** Why the inputs cannot give a valid run. All of them are read here, before a second of machine is spent. */
async function preflight(options, run, host) {
  const problems = [];
  const attempt = async (what, check) => {
    try {
      const reason = await check();
      if (reason) problems.push(`${what}: ${reason}`);
    } catch (error) {
      problems.push(`${what}: ${message(error)}`);
    }
  };
  const rehearsal = run.mode !== 'protocol';
  problems.push(...deviations(rehearsal ? { ...run.parameters, expectCount: FROZEN.expectCount } : run.parameters));
  for (const [file, sha] of Object.entries(SERIES)) {
    await attempt(`series ${file}`, () => {
      run.series[file] = host.sha256(join(options.series, file));
      return run.series[file] === sha ? null : 'not the pinned version';
    });
  }
  // Captured requests and credentials: nobody else on the machine reads them.
  for (const key of ['bodies', 'extra', 'salt', 'es-repository', 'surch-repository', 'surch-env-file']) {
    if (options[key]) await attempt(`--${key}`, () => ((statSync(options[key]).mode & 0o077) === 0 ? null : 'readable by others, chmod 600 needed'));
  }
  await attempt('--salt', () => (/^[0-9a-f]{64}$/.test(readFileSync(options.salt, 'utf8').trim()) ? null : 'not 64 lowercase hex digits'));
  await attempt('--bodies', () => {
    const count = Map.groupBy(lines(options.bodies), (row) => typeOfFamily(row.family) ?? 'other');
    const bad = ['no-fuzzy', 'fuzzy'].filter((type) => (count.get(type)?.length ?? 0) * 3 !== TYPES[type].samples);
    return bad.length === 0 ? null : `not the frozen mix of queries (${bad.join(', ')})`;
  });
  await attempt('--pack', () => {
    const { slices } = JSON.parse(readFileSync(join(options.pack, 'meta.json'), 'utf8'));
    if (slices?.S1?.endMs - slices?.S1?.startMs !== 300_000) return 'no slice S1 of 5 min';
    const batches = lines(join(options.pack, 'bulk.ndjson'));
    if (batches.length !== LOT.batches || batches.some((b) => b.items !== LOT.batchRows)) return `${batches.length} batches, not ${LOT.batches} of ${LOT.batchRows}`;
    // A missing total is accepted later only if no request asked for one.
    const rows = batches.flatMap((b) => b.body.split('\n').filter(Boolean).filter((_, i) => i % 2 === 1).map((line) => JSON.parse(line).track_total_hits !== false));
    if (rows.length !== LOT.rows || new Set(rows).size !== 1) return 'the rows do not all ask for a total, or all ask for none';
    run.lot.totals_requested = rows[0];
    return null;
  });
  if (options['surch-env-file']) {
    await attempt('--surch-env-file', () => {
      const names = readFileSync(options['surch-env-file'], 'utf8').split('\n').map((l) => l.trim()).filter((l) => l && !l.startsWith('#')).map((l) => l.split('=')[0]);
      const others = names.filter((name) => !/^(AWS_|SURCH_S3_CLIENT_)/.test(name));
      return others.length === 0 ? null : `sets more than S3 credentials (${others.join(', ')})`;
    });
  }
  for (const engine of ENGINES) {
    await attempt(`${engine} image`, async () => ((await host.exec('docker', ['image', 'inspect', IMAGE[engine]])).code === 0 ? null : `${IMAGE[engine]} is absent: docker pull it by digest (docker load loses the digest)`));
    await attempt(`container ${CONTAINER[engine]}`, async () => ((await host.exec('docker', ['container', 'inspect', CONTAINER[engine]])).code === 0 ? 'already exists, and is not touched' : null));
  }
  if (!rehearsal) {
    if (host.uid() !== 0) problems.push('root is needed to drop the page cache');
    const [created, expires] = [run.timeline.created_at, run.timeline.expires_at].map((t) => Date.parse(t));
    if (!(expires - created > 0 && expires - created <= LIMITS.hardBoundS.B * 1_000)) problems.push(`the machine must expire within ${LIMITS.hardBoundS.B} s of its creation`);
    if (!(created <= host.now() && host.now() < expires)) problems.push('the machine is not between its creation and its expiry');
  }
  return problems;
}

/** The pack with the response cache off on each search. It holds real requests: it stays in the private directory. */
function preparePack(pack, dir) {
  mkdirSync(dir, { mode: 0o700 });
  for (const file of ['meta.json', 'bulk.ndjson']) symlinkSync(resolve(pack, file), join(dir, file));
  const rows = lines(join(pack, 'interactive.ndjson')).map((row) => JSON.stringify({ ...row, endpoint: uncached(row.endpoint) }));
  writeFileSync(join(dir, 'interactive.ndjson'), `${rows.join('\n')}\n`, { mode: 0o600 });
  return dir;
}

// ---------------------------------------------------------------------------
// One engine

/** Docker, or an error that says what was asked. The arguments hold no secret. */
async function docker(host, args, timeoutS) {
  const { code, stdout, stderr } = await host.exec('docker', args, { timeoutS });
  if (code !== 0) throw new Error(`docker ${args[0]} failed: ${stderr.trim().split('\n').at(-1)}`);
  return stdout.trim();
}

/** A JSON answer of the engine, or an error. */
async function ask(host, engine, method, path, body, timeoutS) {
  const { status, json } = await host.http(method, `http://127.0.0.1:${PORT[engine]}${path}`, body, timeoutS);
  if (!(status >= 200 && status < 300) || json === null) throw new Error(`${method} ${path.split('?')[0]} answered ${status}`);
  return json;
}
const count = async (host, engine) => (await ask(host, engine, 'GET', `/${INDEX}/_count`)).count;

async function startEngine(engine, { options, run, host, owned, record, context: { raw }, timeoutS }) {
  const until = host.now() + timeoutS * 1_000;
  const volume = `proto-final-${engine}-${run.id}`;
  await docker(host, ['volume', 'create', volume]);
  owned.volumes.push(volume);
  if (engine === 'surch') await docker(host, ['run', '--rm', '--pull=never', '--network=none', '--user', '0:0', '-v', `${volume}:/data`, '--entrypoint', 'chown', IMAGE.es, SURCH_USER, '/data']);
  record.caches_dropped = false;
  if (run.mode === 'protocol') {
    if ((await host.exec('sync', [], { timeoutS: 120 })).code !== 0) throw new Error('sync failed');
    host.dropCaches();
    record.caches_dropped = true;
  }
  owned.containers.push(CONTAINER[engine]);
  // The memory gate counts from here: before, there is no container to read.
  record.engine_started_at = iso(host.now());
  await docker(host, dockerRun(engine, { volume, esConfigVolume: options['es-config-volume'], surchEnvFile: options['surch-env-file'], snapshotDir: options['snapshot-dir'] }));
  for (;;) {
    const health = await host.http('GET', `http://127.0.0.1:${PORT[engine]}/_cluster/health`, undefined, 5).catch(() => null);
    if (['green', 'yellow'].includes(health?.json?.status)) break;
    if (host.interrupted || host.now() >= until) {
      // No query was sent yet: the log of the engine holds none.
      await host.exec('docker', ['logs', '--tail', '100', CONTAINER[engine]], { logFile: join(raw, engine, 'container.log') });
      throw new Error('the engine was not ready in time');
    }
    await host.sleep(1_000);
  }
  const container = JSON.parse(await docker(host, ['container', 'inspect', CONTAINER[engine]]))[0];
  const image = JSON.parse(await docker(host, ['image', 'inspect', IMAGE[engine]]))[0];
  const cgroup = host.cgroup(container.Id);
  record.volume = volume;
  record.cgroup = cgroup.dir;
  record.image = { id: image.Id, container_image_id: container.Image, repo_digests: image.RepoDigests, revision: image.Config?.Labels?.['org.opencontainers.image.revision'] ?? null };
  record.limits = { cpu_max: cgroup.read('cpu.max'), memory_max: cgroup.read('memory.max'), memory_swap_max: cgroup.read('memory.swap.max') };
  record.version = (await ask(host, engine, 'GET', '/')).version?.number ?? null;
  if (engine === 'es') record.heap_max_bytes = Object.values((await ask(host, engine, 'GET', '/_nodes/jvm')).nodes ?? {})[0]?.jvm?.mem?.heap_max_in_bytes ?? null;
}

async function restoreEngine(engine, { options, run, host, record, timeoutS }) {
  const until = host.now() + timeoutS * 1_000;
  const left = () => Math.max(1, (until - host.now()) / 1_000);
  const repository = readFileSync(options[`${engine}-repository`], 'utf8');
  for (let attempt = 1; ; attempt += 1) {
    const { status } = await host.http('PUT', `http://127.0.0.1:${PORT[engine]}/_snapshot/proto`, repository, 60).catch(() => ({ status: 0 }));
    if (status >= 200 && status < 300) break;
    // The answer may echo the settings of the repository: only its status is shown.
    if (attempt === 5 || host.interrupted) throw new Error(`the snapshot repository was refused (${status})`);
    await host.sleep(2_000);
  }
  const started = host.now();
  const snapshot = options[`${engine}-snapshot`];
  const answer = await ask(host, engine, 'POST', `/_snapshot/proto/${encodeURIComponent(snapshot)}/_restore?wait_for_completion=true`, JSON.stringify(restoreBody(engine)), left());
  const failedShards = answer.snapshot?.shards?.failed;
  if (engine === 'es' ? failedShards !== 0 : (failedShards ?? 0) !== 0) throw new Error(`the restore is not whole (${failedShards} failed shards)`);
  await ask(host, engine, 'GET', `/_cluster/health/${INDEX}?wait_for_status=yellow&timeout=60s`, undefined, 70);
  record.restore = { snapshot, wall_s: (host.now() - started) / 1_000, count: await count(host, engine) };
  if (engine === 'es') {
    const entry = (await ask(host, engine, 'GET', `/${INDEX}/_settings?flat_settings=true&include_defaults=true`))[INDEX];
    const off = (key) => String(entry?.settings?.[key] ?? entry?.defaults?.[key]) !== 'false';
    record.settings = { queries_cache_enabled: off('index.queries.cache.enabled'), requests_cache_enabled: off('index.requests.cache.enable') };
  }
  // For information: replaced documents weigh on the scores until they are merged away.
  record.restore.deleted_docs = (await ask(host, engine, 'GET', `/${INDEX}/_stats/docs`).catch(() => null))?._all?.primaries?.docs?.deleted ?? null;
  // The same command for both engines, from a container of its own.
  const du = await docker(host, ['run', '--rm', '--pull=never', '--network=none', '--user', '0:0', '-v', `${record.volume}:/data:ro`, '--entrypoint', 'du', IMAGE.es, '-sb', '/data'], left());
  record.restore.disk_bytes = Number(/^(\d+)\s/.exec(du)?.[1] ?? NaN);
  record.restore.disk_at = iso(host.now());
  const problems = engineProblems(engine, record, { expected: run.parameters.expectCount, rehearsal: run.mode !== 'protocol', final: false });
  // The run is already void: going on would only spend money.
  if (problems.length > 0) throw new Error(problems.join('; '));
}

/** Last readings, then the engine is stopped, and its stop dated. */
async function stopEngine(engine, { host, owned, record, timeoutS }) {
  const container = JSON.parse(await docker(host, ['container', 'inspect', CONTAINER[engine]]))[0];
  const cgroup = host.cgroup(container.Id);
  const field = (file, pattern) => Number(pattern.exec(cgroup.read(file))?.[1] ?? NaN);
  record.final = {
    count: await count(host, engine), memory_peak_bytes: field('memory.peak', /^(\d+)$/), anon_bytes: field('memory.stat', /^anon (\d+)$/m),
    oom_kill: field('memory.events', /^oom_kill (\d+)$/m), oom_killed: container.State?.OOMKilled, restarts: container.RestartCount, running: container.State?.Running,
  };
  await docker(host, ['rm', '-f', CONTAINER[engine]], timeoutS);
  record.engine_stopped_at = iso(host.now());
  owned.containers.splice(owned.containers.indexOf(CONTAINER[engine]), 1);
}

/** A matchID series, its exit code, and the caches around the ones that do not watch them. */
async function runSeries(id, engine, { options, host, record, context, caches, timeoutS }) {
  const url = `http://127.0.0.1:${PORT[engine]}`;
  const watched = id === 'lot' || id === 'traffic';
  const before = watched ? await caches.cacheSnapshot(url, INDEX, engine) : null;
  if (watched && !caches.cacheReady(engine, before)) return { reasons: ['the result caches are active, or not readable'], cache: null };
  const [file, ...args] = seriesArgs(id, engine, { ...context, cgroup: record.cgroup });
  const { code, timedOut } = await host.exec(process.execPath, [join(options.series, file), ...args], { timeoutS, logFile: join(context.raw, engine, `${id}.log`) });
  const reasons = [];
  if (timedOut) reasons.push(`stopped after ${timeoutS} s`);
  // h-legs.mjs also fails for legs this protocol does not judge: evidence.mjs reads the status of each leg.
  else if (code !== 0 && id !== 'search') reasons.push(`exit code ${code}`);
  const cache = watched ? caches.cacheEvidence(engine, before, await caches.cacheSnapshot(url, INDEX, engine, { settings: false })) : undefined;
  if (watched && cache.valid !== true) reasons.push('a result cache answered during the series');
  return { reasons, exit_code: code, ...(watched ? { cache } : {}) };
}

// ---------------------------------------------------------------------------
// The run

/** summary.json and summary.md, from the raw files alone. */
export function publish(out) {
  const evidence = loadEvidence(out);
  const found = readings(evidence);
  const { run, engines } = evidence;
  const summary = evaluate({
    mode: run?.mode ?? 'unknown', readings: found.readings, problems: found.problems, unclosed: found.unclosed,
    provenance: { parameters: run?.parameters, timeline: run?.timeline, chronology: evidence.chronology ?? null, series: run?.series, engines: { es: engines.es.record, surch: engines.surch.record } },
  });
  writeJson(join(out, 'summary.json'), summary);
  writeFileSync(join(out, 'summary.md'), renderMarkdown(summary));
  return summary;
}

export async function runProtocol(options, host) {
  const out = resolve(options.out);
  const raw = join(out, 'raw');
  for (const dir of ['es', 'surch', 'series', 'sampler/run']) mkdirSync(join(raw, dir), { recursive: true });
  const run = {
    schema: 'surch.bench.proto-final.run.v1', id: randomBytes(4).toString('hex'), mode: options.rehearsal ? 'rehearsal' : 'protocol',
    parameters: options.parameters, series: {}, lot: {}, steps: [],
    timeline: { created_at: options['created-at'], expires_at: options['expires-at'], started_at: iso(host.now()) },
    problems: ['the run did not end'],
  };
  const save = () => writeJson(join(out, 'run.json'), run);
  save();
  // From here on, whatever stops the run leaves an INVALID summary behind.
  publish(out);

  const problems = [];
  const owned = { containers: [], volumes: [] };
  const release = async () => {
    for (const name of owned.containers.splice(0)) await host.exec('docker', ['rm', '-f', name], { timeoutS: 120 });
    for (const name of owned.volumes.splice(0)) await host.exec('docker', ['volume', 'rm', name], { timeoutS: 120 });
  };
  let privateDir;
  let sampler;
  try {
    if (options['stage-a']) importStageA(options['stage-a'], out);
    problems.push(...await preflight(options, run, host));
    if (problems.length === 0) {
      privateDir = mkdtempSync(join(options['private-dir'] ?? tmpdir(), 'proto-final-'));
      const context = {
        raw, bodies: resolve(options.bodies), extra: resolve(options.extra), salt: resolve(options.salt), expectCount: run.parameters.expectCount,
        pack: preparePack(options.pack, join(privateDir, 'pack')), privateSearch: join(privateDir, 'search'), privateParity: join(privateDir, 'parity'),
      };
      const series = async (file, args, timeoutS, logFile) => {
        const { code } = await host.exec(process.execPath, [join(options.series, file), ...args], { timeoutS, logFile });
        if (code !== 0) throw new Error(`${file} ${args[0]}: exit code ${code}`);
      };
      await series('h-legs.mjs', ['check', context.bodies, context.extra], 60);
      for (const dir of [context.privateSearch, context.privateParity]) {
        mkdirSync(dir, { mode: 0o700 });
        await series('h-legs.mjs', ['key', dir], 60);
      }
      run.lot.empty_page_hash = await host.emptyPage(options.series, readFileSync(context.salt, 'utf8').trim());
      const caches = await host.caches(options.series);
      const phase = (name) => writeFileSync(join(raw, 'sampler/phase'), name);
      phase('setup');
      sampler = host.sampler(options.series, join(raw, 'sampler'));
      run.timeline.measure_started_at = iso(host.now());

      for (const engine of ENGINES) {
        const record = {};
        for (const { id } of STEPS) {
          const left = run.mode === 'protocol' ? (Date.parse(run.timeline.expires_at) - host.now()) / 1_000 : Infinity;
          if (host.interrupted) throw new Error(host.interrupted);
          if (left <= 0) throw new Error(`hard bound reached before ${engine} ${id}`);
          const timeoutS = Math.min(step(id).timeoutS, left);
          const entry = { engine, id, started_at: iso(host.now()), reasons: ['the step did not end'] };
          run.steps.push(entry);
          save();
          phase(`${engine}-${id}`);
          host.log(`${engine} ${id}`);
          const shared = { options, run, host, owned, record, context, caches, timeoutS };
          let outcome = { reasons: [] };
          try {
            if (id === 'start') await startEngine(engine, shared);
            else if (id === 'restore') await restoreEngine(engine, shared);
            else if (id === 'stop') await stopEngine(engine, shared);
            else outcome = await runSeries(id, engine, shared);
          } finally {
            entry.ended_at = iso(host.now());
            writeJson(join(raw, engine, 'engine.json'), record);
          }
          Object.assign(entry, outcome);
          for (const reason of outcome.reasons) host.log(`  INVALID: ${reason}`);
          save();
        }
        await release();
      }
      run.timeline.measure_ended_at = iso(host.now());
      if (run.mode === 'protocol' && host.now() > Date.parse(run.timeline.expires_at)) problems.push('hard bound reached before the end');
      const [file, ...args] = paritySummaryArgs(context);
      // It exits with 1 when a query has no answer: the report says which, and is judged.
      await host.exec(process.execPath, [join(options.series, file), ...args], { timeoutS: 120, logFile: join(raw, 'series/i-parity.log') });
    }
  } catch (error) {
    problems.push(message(error));
  } finally {
    await release();
    await sampler?.stop();
    if (privateDir) rmSync(privateDir, { recursive: true, force: true });
  }
  if (host.interrupted && !problems.includes(host.interrupted)) problems.push(host.interrupted);
  run.problems = problems;
  save();
  return publish(out);
}

/** Copies the evidence of the indexing run beside the rest, once. */
export function importStageA(from, out) {
  const reports = readdirSync(from).filter((name) => /^indexing-surch.*\.json$/.test(name));
  if (reports.length !== 1) throw new Error(`--stage-a: ${reports.length} indexing-surch*.json, exactly one needed`);
  const to = join(out, 'raw/stage-a');
  mkdirSync(to);
  // A missing file stays missing: the gates of stage A say so.
  for (const [source, name] of [[reports[0], 'indexing.json'], ['surch-image.json', 'surch-image.json'], ['snapshot.json', 'snapshot.json'], ['sampler.ndjson', 'sampler.ndjson']]) {
    if (existsSync(join(from, source))) copyFileSync(join(from, source), join(to, name), constants.COPYFILE_EXCL);
  }
}

// ---------------------------------------------------------------------------

const USAGE = `usage: proto-final.mjs --dry-run [--rehearsal --expect-count N]
       proto-final.mjs --run --out DIR --series DIR --bodies FILE --extra FILE --pack DIR --salt FILE
                       --es-repository FILE --es-snapshot NAME --surch-repository FILE --surch-snapshot NAME
                       --created-at ISO --expires-at ISO
                       [--es-config-volume NAME] [--surch-env-file FILE] [--snapshot-dir DIR] [--private-dir DIR] [--stage-a DIR]
       proto-final.mjs --run --rehearsal --expect-count N ... (no --created-at nor --expires-at)
       proto-final.mjs --evaluate DIR [--chronology FILE] [--stage-a DIR]
frozen, and INVALID with any other value: --expect-count --surch-image --surch-digest --es-version
       --cpus --memory-bytes --es-heap-bytes --result-caches`;
const NEEDED = ['out', 'series', 'bodies', 'extra', 'pack', 'salt', 'es-repository', 'es-snapshot', 'surch-repository', 'surch-snapshot'];
const FLAG = { expectCount: 'expect-count', surchImage: 'surch-image', surchDigest: 'surch-digest', esVersion: 'es-version', cpus: 'cpus', memoryBytes: 'memory-bytes', esHeapBytes: 'es-heap-bytes', resultCaches: 'result-caches' };

function report(summary, out) {
  for (const g of summary.gates) process.stdout.write(`${g.verdict.padEnd(11)} ${g.id}: ${g.observed}${g.notes.length > 0 ? ` [${g.notes.join('; ')}]` : ''}\n`);
  for (const p of summary.problems) process.stdout.write(`PROBLEM     ${p}\n`);
  for (const u of summary.unclosed) process.stdout.write(`UNCLOSED    ${u}\n`);
  process.stdout.write(`${summary.verdict} (${summary.mode}) ${join(out, 'summary.md')}\n`);
  return exitCode(summary);
}

export async function main(argv, host = realHost()) {
  const usage = (reason) => { process.stderr.write(`${reason ? `${reason}\n` : ''}${USAGE}\n`); return 2; };
  let options;
  try {
    const text = [...NEEDED, ...Object.values(FLAG), 'created-at', 'expires-at', 'es-config-volume', 'surch-env-file', 'snapshot-dir', 'private-dir', 'stage-a', 'evaluate', 'chronology'];
    options = parseArgs({ args: argv, options: { ...Object.fromEntries(text.map((name) => [name, { type: 'string' }])), run: { type: 'boolean' }, 'dry-run': { type: 'boolean' }, rehearsal: { type: 'boolean' }, help: { type: 'boolean', short: 'h' } } }).values;
  } catch (error) {
    return usage(message(error));
  }
  if (options.help || [options.run, options['dry-run'], options.evaluate].filter(Boolean).length !== 1) return usage();
  // Every frozen value can be stated; stating another one is not a way around it.
  options.parameters = Object.fromEntries(Object.entries(FROZEN).map(([key, frozen]) => {
    const given = options[FLAG[key]];
    return [key, given === undefined ? frozen : typeof frozen === 'number' ? Number(given) : given];
  }));
  const mode = options.rehearsal ? 'rehearsal' : 'protocol';

  if (options['dry-run']) {
    process.stdout.write(renderPlan({ mode, parameters: options.parameters }));
    return deviations(options.rehearsal ? { ...options.parameters, expectCount: FROZEN.expectCount } : options.parameters).length > 0 ? 3 : 0;
  }
  if (options.evaluate) {
    const out = resolve(options.evaluate);
    if (!existsSync(join(out, 'run.json'))) return usage(`${out} holds no run.json`);
    try {
      // Added once, never replaced: a second version would be a second chance.
      if (options.chronology) copyFileSync(options.chronology, join(out, 'chronology.json'), constants.COPYFILE_EXCL);
      if (options['stage-a']) importStageA(options['stage-a'], out);
    } catch (error) {
      return usage(message(error));
    }
    return report(publish(out), out);
  }
  const missing = [...NEEDED, ...(options.rehearsal ? ['expect-count'] : ['created-at', 'expires-at'])].filter((name) => !options[name]);
  if (missing.length > 0) return usage(`missing: ${missing.map((name) => `--${name}`).join(' ')}`);
  const out = resolve(options.out);
  if (existsSync(out) && readdirSync(out).length > 0) return usage(`${out} is not empty: the files of another run could be read as this one's`);
  const stop = (signal) => host.interrupt(`interrupted by ${signal}`);
  for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, stop);
  try {
    return report(await runProtocol(options, host), out);
  } finally {
    for (const signal of ['SIGINT', 'SIGTERM']) process.off(signal, stop);
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).then(
    (code) => process.exit(code),
    (error) => { process.stderr.write(`${message(error)}\n`); process.exit(3); },
  );
}
