// enrich-deces-slice.ts — add the deces-dataprep derived fields that
// deces-backend queries to the public INSEE slice used by b1_oracle.
//
// The raw slice (`slice-10000.ndjson.gz`) carries the INSEE columns only;
// deces-backend queries PRENOMS_NOM, PRENOM_NOM, PRENOM, DATE_*_NORM,
// AGE_DECES, DEPARTEMENT_* and UID, which matchID's dataprep derives
// (`packages/deces-dataprep/projects/deces-dataprep/recipes/deces_dataprep.yml`).
// This script reproduces the derivations that do not need matchID's
// reference tables:
//   - PRENOM            = first PRENOMS token                (recipe l.63)
//   - PRENOMS_NOM       = lower(PRENOMS + ' ' + NOM)         (recipe l.72-73)
//   - PRENOM_NOM        = lower(PRENOM + ' ' + NOM)          (recipe l.74-75)
//   - DATE_*_NORM       = the date when it is a valid calendar date
//                         (the recipe also repairs invalid dates; those
//                         documents get no *_NORM field here)
//   - AGE_DECES         = whole years between the two NORM dates when
//                         DATE_DECES > DATE_NAISSANCE           (recipe l.99)
//   - CODE_INSEE_DECES  = COMMUNE_DECES (the slice stores the code there)
//   - DEPARTEMENT_*     = INSEE code prefix (3 chars for 97x, none for 99x
//                         abroad); the recipe reads it from the commune table
//   - UID               = the document `_id`
// Commune names, postal codes, countries and geopoints need the reference
// tables and stay absent. Engine parity only needs both engines to index
// the same documents; this is not a copy of the dataprep output.
//
// Usage (repo root):
//   tsx scripts/matchid/enrich-deces-slice.ts \
//     tests/matchid_compat/deces/slice-10000.ndjson.gz \
//     tests/matchid_compat/deces/slice-10000-backend.ndjson.gz
import { readFileSync, writeFileSync } from 'node:fs';
import { gunzipSync, gzipSync } from 'node:zlib';

const [input, output] = process.argv.slice(2);
if (!input || !output) {
  process.stderr.write('usage: enrich-deces-slice.ts <slice.ndjson.gz> <out.ndjson.gz>\n');
  process.exit(2);
}

const validDate = (s: unknown): s is string => {
  if (typeof s !== 'string' || !/^\d{8}$/.test(s)) return false;
  const y = Number(s.slice(0, 4));
  const m = Number(s.slice(4, 6));
  const d = Number(s.slice(6, 8));
  if (y < 1800 || m < 1 || m > 12 || d < 1) return false;
  return d <= new Date(Date.UTC(y, m, 0)).getUTCDate();
};

const wholeYears = (from: string, to: string): number => {
  const age = Number(to.slice(0, 4)) - Number(from.slice(0, 4));
  return to.slice(4) < from.slice(4) ? age - 1 : age;
};

const departement = (code: unknown): string | undefined => {
  if (typeof code !== 'string' || !/^[0-9][0-9AB][0-9]{3}$/.test(code)) return undefined;
  if (code.startsWith('99')) return undefined;
  return code.startsWith('97') || code.startsWith('98') ? code.slice(0, 3) : code.slice(0, 2);
};

const lines = gunzipSync(readFileSync(input)).toString('utf8').split('\n');
const out: string[] = [];
let id: string | undefined;
let docs = 0;
for (const line of lines) {
  if (!line) continue;
  const value = JSON.parse(line);
  if (value.index) {
    id = value.index._id;
    out.push(line);
    continue;
  }
  const doc: Record<string, unknown> = { ...value };
  const prenoms = typeof doc.PRENOMS === 'string' ? doc.PRENOMS : '';
  const nom = typeof doc.NOM === 'string' ? doc.NOM : '';
  const prenom = prenoms.split(/\s+/)[0] || '';
  doc.PRENOM = prenom;
  doc.PRENOMS_NOM = `${prenoms} ${nom}`.toLowerCase();
  doc.PRENOM_NOM = `${prenom} ${nom}`.toLowerCase();
  if (validDate(doc.DATE_NAISSANCE)) doc.DATE_NAISSANCE_NORM = doc.DATE_NAISSANCE;
  if (validDate(doc.DATE_DECES)) doc.DATE_DECES_NORM = doc.DATE_DECES;
  if (
    validDate(doc.DATE_NAISSANCE) && validDate(doc.DATE_DECES) &&
    (doc.DATE_DECES as string) > (doc.DATE_NAISSANCE as string)
  ) {
    doc.AGE_DECES = wholeYears(doc.DATE_NAISSANCE as string, doc.DATE_DECES as string);
  }
  if (typeof doc.COMMUNE_DECES === 'string' && /^[0-9][0-9AB][0-9]{3}$/.test(doc.COMMUNE_DECES)) {
    doc.CODE_INSEE_DECES = doc.COMMUNE_DECES;
  }
  const depN = departement(doc.CODE_INSEE_NAISSANCE);
  if (depN) doc.DEPARTEMENT_NAISSANCE = depN;
  const depD = departement(doc.CODE_INSEE_DECES);
  if (depD) doc.DEPARTEMENT_DECES = depD;
  if (id) doc.UID = id;
  out.push(JSON.stringify(doc));
  docs += 1;
  id = undefined;
}

// gzip header mtime is 0 in Node's gzipSync: the output is reproducible.
writeFileSync(output, gzipSync(Buffer.from(out.join('\n') + '\n', 'utf8'), { level: 9 }));
process.stderr.write(`enrich-deces-slice: ${docs} documents -> ${output}\n`);
