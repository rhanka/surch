// deces-backend-forms.ts — the deces-backend request forms shared by the
// frozen parity corpus (gen-deces-backend-replay.ts) and the load corpus
// (gen-deces-backend-load.ts). Every body is produced by matchID's own
// `buildRequest` / `RequestInput` (loaded from MATCHID_BACKEND_SRC), so the
// shapes follow deces-backend when regenerated.
import { resolve } from 'node:path';
import { execFileSync } from 'node:child_process';

export interface Doc {
  NOM: string; PRENOMS: string; SEXE: string; DATE_NAISSANCE: string;
  COMMUNE_NAISSANCE?: string; DATE_DECES?: string;
}

export type Entry = {
  name: string;
  request: { method: string; path: string; body?: unknown; body_ndjson?: unknown[] };
};

export const INDEX = 'deces';
export const SEEDS_PER_SET = 12;
export const LINK_ROWS = 50;

export function loadBackend(src: string | undefined) {
  if (!src) {
    process.stderr.write('MATCHID_BACKEND_SRC must point to packages/deces-backend/src\n');
    process.exit(2);
  }
  // eslint-disable-next-line @typescript-eslint/no-var-requires
  const { buildRequest } = require(resolve(src, 'buildRequest.ts'));
  // eslint-disable-next-line @typescript-eslint/no-var-requires
  const { RequestInput } = require(resolve(src, 'models/requestInput.ts'));
  let commit = 'unknown';
  try {
    commit = execFileSync('git', ['-C', resolve(src), 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  } catch {
    // not a git checkout: keep `unknown`
  }
  return { buildRequest, RequestInput, commit };
}

/** A seed usable by every form: full name and a full, non-zero birth date. */
export const isSeed = (d: Doc) =>
  Boolean(d.NOM && d.PRENOMS && /^\d{8}$/.test(d.DATE_NAISSANCE) && !d.DATE_NAISSANCE.includes('00'));

/** A row usable by the link form. */
export const isLinkRow = (d: Doc) => Boolean(d.NOM && d.PRENOMS && /^\d{8}$/.test(d.DATE_NAISSANCE));

const ddmmyyyy = (yyyymmdd: string) => `${yyyymmdd.slice(6, 8)}/${yyyymmdd.slice(4, 6)}/${yyyymmdd.slice(0, 4)}`;
const first = (prenoms: string) => prenoms.split(/\s+/)[0];
// One adjacent transposition: what fuzzy / Damerau must absorb.
const typo = (s: string) => (s.length < 4 ? s : s.slice(0, 1) + s[2] + s[1] + s.slice(3));

/**
 * One set of every deces-backend form: 16 `_search` bodies from 12 seeds
 * and one `_msearch` link chunk from 50 rows. `suffix` is appended to each
 * entry name (`''` for the frozen corpus, `#k` for load variants).
 */
export function buildFormSet(
  backend: ReturnType<typeof loadBackend>,
  seeds: Doc[],
  linkRows: Doc[],
  suffix: string,
): Entry[] {
  const { buildRequest, RequestInput } = backend;
  const entries: Entry[] = [];
  const search = (name: string, params: Record<string, unknown>, path = `/${INDEX}/_search`) => {
    const input = new RequestInput(params);
    if (input.errors && input.errors.length) throw new Error(`${name}: ${input.errors.join('; ')}`);
    entries.push({ name: name + suffix, request: { method: 'POST', path, body: buildRequest(input) } });
  };

  const [s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11] = seeds;

  // GET/POST /search — simple (`q`) form, min_score 5.
  search('q_name', { q: `${first(s0.PRENOMS)} ${s0.NOM}` });
  search('q_name_birthdate', { q: `${first(s1.PRENOMS)} ${s1.NOM} ${ddmmyyyy(s1.DATE_NAISSANCE)}` });
  search('q_name_typo', { q: `${first(s2.PRENOMS)} ${typo(s2.NOM)}` });
  search('q_last_name_only', { q: s3.NOM });

  // Advanced form (fuzzy on by default in requestInput.ts).
  search('adv_name', { firstName: first(s4.PRENOMS), lastName: s4.NOM });
  search('adv_name_no_fuzzy', { firstName: first(s4.PRENOMS), lastName: s4.NOM, fuzzy: 'false' });
  search('adv_name_typo', { firstName: first(s5.PRENOMS), lastName: typo(s5.NOM) });
  search('adv_name_birthdate', { firstName: first(s6.PRENOMS), lastName: s6.NOM, birthDate: ddmmyyyy(s6.DATE_NAISSANCE) });
  search('adv_last_birthdate_range', { lastName: s7.NOM, birthDate: '01/01/1920-31/12/1940' });
  search('adv_last_birth_year', { lastName: s7.NOM, birthDate: s7.DATE_NAISSANCE.slice(0, 4) });
  search('adv_name_birthcity_sex', {
    firstName: first(s8.PRENOMS), lastName: s8.NOM, birthCity: s8.COMMUNE_NAISSANCE, sex: s8.SEXE,
  });
  search('adv_last_sort_birthdate', { lastName: s9.NOM, sort: [{ birthDate: 'asc' }] });
  search('adv_last_page2', { lastName: s9.NOM, size: 10, page: 2 });
  search('adv_last_scroll_first_page', { lastName: s10.NOM, scroll: '1m', size: 100 }, `/${INDEX}/_search?scroll=1m`);

  // GET/POST /agg — size 0 with aggregations.
  search('agg_last_sex_birthdate', { lastName: s11.NOM, size: 0, aggs: ['sex', 'birthDate'] });
  search('agg_q_departments', { q: s3.NOM, size: 0, aggs: ['birthDepartment', 'deathDepartment', 'deathAge'] });

  // Bulk link (/search/csv): one `_msearch` chunk of 50 rows (default
  // chunkSize), default block {scope: [name, birthDate], minimum_match: 1,
  // should: true}, dates in the default JJ/MM/AAAA format; one row in five
  // carries a typo in the last name.
  const block = { scope: ['name', 'birthDate'], minimum_match: 1, should: true };
  const msearch: unknown[] = [];
  linkRows.forEach((d, i) => {
    const lastName = i % 5 === 4 ? typo(d.NOM) : d.NOM;
    const row = { firstName: first(d.PRENOMS), lastName, birthDate: ddmmyyyy(d.DATE_NAISSANCE), block };
    msearch.push({ index: INDEX });
    msearch.push(buildRequest(new RequestInput({ ...row, dateFormat: 'dd/MM/yyyy' })));
  });
  entries.push({ name: 'bulk_link_chunk_50' + suffix, request: { method: 'POST', path: '/_msearch', body_ndjson: msearch } });
  return entries;
}
