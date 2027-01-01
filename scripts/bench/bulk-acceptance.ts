// bulk-acceptance.ts — fail-closed acceptance run of the bulk ingestion
// programme (plan/bulk-ingestion.md: "Owner-accepted open gates", and M7 with
// the G1-G6 matrix) on a dedicated 32-vCPU VM.
//
// Builds the candidate and Lot C, runs every cell of the plan, checks every
// gate, and writes <out>/summary.json (machine) and <out>/summary.md (human).
// A missing measure, an invalid run, an empty page or a censored timeout is
// INVALID, never a pass. The rules live in bulk-acceptance-gates.ts.
//
// Usage (Node 22 and tsx, as the VM recipe of docs/ops/surch-ci-campaign.md):
//   tsx scripts/bench/bulk-acceptance.ts --out DIR [--candidate REV]
//   tsx scripts/bench/bulk-acceptance.ts --out DIR --candidate-dir D --baseline-dir D
//   tsx scripts/bench/bulk-acceptance.ts --evaluate DIR
// `--profile smoke` checks the plumbing in minutes and never accepts anything.
//
// Exit codes: 0 every gate met by a full run; 1 a gate is NOT MET;
// 2 usage; 3 a cell, a gate or the host is INVALID; 4 smoke run where all was measured.
import { execFileSync, spawn, type ChildProcess } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, copyFileSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, rmSync, statfsSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { availableParallelism } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { buildProfile, evaluate, exitCode, parseBench, renderMarkdown, type BenchCell, type Build, type Cell, type CellResult, type Json, type Profile, type ServerCell, type Summary } from './bulk-acceptance-gates.ts';
import { BATCH, Client, QUERIES, bulkAccepted, expectedCount, pageHasContent, percentile, runLoad, runSearches, smallBody, type LoadReport } from './bulk-acceptance-load.ts';

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const PLAN = join(REPO, 'plan/bulk-ingestion.md');
const MAPPING = join(REPO, 'tests/matchid_compat/deces/mapping_dataprep.json');
/** Lot C with the G1-G6 and HTTP modes of bulk_bench (M0). */
const LOT_C = '254f22609395a9aa3186e5b8cfd893a63c8d318f';
const TOOLCHAIN = '1.91.1';
const BINARIES = ['bulk_bench', 'surch-api'] as const;
const FILE_LIMIT = 65_536;
const INDEX = 'deces';

/** Production environment (plan/bulk-ingestion.md, "Full-scale run commands"). */
const PRODUCTION = {
  SURCH_POSTINGS_DISK: '1', SURCH_PREFIX_DISK: '1', SURCH_IDMAP_DISK: '1', SURCH_SOURCE_COMPRESS: '1',
  SURCH_DENSIFY_BUDGET_DOCS: '1000000', SURCH_FLUSH_BUDGET_BYTES: '268435456', SURCH_MERGE_MAX_DOCS: '7000000',
  SURCH_MERGE_FANIN: '8', SURCH_ELASTIC_PRODUCT_COMPAT: '1',
};
/** As the runtime image sets it (Dockerfile). */
const SERVER_ENV = { RUST_LOG: 'warn', _RJEM_MALLOC_CONF: 'background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0' };

const log = (message: string) => process.stderr.write(`[${new Date().toISOString()}] ${message}\n`);
const message = (error: unknown) => (error instanceof Error ? error.message : String(error));
const writeJson = (path: string, value: unknown) => writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);

/** The caller's environment without what steers the engine or its allocator. */
function childEnv(extra: Record<string, string>): NodeJS.ProcessEnv {
  const kept = Object.entries(process.env).filter(([key]) => !/^(SURCH_|MALLOC_|_RJEM_|GLIBC_TUNABLES|LD_PRELOAD)/.test(key));
  return { ...Object.fromEntries(kept), ...PRODUCTION, ...extra };
}

// ---------------------------------------------------------------------------
// Processes

const running = new Set<ChildProcess>();
let interrupted: string | undefined;

type Ended = { code: number | null; signal: string | null };

/** Start `binary` under a file limit that 1 000 indices fit in. */
function start(binary: string, args: string[], env: NodeJS.ProcessEnv, dir: string): { child: ChildProcess; ended: Promise<Ended> } {
  const out = openSync(join(dir, 'stdout.txt'), 'w');
  const err = openSync(join(dir, 'stderr.txt'), 'w');
  // `exec` keeps the pid: /proc/<pid> is then the engine's.
  const child = spawn('sh', ['-c', `ulimit -Sn ${FILE_LIMIT} && exec "$0" "$@"`, binary, ...args], { env, stdio: ['ignore', out, err] });
  closeSync(out);
  closeSync(err);
  running.add(child);
  const ended = new Promise<Ended>((done) => {
    child.on('error', () => done({ code: null, signal: 'spawn failed' }));
    child.on('exit', (code, signal) => done({ code, signal }));
  }).finally(() => running.delete(child));
  return { child, ended };
}

const panicked = (dir: string) => /panicked at/.test(readFileSync(join(dir, 'stderr.txt'), 'utf8'));

async function runBench(cell: BenchCell, binary: string, dir: string, data: string): Promise<CellResult> {
  const args = [...cell.args, '--data-dir', data];
  writeJson(join(dir, 'command.json'), { binary, args, env: PRODUCTION });
  const { child, ended } = start(binary, args, childEnv({}), dir);
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    child.kill('SIGKILL');
  }, cell.timeoutS * 1_000);
  const { code, signal } = await ended;
  clearTimeout(timer);
  const { results, reasons } = parseBench(cell, readFileSync(join(dir, 'stdout.txt'), 'utf8'));
  if (timedOut) reasons.unshift(`stopped after ${cell.timeoutS} s`);
  else if (code !== 0) reasons.unshift(`exit code ${code}${signal ? ` (${signal})` : ''}`);
  if (panicked(dir)) reasons.push('a thread panicked');
  return { id: cell.id, valid: reasons.length === 0, reasons, results };
}

/** Fields of /proc/<pid>/status. A missing one is an error, never a 0. */
export function procStatus(text: string, key: string): number {
  const found = new RegExp(`^${key}:\\s+(\\d+)`, 'm').exec(text);
  if (!found) throw new Error(`no ${key} in /proc/<pid>/status`);
  return Number(found[1]);
}

const freePort = () => new Promise<number>((done, failed) => {
  const probe = createServer();
  probe.on('error', failed);
  probe.listen(0, '127.0.0.1', () => {
    const address = probe.address();
    probe.close(() => (address && typeof address === 'object' ? done(address.port) : failed(new Error('no free port'))));
  });
});

async function runServer(cell: ServerCell, binary: string, dir: string, data: string): Promise<CellResult> {
  const port = await freePort();
  const env = { ...SERVER_ENV, SURCH_HOST: '127.0.0.1', SURCH_PORT: String(port), SURCH_DATA_DIR: data };
  writeJson(join(dir, 'command.json'), { binary, args: [], env: { ...PRODUCTION, ...env } });
  const { child, ended } = start(binary, [], childEnv(env), dir);
  const reasons: string[] = [];
  const results: Json[] = [];
  const client = new Client(port, 1);
  let stopping = false;
  let timer: NodeJS.Timeout | undefined;
  try {
    const scenario = async () => {
      const result = await drive(cell, client, port, child.pid!);
      results.push(result);
      writeJson(join(dir, 'result.json'), result);
    };
    await Promise.race([
      scenario(),
      ended.then(({ code, signal }) => { if (!stopping) throw new Error(`the server ended during the run (${code ?? signal})`); }),
      new Promise((_, late) => { timer = setTimeout(() => late(new Error(`stopped after ${cell.timeoutS} s`)), cell.timeoutS * 1_000); }),
    ]);
  } catch (error) {
    reasons.push(message(error));
  } finally {
    clearTimeout(timer);
    stopping = true;
    client.close();
    child.kill('SIGTERM');
    const hard = setTimeout(() => child.kill('SIGKILL'), 60_000);
    await ended;
    clearTimeout(hard);
  }
  if (panicked(dir)) reasons.push('a thread panicked');
  return { id: cell.id, valid: reasons.length === 0, reasons, results };
}

function mappingBody(refreshInterval?: string): string {
  const definition = JSON.parse(readFileSync(MAPPING, 'utf8'));
  delete definition.settings.index.refresh_interval;
  if (refreshInterval) definition.settings.index.refresh_interval = refreshInterval;
  return JSON.stringify(definition);
}

const refused = (load: LoadReport) => ({ failed_requests: load.failed, timed_out_requests: load.timedOut });

/** The scenario of a server cell. Throws when it cannot be carried out. */
async function drive(cell: ServerCell, client: Client, port: number, pid: number): Promise<Json> {
  const status = () => readFileSync(`/proc/${pid}/status`, 'utf8');
  for (const deadline = Date.now() + 60_000; ; await sleep(50)) {
    try {
      await client.must('GET', '/', '', 5_000);
      break;
    } catch (error) {
      if (Date.now() > deadline) throw new Error(`the server did not answer in 60 s: ${message(error)}`);
    }
  }
  const name = readFileSync(`/proc/${pid}/comm`, 'utf8').trim();
  if (name === 'sh') throw new Error('the pid is the shell, not the server');
  const processes = Math.max(1, Math.min(8, Math.floor(availableParallelism() / 4)));

  if (cell.scenario === 'idle') {
    await sleep(1_000);
    const before = procStatus(status(), 'VmRSS');
    const threads = procStatus(status(), 'Threads');
    const names = Array.from({ length: cell.indices }, (_, i) => `idx-${String(i).padStart(4, '0')}`);
    for (const index of names) await client.must('PUT', `/${index}`, mappingBody());
    const load: LoadReport = { failed: 0, timedOut: 0, batches: 0, maxMs: 0 };
    const [rounds, docs] = [4, 50];
    for (let round = 0; round < rounds; round += 1) {
      for (const index of names) {
        if (!bulkAccepted(await client.send('POST', '/_bulk', smallBody(index, round, docs), 60_000, 'application/x-ndjson'))) load.failed += 1;
      }
    }
    const loaded = procStatus(status(), 'VmRSS');
    await sleep(cell.settleS * 1_000);
    const idle = status();
    let count = 0;
    for (const index of names) {
      await client.must('POST', `/${index}/_refresh`);
      const found = await client.count(index);
      if (found !== rounds * docs) throw new Error(`${index}: count ${found}, expected ${rounds * docs}`);
      count += found;
    }
    return {
      scenario: cell.scenario, indices: cell.indices, count, expected_count: cell.indices * rounds * docs, ...refused(load),
      rss_before_kib: before, rss_loaded_kib: loaded, rss_idle_kib: procStatus(idle, 'VmRSS'), peak_rss_kib: procStatus(idle, 'VmHWM'),
      threads_before: threads, threads_idle: procStatus(idle, 'Threads'), idle_s: cell.settleS,
    };
  }

  await client.must('PUT', `/${INDEX}`, mappingBody(cell.scenario === 'mixed' ? '1s' : undefined));
  const job = { port, index: INDEX, connections: cell.connections, timeoutMs: 60_000 };
  let empty = 0;
  let pages = 0;
  const checkPages = async () => {
    for (const query of QUERIES) {
      pages += 1;
      if (!pageHasContent(await client.must('POST', `/${INDEX}/_search?request_cache=false`, query))) empty += 1;
    }
  };
  let expected = 0;
  const preload = cell.scenario === 'mixed' ? cell.preload : 0;
  let failed = 0;
  let timedOut = 0;
  if (preload > 0) {
    // Searches start on documents: a page is then never empty for want of any.
    const load = await runLoad({ ...job, docs: preload, first: 0 }, processes);
    failed += load.failed;
    timedOut += load.timedOut;
    expected += expectedCount(preload);
    await client.must('POST', `/${INDEX}/_refresh`, '', 600_000);
    await checkPages();
  }
  const first = preload / BATCH;
  const total = preload + cell.docs;
  let done = false;
  const started = performance.now();
  const searching = cell.searchers > 0 ? runSearches(port, INDEX, cell.searchers, () => done) : undefined;
  const load = await runLoad({ ...job, docs: total, first }, processes).finally(() => { done = true; });
  const wall = (performance.now() - started) / 1_000;
  failed += load.failed;
  timedOut += load.timedOut;
  expected += expectedCount(total, first);
  const under = await searching;
  const refreshStarted = performance.now();
  await client.must('POST', `/${INDEX}/_refresh`, '', 600_000);
  const refreshS = (performance.now() - refreshStarted) / 1_000;
  const count = await client.count(INDEX);
  await checkPages();
  // Merges go on after the refresh; the peak has to cover them.
  await sleep(cell.settleS * 1_000);

  let searches: Json = {};
  if (under) {
    const until = Date.now() + (cell.settleS >= 10 ? 10_000 : 1_000);
    const idle = await runSearches(port, INDEX, cell.searchers, () => Date.now() >= until);
    for (const report of [under, idle]) {
      empty += report.empty;
      pages += report.lats.length;
      failed += report.failed;
      timedOut += report.timedOut;
    }
    searches = {
      searchers: cell.searchers, search_queries: under.lats.length, idle_search_queries: idle.lats.length,
      search_p50_ms: percentile(under.lats, 0.5), search_p95_ms: percentile(under.lats, 0.95), search_max_ms: percentile(under.lats, 1),
      idle_search_p50_ms: percentile(idle.lats, 0.5), idle_search_p95_ms: percentile(idle.lats, 0.95),
    };
  }
  const end = status();
  return {
    scenario: cell.scenario, docs: cell.docs, preload, connections: cell.connections, load_processes: Math.min(processes, cell.connections),
    count, expected_count: expected, failed_requests: failed, timed_out_requests: timedOut, empty_pages: empty, pages,
    load_wall_s: wall, load_docs_per_s: Math.round(cell.docs / wall), bulk_max_ms: load.maxMs, refresh_s: refreshS,
    peak_rss_kib: procStatus(end, 'VmHWM'), rss_kib: procStatus(end, 'VmRSS'), rss_anon_kib: procStatus(end, 'RssAnon'), threads: procStatus(end, 'Threads'),
    ...searches,
  };
}

// ---------------------------------------------------------------------------
// Host and binaries

const cpuTimes = () => readFileSync('/proc/stat', 'utf8').split('\n', 1)[0].trim().split(/\s+/).slice(1, 9).map(Number);

/** Share of the CPUs in use over two seconds, steal included. */
async function cpuBusy(): Promise<number> {
  const before = cpuTimes();
  await sleep(2_000);
  const spent = cpuTimes().map((t, i) => t - before[i]);
  const total = spent.reduce((a, b) => a + b, 0);
  return total > 0 ? 1 - (spent[3] + spent[4]) / total : 1;
}

function otherEngines(): string[] {
  return readdirSync('/proc').filter((pid) => /^\d+$/.test(pid)).flatMap((pid) => {
    try {
      const name = readFileSync(`/proc/${pid}/comm`, 'utf8').trim();
      return (BINARIES as readonly string[]).includes(name) ? [`${name} (${pid})`] : [];
    } catch {
      return [];
    }
  });
}

/** Why a cell may not start: a shared machine made earlier runs unusable. */
async function hostBusy(profile: Profile): Promise<string | undefined> {
  if (profile.name !== 'full') return undefined;
  const others = otherEngines();
  if (others.length > 0) return `another engine runs on the host: ${others.join(', ')}`;
  let busy = 1;
  for (let i = 0; i < 30; i += 1) {
    busy = await cpuBusy();
    if (busy <= 0.05) return undefined;
    await sleep(3_000);
  }
  return `the host stays busy at ${(busy * 100).toFixed(0)} % before the cell`;
}

function hostFacts(work: string): { facts: Json; memKib: number; diskKib: number; tmpfs: boolean } {
  const fs = statfsSync(work);
  const memKib = Number(/^MemAvailable:\s+(\d+)/m.exec(readFileSync('/proc/meminfo', 'utf8'))?.[1] ?? 0);
  const diskKib = Math.floor((fs.bavail * fs.bsize) / 1024);
  return {
    memKib, diskKib, tmpfs: fs.type === 0x01021994 || fs.type === 0x858458f6,
    facts: {
      cpus: availableParallelism(), cpu_model: /^model name\s*:\s*(.*)$/m.exec(readFileSync('/proc/cpuinfo', 'utf8'))?.[1] ?? 'unknown',
      kernel: readFileSync('/proc/sys/kernel/osrelease', 'utf8').trim(), mem_available_kib: memKib, disk_available_kib: diskKib, node: process.version,
    },
  };
}

type Binaries = Record<Build, { dir: string; commit: string; sha256: Record<string, string> }>;

const sha256 = (path: string) => createHash('sha256').update(readFileSync(path)).digest('hex');
const hashes = (dir: string) => Object.fromEntries(BINARIES.map((name) => [name, sha256(join(dir, name))]));

/** A directory holding both binaries and a COMMIT file with their commit. */
export function readBinaries(dirs: Record<Build, string>): { binaries: Binaries; problems: string[] } {
  const problems: string[] = [];
  const read = (build: Build) => {
    const dir = resolve(dirs[build]);
    const commit = readFileSync(join(dir, 'COMMIT'), 'utf8').trim();
    if (!/^[0-9a-f]{40}$/.test(commit)) problems.push(`${build}: COMMIT is not a full commit id`);
    return { dir, commit, sha256: hashes(dir) };
  };
  const binaries = { candidate: read('candidate'), baseline: read('baseline') };
  // One recorded run was in fact the previous binary: its build had failed.
  if (binaries.candidate.commit === binaries.baseline.commit) problems.push('candidate and Lot C are the same commit');
  for (const name of BINARIES) {
    if (binaries.candidate.sha256[name] === binaries.baseline.sha256[name]) problems.push(`${name}: candidate and Lot C are the same file`);
  }
  return { binaries, problems };
}

/** Build one commit from a clean checkout into an empty target directory. */
function build(rev: string, into: string, work: string): string {
  const git = (...args: string[]) => execFileSync('git', ['-C', REPO, ...args], { encoding: 'utf8' }).trim();
  const commit = git('rev-parse', '--verify', `${rev}^{commit}`);
  const source = join(work, `src-${commit.slice(0, 12)}`);
  const target = join(work, `target-${commit.slice(0, 12)}`);
  log(`building ${commit}`);
  git('worktree', 'add', '--detach', source, commit);
  try {
    execFileSync('cargo', ['build', '--release', '--locked', '-p', 'surch-api', ...BINARIES.flatMap((name) => ['--bin', name])], {
      cwd: source, stdio: ['ignore', 2, 2], env: { ...process.env, RUSTUP_TOOLCHAIN: TOOLCHAIN, CARGO_TARGET_DIR: target, CARGO_INCREMENTAL: '0' },
    });
    mkdirSync(into, { recursive: true });
    for (const name of BINARIES) copyFileSync(join(target, 'release', name), join(into, name));
    writeFileSync(join(into, 'COMMIT'), `${commit}\n`);
  } finally {
    git('worktree', 'remove', '--force', source);
    rmSync(target, { recursive: true, force: true });
  }
  return into;
}

// ---------------------------------------------------------------------------
// Run

type Run = { profile: 'full' | 'smoke'; provenance: Json; problems: string[] };

function publish(out: string, run: Run, cells: CellResult[]): Summary {
  // A plan that cannot be read shows no open item, which is a problem of the run.
  const plan = existsSync(PLAN) ? readFileSync(PLAN, 'utf8') : '';
  const summary = evaluate(buildProfile(run.profile), cells, run.provenance, run.problems, plan);
  writeJson(join(out, 'summary.json'), summary);
  writeFileSync(join(out, 'summary.md'), renderMarkdown(summary));
  return summary;
}

/** The summary of the raw files of a run, computed again. */
export function reevaluate(out: string): Summary {
  const run = JSON.parse(readFileSync(join(out, 'run.json'), 'utf8')) as Run;
  if (run.profile !== 'full' && run.profile !== 'smoke') throw new Error(`run.json: unknown profile ${String(run.profile)}`);
  const cells = buildProfile(run.profile).cells.flatMap(({ id }): CellResult[] => {
    const path = join(out, 'raw', id, 'cell.json');
    if (!existsSync(path)) return [];
    try {
      const cell = JSON.parse(readFileSync(path, 'utf8')) as CellResult;
      if (cell.id !== id || !Array.isArray(cell.reasons) || !Array.isArray(cell.results)) throw new Error('not a cell of this id');
      return [cell];
    } catch (error) {
      return [{ id, valid: false, reasons: [`cell.json: ${message(error)}`], results: [] }];
    }
  });
  return publish(out, run, cells);
}

export async function runCell(cell: Cell, profile: Profile, binaries: Binaries, out: string, work: string): Promise<CellResult> {
  const dir = join(out, 'raw', cell.id);
  const data = join(work, 'data', cell.id);
  mkdirSync(dir, { recursive: true });
  mkdirSync(data, { recursive: true });
  const started = Date.now();
  let result: CellResult;
  try {
    const busy = await hostBusy(profile);
    if (busy) throw new Error(busy);
    const binary = join(binaries[cell.build].dir, cell.kind === 'bench' ? 'bulk_bench' : 'surch-api');
    if (sha256(binary) !== binaries[cell.build].sha256[cell.kind === 'bench' ? 'bulk_bench' : 'surch-api']) throw new Error('the binary changed during the run');
    result = cell.kind === 'bench' ? await runBench(cell, binary, dir, data) : await runServer(cell, binary, dir, data);
  } catch (error) {
    result = { id: cell.id, valid: false, reasons: [message(error)], results: [] };
  }
  if (interrupted) result = { ...result, valid: false, reasons: [...result.reasons, interrupted] };
  result.wall_s = Math.round((Date.now() - started) / 1_000);
  writeJson(join(dir, 'cell.json'), result);
  rmSync(data, { recursive: true, force: true });
  return result;
}

const USAGE = `usage: bulk-acceptance.ts --out DIR [--profile full|smoke] [--candidate REV] [--baseline REV]
       bulk-acceptance.ts --out DIR --candidate-dir DIR --baseline-dir DIR [--profile full|smoke]
       bulk-acceptance.ts --evaluate DIR`;

export async function main(argv: string[]): Promise<number> {
  let options;
  try {
    options = parseArgs({
      args: argv,
      options: {
        out: { type: 'string' }, profile: { type: 'string', default: 'full' }, evaluate: { type: 'string' }, help: { type: 'boolean', short: 'h' },
        candidate: { type: 'string', default: 'HEAD' }, baseline: { type: 'string', default: LOT_C },
        'candidate-dir': { type: 'string' }, 'baseline-dir': { type: 'string' },
      },
    }).values;
  } catch (error) {
    process.stderr.write(`${message(error)}\n${USAGE}\n`);
    return 2;
  }
  if (options.help) {
    process.stdout.write(`${USAGE}\n`);
    return 2;
  }
  if (options.evaluate) return report(reevaluate(resolve(options.evaluate)), resolve(options.evaluate));
  const { profile: name, 'candidate-dir': candidateDir, 'baseline-dir': baselineDir } = options;
  if (!options.out || (name !== 'full' && name !== 'smoke') || !candidateDir !== !baselineDir) {
    process.stderr.write(`${USAGE}\n`);
    return 2;
  }
  const out = resolve(options.out);
  if (existsSync(out) && readdirSync(out).length > 0) {
    process.stderr.write(`${out} is not empty: the files of another run could be read as this one's\n`);
    return 2;
  }
  const work = join(out, 'work');
  mkdirSync(work, { recursive: true });

  const profile = buildProfile(name);
  const run: Run = { profile: name, provenance: { started: new Date().toISOString() }, problems: ['the run did not end'] };
  const cells: CellResult[] = [];
  const save = () => {
    writeJson(join(out, 'run.json'), run);
    return publish(out, run, cells);
  };
  // From here on, whatever stops the run leaves an INVALID summary behind.
  const before = save();
  for (const signal of ['SIGINT', 'SIGTERM'] as const) {
    process.on(signal, () => {
      interrupted = `interrupted by ${signal}`;
      for (const child of running) child.kill('SIGKILL');
    });
  }

  // An open item of the plan nobody answers for: known now, not hours later.
  const problems = before.problems.filter((p) => !run.problems.includes(p));
  try {
    const host = hostFacts(work);
    run.provenance = { ...run.provenance, host: host.facts, environment: PRODUCTION, server_environment: SERVER_ENV };
    if (availableParallelism() < profile.minCpus) problems.push(`${availableParallelism()} CPUs, the gates are set for ${profile.minCpus}`);
    if (host.memKib < profile.minMemKib) problems.push(`${host.memKib} KiB of memory available, ${profile.minMemKib} needed`);
    if (host.diskKib < profile.minDiskKib) problems.push(`${host.diskKib} KiB of disk available, ${profile.minDiskKib} needed`);
    if (host.tmpfs && name === 'full') problems.push('the data directory is in memory: fsync would cost nothing');
    if (problems.length === 0) {
      const dirs = candidateDir && baselineDir
        ? { candidate: candidateDir, baseline: baselineDir }
        : { candidate: build(options.candidate, join(out, 'bin/candidate'), work), baseline: build(options.baseline, join(out, 'bin/baseline'), work) };
      const { binaries, problems: found } = readBinaries(dirs);
      problems.push(...found);
      run.provenance = { ...run.provenance, binaries, built_here: !candidateDir };
      if (problems.length === 0) {
        for (const [i, cell] of profile.cells.entries()) {
          if (interrupted) break;
          log(`cell ${i + 1}/${profile.cells.length} ${cell.id}`);
          const result = await runCell(cell, profile, binaries, out, work);
          log(`  ${result.valid ? 'valid' : `INVALID: ${result.reasons.join('; ')}`} (${result.wall_s} s)`);
          cells.push(result);
          save();
        }
      }
    }
  } catch (error) {
    problems.push(message(error));
  }
  if (interrupted) problems.push(interrupted);
  run.provenance = { ...run.provenance, ended: new Date().toISOString() };
  run.problems = problems;
  const summary = save();
  rmSync(work, { recursive: true, force: true });
  return report(summary, out);
}

function report(summary: Summary, out: string): number {
  for (const g of summary.gates) process.stdout.write(`${g.verdict.padEnd(8)} ${g.id}: ${g.observed}\n`);
  for (const p of summary.problems) process.stdout.write(`PROBLEM  ${p}\n`);
  for (const n of summary.not_covered) process.stdout.write(`NOT COVERED  ${n}\n`);
  process.stdout.write(`${summary.verdict} (${summary.profile}) ${join(out, 'summary.md')}\n`);
  return exitCode(summary);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).then(
    (code) => process.exit(code),
    (error) => {
      process.stderr.write(`${message(error)}\n`);
      process.exit(3);
    },
  );
}
