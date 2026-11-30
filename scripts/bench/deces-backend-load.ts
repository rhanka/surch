// deces-backend-load.ts — replay a deces-backend load corpus
// (scripts/matchid/gen-deces-backend-load.ts) against one engine and report
// latency per deces-backend form plus bulk-link throughput.
//
// Two phases, each preceded by one unmeasured warm-up pass:
//   - search: every `_search` entry (q, advanced, ranges, sort, page,
//     scroll first page, /agg), shuffled with a fixed seed, at
//     --concurrency in-flight requests; latency p50/p95/p99/max per form;
//   - link: every `_msearch` chunk (50 rows each) at --link-concurrency;
//     throughput = rows / wall time, plus per-chunk latency.
// Scroll contexts opened by the scroll form are cleared right away.
//
// Usage:
//   tsx scripts/bench/deces-backend-load.ts --url http://host:9200 \
//     --replay load.json --index deces_bench --out report.json \
//     [--concurrency 4] [--link-concurrency 2] [--rounds 1]
import { readFileSync, writeFileSync } from 'node:fs';
import { performance } from 'node:perf_hooks';

type Entry = { name: string; request: { method: string; path: string; body?: unknown; body_ndjson?: unknown[] } };

const args = new Map<string, string>();
for (let i = 2; i < process.argv.length; i += 2) args.set(process.argv[i].replace(/^--/, ''), process.argv[i + 1]);
const url = (args.get('url') || '').replace(/\/$/, '');
const replayPath = args.get('replay');
const out = args.get('out');
const index = args.get('index') || 'deces';
const concurrency = Number(args.get('concurrency') || 4);
const linkConcurrency = Number(args.get('link-concurrency') || 2);
const rounds = Number(args.get('rounds') || 1);
if (!url || !replayPath || !out) {
  process.stderr.write('usage: deces-backend-load.ts --url <URL> --replay <load.json> --out <report.json> [--index deces] [--concurrency 4] [--link-concurrency 2] [--rounds 1]\n');
  process.exit(2);
}

const replay = JSON.parse(readFileSync(replayPath, 'utf8')) as { requests: Entry[]; generator?: unknown };
// The corpus targets index `deces`; the campaign index may be named otherwise.
const retarget = (path: string) => path.replace(/^\/deces\//, `/${index}/`);
const retargetLine = (line: unknown) =>
  line && typeof line === 'object' && 'index' in (line as Record<string, unknown>) ? { index } : line;

const form = (name: string) => name.replace(/#.*$/, '');
const searches = replay.requests.filter((e) => e.request.body !== undefined);
const links = replay.requests.filter((e) => e.request.body_ndjson !== undefined);

// Fixed-seed shuffle so both engines see the same order.
let state = 7;
const random = () => {
  state = (state + 0x6d2b79f5) >>> 0;
  let t = state;
  t = Math.imul(t ^ (t >>> 15), t | 1);
  t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const shuffled = <T>(items: T[]) => {
  const a = items.slice();
  for (let i = a.length - 1; i > 0; i -= 1) {
    const j = Math.floor(random() * (i + 1));
    [a[i], a[j]] = [a[j], a[i]];
  }
  return a;
};

type Sample = { form: string; ms: number; ok: boolean; status: number };

async function send(entry: Entry): Promise<Sample> {
  const t0 = performance.now();
  let status = 0;
  let ok = false;
  try {
    const isNdjson = entry.request.body_ndjson !== undefined;
    const body = isNdjson
      ? entry.request.body_ndjson!.map((line) => JSON.stringify(retargetLine(line))).join('\n') + '\n'
      : JSON.stringify(entry.request.body);
    const response = await fetch(url + retarget(entry.request.path), {
      method: entry.request.method,
      headers: { 'content-type': isNdjson ? 'application/x-ndjson' : 'application/json' },
      body,
    });
    status = response.status;
    const json = (await response.json()) as Record<string, unknown>;
    ok = response.ok && !(isNdjson && Array.isArray(json.responses) && (json.responses as Record<string, unknown>[]).some((r) => r.error));
    const scrollId = json._scroll_id;
    const ms = performance.now() - t0;
    if (typeof scrollId === 'string') {
      await fetch(`${url}/_search/scroll`, {
        method: 'DELETE',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ scroll_id: scrollId }),
      }).catch(() => undefined);
    }
    return { form: form(entry.name), ms, ok, status };
  } catch {
    return { form: form(entry.name), ms: performance.now() - t0, ok: false, status };
  }
}

async function run(entries: Entry[], inflight: number): Promise<{ samples: Sample[]; wallMs: number }> {
  const samples: Sample[] = [];
  let next = 0;
  const t0 = performance.now();
  const worker = async () => {
    while (next < entries.length) {
      const entry = entries[next];
      next += 1;
      samples.push(await send(entry));
    }
  };
  await Promise.all(Array.from({ length: Math.max(1, inflight) }, worker));
  return { samples, wallMs: performance.now() - t0 };
}

const percentile = (sorted: number[], p: number) =>
  sorted.length === 0 ? null : sorted[Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1)];
const round = (v: number | null) => (v === null ? null : Math.round(v * 100) / 100);
function summarize(samples: Sample[]) {
  const byForm = new Map<string, Sample[]>();
  for (const s of samples) byForm.set(s.form, [...(byForm.get(s.form) || []), s]);
  const forms: Record<string, unknown> = {};
  const stats = (list: Sample[]) => {
    const ms = list.map((s) => s.ms).sort((a, b) => a - b);
    return {
      count: list.length,
      errors: list.filter((s) => !s.ok).length,
      p50_ms: round(percentile(ms, 50)),
      p95_ms: round(percentile(ms, 95)),
      p99_ms: round(percentile(ms, 99)),
      max_ms: round(ms.length ? ms[ms.length - 1] : null),
    };
  };
  for (const [name, list] of [...byForm.entries()].sort()) forms[name] = stats(list);
  return { all: stats(samples), forms };
}

async function main() {
  const searchOrder = shuffled(searches);
  await run(searchOrder, concurrency); // warm-up, not measured
  const searchSamples: Sample[] = [];
  let searchWall = 0;
  for (let r = 0; r < rounds; r += 1) {
    const { samples, wallMs } = await run(searchOrder, concurrency);
    searchSamples.push(...samples);
    searchWall += wallMs;
  }

  await run(links, linkConcurrency); // warm-up, not measured
  const linkSamples: Sample[] = [];
  let linkWall = 0;
  let linkRows = 0;
  for (let r = 0; r < rounds; r += 1) {
    const { samples, wallMs } = await run(links, linkConcurrency);
    linkSamples.push(...samples);
    linkWall += wallMs;
    linkRows += links.reduce((n, e) => n + e.request.body_ndjson!.length / 2, 0);
  }

  const report = {
    schema: 'surch.bench.deces_backend_load.v1',
    generated_at: new Date().toISOString(),
    url,
    index,
    replay: replayPath,
    generator: replay.generator ?? null,
    concurrency,
    link_concurrency: linkConcurrency,
    rounds,
    search: { wall_ms: round(searchWall), qps: round((searchSamples.length * 1000) / Math.max(searchWall, 1)), ...summarize(searchSamples) },
    link: {
      wall_ms: round(linkWall),
      rows: linkRows,
      rows_per_s: round((linkRows * 1000) / Math.max(linkWall, 1)),
      ...summarize(linkSamples),
    },
  };
  writeFileSync(out!, JSON.stringify(report, null, 2) + '\n');
  const errors = (report.search.all.errors as number) + (report.link.all.errors as number);
  process.stderr.write(
    `deces-backend-load: search p95 ${report.search.all.p95_ms} ms over ${report.search.all.count}, ` +
      `link ${report.link.rows_per_s} rows/s, errors ${errors}\n`,
  );
  process.exit(errors > 0 ? 1 : 0);
}

main().catch((error) => {
  process.stderr.write(`deces-backend-load: ${error.stack || error}\n`);
  process.exit(1);
});
