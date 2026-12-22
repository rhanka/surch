// bulk-acceptance-load.ts — HTTP client of the server cells of
// bulk-acceptance.ts: synthetic deces documents (no real data), `_bulk` loads
// from forked processes, searches whose pages are checked.
//
// The load runs outside the server so that the RSS read is the server's alone;
// bulk_bench keeps its whole corpus in the process it measures.
import { fork } from 'node:child_process';
import { Agent, request } from 'node:http';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';

export const BATCH = 500;
/** Duplicates of each batch but the first: 5 permille, as the 29.4 M cell. */
export const DUPS_PER_BATCH = Math.floor((BATCH * 5) / 1000);

const LAST = ['MARTIN', 'BERNARD-DUPONT', 'D’ALEMBERT', 'L’HÉRITIER', 'SAINT-JEAN', 'DE LA FONTAINE', 'LEFÈVRE', 'MÉTAYER-BOULANGER', 'CHEVALIER', 'GAILLARD-MOREAU', 'ROUSSEAU', 'PERRIN-BLANC'];
const FIRST = ['JEAN-PIERRE', 'MARIE-CLAIRE', 'FRANÇOIS-XAVIER', 'ANNE-SOPHIE', 'JACQUES', 'HÉLÈNE', 'ÉTIENNE', 'CÉLINE-LOUISE', 'NICOLAS', 'CHARLOTTE', 'ANDRÉ', 'STÉPHANIE'];
const COMMUNES = [
  ['SAINT-ÉTIENNE', '42218', '42000', '42'], ['L’HAŸ-LES-ROSES', '94038', '94240', '94'], ['AIX-EN-PROVENCE', '13001', '13100', '13'],
  ['CLERMONT-FERRAND', '63113', '63000', '63'], ['PARIS 15E ARRONDISSEMENT', '75115', '75015', '75'], ['LYON 3E ARRONDISSEMENT', '69383', '69003', '69'],
  ['MARSEILLE 8E ARRONDISSEMENT', '13208', '13008', '13'], ['BORDEAUX', '33063', '33000', '33'], ['LILLE', '59350', '59000', '59'], ['STRASBOURG', '67482', '67000', '67'],
];

/** mulberry32: the same documents for both builds. */
export function rng(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return (t ^ (t >>> 14)) >>> 0;
  };
}

const two = (n: number) => String(n).padStart(2, '0');

function docJson(seq: number, uid: string, next: () => number): string {
  const nom = LAST[next() % LAST.length];
  const p1 = FIRST[next() % FIRST.length];
  const p2 = FIRST[next() % FIRST.length];
  const [cn, inseeN, cpN, deptN] = COMMUNES[next() % COMMUNES.length];
  const [cd, inseeD, cpD, deptD] = COMMUNES[next() % COMMUNES.length];
  const birth = 1910 + (seq % 70);
  const death = 1985 + (seq % 40);
  const dateN = `${birth}${two(1 + (seq % 12))}${two(1 + (Math.floor(seq / 12) % 28))}`;
  const dateD = `${death}${two(1 + ((seq * 7) % 12))}${two(1 + ((seq * 3) % 28))}`;
  const latN = (42 + (seq % 900) / 100).toFixed(2);
  const lonN = (-4 + (Math.floor(seq / 7) % 800) / 100).toFixed(2);
  const latD = (43 + (Math.floor(seq / 3) % 700) / 100).toFixed(2);
  const lonD = (1 + (Math.floor(seq / 11) % 600) / 100).toFixed(2);
  return `{"UID":"${uid}","SOURCE":"synthetic","SOURCE_LINE":${seq},"NOM":"${nom}","PRENOM":"${p1}","PRENOMS":["${p1}","${p2}"],"PRENOM_NOM":"${p1} ${nom}","PRENOMS_NOM":"${p1} ${p2} ${nom}","SEXE":"${seq % 2 === 0 ? 'M' : 'F'}","DATE_NAISSANCE":"${dateN}","DATE_NAISSANCE_NORM":"${dateN}","COMMUNE_NAISSANCE":"${cn}","CODE_INSEE_NAISSANCE":"${inseeN}","CODE_POSTAL_NAISSANCE":"${cpN}","DEPARTEMENT_NAISSANCE":"${deptN}","PAYS_NAISSANCE":"FRANCE","DATE_DECES":"${dateD}","DATE_DECES_NORM":"${dateD}","AGE_DECES":${death - birth},"COMMUNE_DECES":"${cd}","CODE_INSEE_DECES":"${inseeD}","CODE_POSTAL_DECES":"${cpD}","DEPARTEMENT_DECES":"${deptD}","PAYS_DECES":"FRANCE","CODE_INSEE_NAISSANCE_HISTORIQUE":"${inseeN}","GEOPOINT_NAISSANCE":"${latN},${lonN}","CODE_INSEE_DECES_HISTORIQUE":"${inseeD}","GEOPOINT_DECES":{"lat":${latD},"lon":${lonD}}}`;
}

/**
 * Batch `b` of a load that starts at batch `first`. The first documents of a
 * batch take the id of a document that an earlier batch writes under its own
 * id, so the final count does not depend on the order of the writers.
 */
export function batchBody(index: string, b: number, docs: number, first = 0): string {
  const next = rng(0xdece5eed ^ b);
  const start = b * BATCH;
  const end = Math.min(start + BATCH, docs);
  const dups = b > first && end - start === BATCH ? DUPS_PER_BATCH : 0;
  let body = '';
  for (let seq = start; seq < end; seq += 1) {
    const local = seq - start;
    const id = local < dups ? (first + (next() % (b - first))) * BATCH + DUPS_PER_BATCH + (next() % (BATCH - DUPS_PER_BATCH)) : seq;
    const uid = `syn-${String(id).padStart(9, '0')}`;
    body += `{"index":{"_index":"${index}","_id":"${uid}"}}\n${docJson(seq, uid, next)}\n`;
  }
  return body;
}

/** One small batch for one of many indices, as G4 of bulk_bench. */
export function smallBody(index: string, round: number, docs: number): string {
  const next = rng(0x64000001 ^ round);
  let body = '';
  for (let seq = round * docs; seq < (round + 1) * docs; seq += 1) {
    const uid = `syn-${String(seq).padStart(9, '0')}`;
    body += `{"index":{"_index":"${index}","_id":"${uid}"}}\n${docJson(seq, uid, next)}\n`;
  }
  return body;
}

/** Live documents once batches [first, docs / BATCH) are written. */
export function expectedCount(docs: number, first = 0): number {
  const full = Math.floor(docs / BATCH) - first;
  return docs - first * BATCH - Math.max(0, full - 1) * DUPS_PER_BATCH;
}

// ---------------------------------------------------------------------------
// HTTP

export type Answer = { status: number; body: string };
export class TimedOut extends Error {}

export class Client {
  private agent: Agent;
  private port: number;
  constructor(port: number, sockets: number) {
    this.port = port;
    this.agent = new Agent({ keepAlive: true, maxSockets: sockets });
  }

  send(method: string, path: string, body = '', timeoutMs = 60_000, type = 'application/json'): Promise<Answer> {
    return new Promise((resolve, reject) => {
      const payload = Buffer.from(body);
      const req = request(
        { host: '127.0.0.1', port: this.port, method, path, agent: this.agent, headers: { 'content-type': type, 'content-length': payload.length } },
        (res) => {
          const chunks: Buffer[] = [];
          res.on('data', (chunk: Buffer) => chunks.push(chunk));
          res.on('error', fail);
          res.on('end', () => {
            clearTimeout(timer);
            resolve({ status: res.statusCode ?? 0, body: Buffer.concat(chunks).toString('utf8') });
          });
        },
      );
      const fail = (error: Error) => {
        clearTimeout(timer);
        reject(error);
      };
      // Over the whole exchange: a socket timeout starts again at each byte.
      const timer = setTimeout(() => req.destroy(new TimedOut(`${method} ${path}: no answer in ${timeoutMs} ms`)), timeoutMs);
      req.on('error', fail);
      req.end(payload);
    });
  }

  /** The answer of a request that has to succeed. */
  async must(method: string, path: string, body = '', timeoutMs = 60_000): Promise<string> {
    const answer = await this.send(method, path, body, timeoutMs);
    if (answer.status < 200 || answer.status > 299) throw new Error(`${method} ${path}: HTTP ${answer.status} ${answer.body.slice(0, 200)}`);
    return answer.body;
  }

  async count(index: string): Promise<number> {
    const count = (JSON.parse(await this.must('GET', `/${index}/_count`)) as { count?: unknown }).count;
    if (typeof count !== 'number') throw new Error(`/${index}/_count: no count`);
    return count;
  }

  close(): void {
    this.agent.destroy();
  }
}

export const bulkAccepted = (answer: Answer) => answer.status >= 200 && answer.status < 300 && /"errors"\s*:\s*false/.test(answer.body);

// ---------------------------------------------------------------------------
// Load

export type LoadJob = { port: number; index: string; docs: number; first: number; connections: number; timeoutMs: number };
export type LoadReport = { failed: number; timedOut: number; batches: number; maxMs: number };
type WorkerJob = LoadJob & { offset: number; stride: number };

/** Connections `offset, offset + stride, …` of a load, each a closed loop. */
async function runWorker(job: WorkerJob): Promise<LoadReport> {
  const report: LoadReport = { failed: 0, timedOut: 0, batches: 0, maxMs: 0 };
  const total = Math.ceil(job.docs / BATCH);
  const client = new Client(job.port, job.connections);
  const connection = async (c: number) => {
    for (let b = job.first + c; b < total; b += job.connections) {
      const body = batchBody(job.index, b, job.docs, job.first);
      const started = performance.now();
      try {
        if (!bulkAccepted(await client.send('POST', '/_bulk', body, job.timeoutMs, 'application/x-ndjson'))) report.failed += 1;
      } catch (error) {
        if (error instanceof TimedOut) report.timedOut += 1;
        else report.failed += 1;
      }
      report.maxMs = Math.max(report.maxMs, performance.now() - started);
      report.batches += 1;
      // One refused batch already makes the cell invalid.
      if (report.failed + report.timedOut > 0) return;
    }
  };
  const mine: Promise<void>[] = [];
  for (let c = job.offset; c < job.connections; c += job.stride) mine.push(connection(c));
  await Promise.all(mine);
  client.close();
  return report;
}

/** Write batches [first, docs / BATCH) from several processes. */
export async function runLoad(job: LoadJob, processes: number): Promise<LoadReport> {
  const stride = Math.max(1, Math.min(processes, job.connections));
  const reports = await Promise.all(
    Array.from({ length: stride }, (_, offset) => new Promise<LoadReport>((resolve, reject) => {
      const child = fork(fileURLToPath(import.meta.url), ['load-worker'], { stdio: ['ignore', 'ignore', 'inherit', 'ipc'] });
      let report: LoadReport | undefined;
      child.on('message', (message) => { report = message as LoadReport; });
      child.on('error', reject);
      child.on('exit', (code) => (code === 0 && report ? resolve(report) : reject(new Error(`load process ended with ${code} and no report`))));
      child.send({ ...job, offset, stride } satisfies WorkerJob);
    })),
  );
  const sum = (key: 'failed' | 'timedOut' | 'batches') => reports.reduce((n, r) => n + r[key], 0);
  const report = { failed: sum('failed'), timedOut: sum('timedOut'), batches: sum('batches'), maxMs: Math.max(...reports.map((r) => r.maxMs)) };
  const wanted = Math.ceil(job.docs / BATCH) - job.first;
  if (report.failed + report.timedOut === 0 && report.batches !== wanted) throw new Error(`${report.batches} batches sent, expected ${wanted}`);
  return report;
}

// ---------------------------------------------------------------------------
// Searches

/** The queries of G1 in bulk_bench. Each one matches the corpus. */
export const QUERIES = [
  { query: { term: { CODE_POSTAL_NAISSANCE: '42000' } }, size: 10 },
  { query: { match: { NOM: 'MARTIN' } }, size: 10 },
  { query: { prefix: { DATE_NAISSANCE: '1950' } }, size: 10 },
  { query: { fuzzy: { NOM: { value: 'MARTN', fuzziness: 1 } } }, size: 10 },
  { size: 0, aggs: { depts: { terms: { field: 'DEPARTEMENT_NAISSANCE', size: 10 } } } },
].map((q) => JSON.stringify(q));

/** Whether a page carries what was asked: hits, or buckets for a size of 0. */
export function pageHasContent(body: string): boolean {
  try {
    const page = JSON.parse(body) as { timed_out?: unknown; hits?: { hits?: unknown[] }; aggregations?: { depts?: { buckets?: unknown[] } } };
    if (page.timed_out === true) return false;
    return (page.hits?.hits?.length ?? 0) > 0 || (page.aggregations?.depts?.buckets?.length ?? 0) > 0;
  } catch {
    return false;
  }
}

export type SearchReport = { lats: number[]; empty: number; failed: number; timedOut: number };

/** `searchers` closed loops until `stop()`; at least one search each. */
export async function runSearches(port: number, index: string, searchers: number, stop: () => boolean, timeoutMs = 10_000): Promise<SearchReport> {
  const client = new Client(port, searchers);
  const report: SearchReport = { lats: [], empty: 0, failed: 0, timedOut: 0 };
  const loop = async (s: number) => {
    let q = s;
    do {
      const started = performance.now();
      try {
        const answer = await client.send('POST', `/${index}/_search?request_cache=false`, QUERIES[q % QUERIES.length], timeoutMs);
        if (answer.status !== 200) report.failed += 1;
        else if (!pageHasContent(answer.body)) report.empty += 1;
        report.lats.push(performance.now() - started);
      } catch (error) {
        if (error instanceof TimedOut) report.timedOut += 1;
        else report.failed += 1;
      }
      q += 1;
    } while (!stop() && report.failed + report.timedOut === 0);
  };
  await Promise.all(Array.from({ length: searchers }, (_, s) => loop(s)));
  client.close();
  return report;
}

export function percentile(values: number[], p: number): number | null {
  if (values.length === 0) return null;
  const sorted = Float64Array.from(values).sort();
  return sorted[Math.min(sorted.length - 1, Math.ceil(sorted.length * p) - 1)];
}

if (process.argv[2] === 'load-worker' && process.send) {
  // The harness is gone: nobody is left to read the report.
  process.on('disconnect', () => process.exit(0));
  process.once('message', (job) => {
    runWorker(job as WorkerJob).then(
      (report) => process.send!(report, () => process.disconnect()),
      (error) => {
        console.error(error);
        process.exit(1);
      },
    );
  });
}
