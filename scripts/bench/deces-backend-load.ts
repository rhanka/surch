// deces-backend-load.ts — replay a deces-backend load corpus
// (scripts/matchid/gen-deces-backend-load.ts) against one engine and report
// latency per deces-backend form plus bulk-link throughput.
//
// Two phases, each preceded by one warm-up pass (latency-unmeasured, but
// its errors/timeouts still count toward validity — B1 fail-closed):
//   - search: every `_search` entry (q, advanced, ranges, sort, page,
//     scroll first page, /agg), shuffled with a fixed seed, at
//     --concurrency in-flight requests; latency p50/p95/p99/max per form;
//   - link: every `_msearch` chunk (exactly 50 rows each; any other chunk
//     size rejects the corpus before any request is sent) at
//     --link-concurrency envelopes in flight; throughput = offered rows /
//     wall time, plus per-chunk latency. Each envelope carries
//     ?max_concurrent_searches=<link-concurrency> (T2, see retarget).
// Scroll contexts opened by the scroll form are cleared right away; a
// failed clear counts as an error.
//
// Accounting (B1 gate): every entry handed to a phase is an offered
// request, counted at dispatch. The report carries offered/completed per
// phase (warm-up included) and is valid only when offered == completed
// everywhere, with zero errors, zero timeouts and zero scroll-clear
// failures in both warm-up and measured passes. A request exceeding
// --timeout-ms is aborted and counted as a timed-out error — never
// dropped, never left hanging. Nonempty pages (hits.hits non-empty) are
// reported per form and per phase, separately from offered/completed
// rows: an empty page is a legitimate result, except a link phase whose
// pages are ALL empty, which invalidates the run (empty/wrong index).
//
// Usage:
//   tsx scripts/bench/deces-backend-load.ts --url http://host:9200 \
//     --replay load.json --index deces_bench --out report.json \
//     [--concurrency 4] [--link-concurrency 2] [--rounds 1] \
//     [--timeout-ms 30000]
import { readFileSync, writeFileSync } from 'node:fs';
import { performance } from 'node:perf_hooks';

type Entry = { name: string; request: { method: string; path: string; body?: unknown; body_ndjson?: unknown[] } };

const args = new Map<string, string>();
for (let i = 2; i < process.argv.length; i += 2) args.set(process.argv[i].replace(/^--/, ''), process.argv[i + 1]);
const url = (args.get('url') || '').replace(/\/$/, '');
const replayPath = args.get('replay');
const out = args.get('out');
const index = args.get('index') || 'deces';
function positiveInt(name: string, fallback: number): number {
  const raw = args.get(name);
  if (raw === undefined) return fallback;
  if (!/^[0-9]+$/.test(raw) || Number(raw) < 1) {
    process.stderr.write(`deces-backend-load: --${name} must be a positive integer (got '${raw}')\n`);
    process.exit(2);
  }
  return Number(raw);
}
const concurrency = positiveInt('concurrency', 4);
const linkConcurrency = positiveInt('link-concurrency', 2);
const rounds = positiveInt('rounds', 1);
const timeoutMs = positiveInt('timeout-ms', 30000);
if (!url || !replayPath || !out) {
  process.stderr.write('usage: deces-backend-load.ts --url <URL> --replay <load.json> --out <report.json> [--index deces] [--concurrency 4] [--link-concurrency 2] [--rounds 1] [--timeout-ms 30000]\n');
  process.exit(2);
}

const replay = JSON.parse(readFileSync(replayPath, 'utf8')) as { requests: Entry[]; generator?: unknown };
// The corpus targets index `deces`; the campaign index may be named otherwise.
// T2 (B1 qualification, decision coordinated with matchID on 28/12): every
// link `_msearch` carries ?max_concurrent_searches=<link-concurrency> — the
// engine-side cap equals the offered in-flight count (1->1, 3->3, default
// 2->2), in warm-up and measured passes alike. The `_search` path is not
// concerned. The value actually used is journalized in the report
// (link_max_concurrent_searches, next to link_concurrency). Detection keys
// on the terminal pathname segment (…/_msearch): a `/_msearch` substring in
// a query value or a `/_msearch_extra` path never matches. The parameter is
// set with URLSearchParams.set — exact key, unique, always equal to
// linkConcurrency, other parameters preserved — and inserted into the query
// before any `#fragment`, so it actually reaches the server.
const retarget = (path: string) => {
  const base = path.replace(/^\/deces\//, `/${index}/`);
  const hashAt = base.indexOf('#');
  const fragment = hashAt >= 0 ? base.slice(hashAt) : '';
  const beforeFragment = hashAt >= 0 ? base.slice(0, hashAt) : base;
  const queryAt = beforeFragment.indexOf('?');
  const pathname = queryAt >= 0 ? beforeFragment.slice(0, queryAt) : beforeFragment;
  if (!pathname.endsWith('/_msearch')) return base;
  const params = new URLSearchParams(queryAt >= 0 ? beforeFragment.slice(queryAt + 1) : '');
  params.set('max_concurrent_searches', String(linkConcurrency));
  return `${pathname}?${params.toString()}${fragment}`;
};
const retargetLine = (line: unknown) =>
  line && typeof line === 'object' && 'index' in (line as Record<string, unknown>) ? { index } : line;

const form = (name: string) => name.replace(/#.*$/, '');
const searches = replay.requests.filter((e) => e.request.body !== undefined);
const links = replay.requests.filter((e) => e.request.body_ndjson !== undefined);

// Fail closed on a malformed corpus: an empty phase would report zeros
// and pass, and a link chunk that is not exactly 50 rows (100 NDJSON
// lines) means the backend mix was dropped or overlapped upstream.
if (searches.length === 0 || links.length === 0) {
  process.stderr.write(`deces-backend-load: corpus has ${searches.length} search and ${links.length} link entries; both phases must be non-empty\n`);
  process.exit(2);
}
for (const entry of links) {
  const lines = entry.request.body_ndjson!.length;
  if (lines % 2 !== 0 || lines / 2 !== 50) {
    process.stderr.write(`deces-backend-load: link chunk '${entry.name}' has ${lines / 2} rows (${lines} NDJSON lines); expected exactly 50 rows\n`);
    process.exit(2);
  }
}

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

type Sample = {
  form: string;
  ms: number;
  ok: boolean;
  status: number;
  timedOut: boolean;
  error: string | null;
  scrollClearError: boolean;
  pages: number;
  nonemptyPages: number;
};

const hitsOf = (value: unknown): unknown[] | null => {
  if (!value || typeof value !== 'object') return null;
  const hits = (value as Record<string, unknown>).hits as Record<string, unknown> | undefined;
  return hits && Array.isArray(hits.hits) ? (hits.hits as unknown[]) : null;
};

async function send(entry: Entry): Promise<Sample> {
  const t0 = performance.now();
  const elapsed = () => performance.now() - t0;
  let status = 0;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  const base = { form: form(entry.name), status: 0, timedOut: false, error: null as string | null, scrollClearError: false, pages: 0, nonemptyPages: 0 };
  try {
    const isNdjson = entry.request.body_ndjson !== undefined;
    const body = isNdjson
      ? entry.request.body_ndjson!.map((line) => JSON.stringify(retargetLine(line))).join('\n') + '\n'
      : JSON.stringify(entry.request.body);
    const response = await fetch(url + retarget(entry.request.path), {
      method: entry.request.method,
      headers: { 'content-type': isNdjson ? 'application/x-ndjson' : 'application/json' },
      body,
      signal: controller.signal,
    });
    status = response.status;
    let json: Record<string, unknown>;
    try {
      json = (await response.json()) as Record<string, unknown>;
    } catch {
      if (controller.signal.aborted) throw new Error('timeout');
      return { ...base, ms: elapsed(), ok: false, status, error: 'invalid_json' };
    }
    let ok = response.ok;
    let error: string | null = ok ? null : 'http_status';
    let pages = 0;
    let nonemptyPages = 0;
    if (isNdjson) {
      const responses = json.responses;
      if (!Array.isArray(responses)) {
        ok = false;
        error = 'malformed_msearch';
      } else {
        pages = responses.length;
        for (const item of responses as Record<string, unknown>[]) {
          if (item && item.error) {
            ok = false;
            error = 'msearch_item_error';
          }
          const hits = hitsOf(item);
          if (hits === null) {
            ok = false;
            if (error === null) error = 'malformed_msearch_item';
          } else if (hits.length > 0) {
            nonemptyPages += 1;
          }
        }
      }
    } else {
      const hits = hitsOf(json);
      if (hits === null) {
        // Aggregations and other size-0 shapes still carry hits.hits in
        // ES responses; a missing array means a malformed/foreign body.
        ok = false;
        if (error === null) error = 'malformed_search';
      } else {
        pages = 1;
        if (hits.length > 0) nonemptyPages = 1;
      }
    }
    const scrollId = json._scroll_id;
    const ms = elapsed();
    let scrollClearError = false;
    if (typeof scrollId === 'string') {
      const clearController = new AbortController();
      const clearTimer = setTimeout(() => clearController.abort(), Math.min(timeoutMs, 10000));
      try {
        const cleared = await fetch(`${url}/_search/scroll`, {
          method: 'DELETE',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ scroll_id: scrollId }),
          signal: clearController.signal,
        });
        scrollClearError = !cleared.ok;
      } catch {
        scrollClearError = true;
      } finally {
        clearTimeout(clearTimer);
      }
    }
    return { ...base, ms, ok, status, error, scrollClearError, pages, nonemptyPages };
  } catch {
    const timedOut = controller.signal.aborted;
    return { ...base, ms: elapsed(), ok: false, status, timedOut, error: timedOut ? 'timeout' : 'network' };
  } finally {
    clearTimeout(timer);
  }
}

async function run(
  entries: Entry[],
  inflight: number,
): Promise<{ samples: Sample[]; wallMs: number; offered: number; completed: number }> {
  const samples: Sample[] = [];
  let next = 0;
  let offered = 0;
  const t0 = performance.now();
  const worker = async () => {
    while (next < entries.length) {
      const entry = entries[next];
      next += 1;
      offered += 1;
      samples.push(await send(entry));
    }
  };
  await Promise.all(Array.from({ length: Math.max(1, inflight) }, worker));
  return { samples, wallMs: performance.now() - t0, offered, completed: samples.length };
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
    const pages = list.reduce((n, s) => n + s.pages, 0);
    const nonempty = list.reduce((n, s) => n + s.nonemptyPages, 0);
    return {
      count: list.length,
      errors: list.filter((s) => !s.ok).length,
      timeouts: list.filter((s) => s.timedOut).length,
      scroll_clear_errors: list.filter((s) => s.scrollClearError).length,
      pages,
      nonempty_pages: nonempty,
      empty_pages: pages - nonempty,
      p50_ms: round(percentile(ms, 50)),
      p95_ms: round(percentile(ms, 95)),
      p99_ms: round(percentile(ms, 99)),
      max_ms: round(ms.length ? ms[ms.length - 1] : null),
    };
  };
  for (const [name, list] of [...byForm.entries()].sort()) forms[name] = stats(list);
  return { all: stats(samples), forms };
}

type PhaseAccounting = { offered: number; completed: number; errors: number; timeouts: number; scroll_clear_errors: number };
const account = (samples: Sample[], offered: number): PhaseAccounting => ({
  offered,
  completed: samples.length,
  errors: samples.filter((s) => !s.ok).length,
  timeouts: samples.filter((s) => s.timedOut).length,
  scroll_clear_errors: samples.filter((s) => s.scrollClearError).length,
});
const phaseClean = (a: PhaseAccounting) =>
  a.offered === a.completed && a.errors === 0 && a.timeouts === 0 && a.scroll_clear_errors === 0;

async function main() {
  const searchOrder = shuffled(searches);
  const warmSearch = await run(searchOrder, concurrency); // warm-up: latency unmeasured, validity counted
  const warmSearchAccount = account(warmSearch.samples, warmSearch.offered);
  const searchSamples: Sample[] = [];
  let searchWall = 0;
  let searchOffered = 0;
  for (let r = 0; r < rounds; r += 1) {
    const { samples, wallMs, offered } = await run(searchOrder, concurrency);
    searchSamples.push(...samples);
    searchOffered += offered;
    searchWall += wallMs;
  }

  const warmLink = await run(links, linkConcurrency); // warm-up, same rule
  const warmLinkAccount = account(warmLink.samples, warmLink.offered);
  const linkSamples: Sample[] = [];
  let linkWall = 0;
  let linkRows = 0;
  let linkOffered = 0;
  for (let r = 0; r < rounds; r += 1) {
    const { samples, wallMs, offered } = await run(links, linkConcurrency);
    linkSamples.push(...samples);
    linkOffered += offered;
    linkWall += wallMs;
    linkRows += links.reduce((n, e) => n + e.request.body_ndjson!.length / 2, 0);
  }

  const searchSummary = summarize(searchSamples);
  const linkSummary = summarize(linkSamples);
  const linkPages = linkSummary.all.pages as number;
  const linkNonempty = linkSummary.all.nonempty_pages as number;
  const linkAllEmpty = linkPages > 0 && linkNonempty === 0;
  const valid =
    phaseClean(warmSearchAccount) &&
    phaseClean(warmLinkAccount) &&
    phaseClean(account(searchSamples, searchOffered)) &&
    phaseClean(account(linkSamples, linkOffered)) &&
    !linkAllEmpty;

  const report = {
    schema: 'surch.bench.deces_backend_load.v1',
    generated_at: new Date().toISOString(),
    url,
    index,
    replay: replayPath,
    generator: replay.generator ?? null,
    concurrency,
    link_concurrency: linkConcurrency,
    link_max_concurrent_searches: linkConcurrency,
    rounds,
    timeout_ms: timeoutMs,
    valid,
    verdict: valid ? 'pass' : 'fail',
    warmup: { search: warmSearchAccount, link: warmLinkAccount },
    search: {
      wall_ms: round(searchWall),
      offered: searchOffered,
      completed: searchSamples.length,
      qps: round((searchSamples.length * 1000) / Math.max(searchWall, 1)),
      ...searchSummary,
    },
    link: {
      wall_ms: round(linkWall),
      offered: linkOffered,
      completed: linkSamples.length,
      rows: linkRows,
      completed_rows: linkSamples.filter((s) => s.ok).length * 50,
      rows_per_s: round((linkRows * 1000) / Math.max(linkWall, 1)),
      ...linkSummary,
    },
  };
  writeFileSync(out!, JSON.stringify(report, null, 2) + '\n');
  const errors = (report.search.all.errors as number) + (report.link.all.errors as number);
  const timeouts =
    (report.search.all.timeouts as number) +
    (report.link.all.timeouts as number) +
    warmSearchAccount.timeouts +
    warmLinkAccount.timeouts;
  process.stderr.write(
    `deces-backend-load: ${valid ? 'valid' : 'INVALID'} search p95 ${report.search.all.p95_ms} ms over ${report.search.all.count}` +
      ` (offered ${searchOffered}), link ${report.link.rows_per_s} rows/s, errors ${errors}, timeouts ${timeouts}, ` +
      `link nonempty pages ${linkNonempty}/${linkPages}\n`,
  );
  process.exit(valid ? 0 : 1);
}

main().catch((error) => {
  process.stderr.write(`deces-backend-load: ${error.stack || error}\n`);
  process.exit(1);
});
