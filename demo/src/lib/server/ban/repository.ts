import { existsSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { gunzipSync } from 'node:zlib';
import type { BanDatasetSummary, BanDocument, BanSourceProfile } from '#lib/types.ts';
import { getBanTinyFixture } from '../fixture';
import { parseBanCsvText } from './csv';
import {
  DEFAULT_BAN_SUGGESTIONS,
  MAX_BAN_SUGGESTIONS,
  MAX_EXTERNAL_BAN_ROWS,
  type BanRepositoryEnv
} from './schema';
import { BAN_CSV_DIRECTORY_URL, BAN_DOWNLOAD_PROFILES } from './sources';

export type SuggestRequest = {
  query: string;
  limit?: number;
};

export type BanRepository = {
  summary: () => BanDatasetSummary;
  sourceProfile: () => BanSourceProfile;
  documents: () => BanDocument[];
  suggest: (request: SuggestRequest) => BanDocument[];
  hydrate: (ids: string[]) => BanDocument[];
};

type RepositoryCache = {
  key: string;
  repository: BanRepository;
};

let csvRepositoryCache: RepositoryCache | null = null;
let tinyRepositoryCache: BanRepository | null = null;

export async function createBanRepository(
  env: BanRepositoryEnv = process.env
): Promise<BanRepository> {
  const csvPath = resolveBanCsvPath(env);
  if (!csvPath) {
    return createTinyRepository();
  }

  if (!existsSync(csvPath)) {
    throw new Error(`BAN_CSV_PATH does not exist: ${csvPath}`);
  }

  const limit = parseLimit(env.BAN_SAMPLE_LIMIT);
  const cacheKey = repositoryCacheKey(csvPath, limit);
  if (csvRepositoryCache?.key === cacheKey) {
    return csvRepositoryCache.repository;
  }

  const raw = readFileSync(csvPath);
  const csv = csvPath.endsWith('.gz') ? gunzipSync(raw).toString('utf8') : raw.toString('utf8');
  const documents = await parseBanCsvText(csv, { sourceName: csvPath, limit });

  const repository = createInMemoryBanRepository({
    documents,
    source: {
      kind: 'csv',
      name: fileName(csvPath),
      offline: false,
      bounded: documents.length >= limit,
      path: csvPath,
      officialUrl: inferOfficialUrl(csvPath)
    }
  });
  csvRepositoryCache = { key: cacheKey, repository };

  return repository;
}

function resolveBanCsvPath(env: BanRepositoryEnv): string | null {
  if (env.BAN_CSV_PATH) {
    return env.BAN_CSV_PATH;
  }

  const dataDir = env.BAN_DATA_DIR?.trim() || 'data/ban';
  const candidates = [BAN_DOWNLOAD_PROFILES.france, BAN_DOWNLOAD_PROFILES.paris];
  for (const profile of candidates) {
    const candidate = join(dataDir, profile.fileName);
    if (existsSync(candidate)) {
      return candidate;
    }
  }

  return null;
}

export function createInMemoryBanRepository(input: {
  documents: BanDocument[];
  source: BanSourceProfile;
}): BanRepository {
  const byId = new Map(input.documents.map((document) => [document.id, document]));

  return {
    summary: () => ({
      name: input.source.name,
      documentCount: input.documents.length,
      officialSource: BAN_CSV_DIRECTORY_URL
    }),
    sourceProfile: () => input.source,
    documents: () => input.documents,
    suggest: ({ query, limit }) => {
      const normalized = normalize(query);
      if (normalized.length < 2) {
        return [];
      }

      const max = clampSuggestionLimit(limit);
      return input.documents
        .filter((document) => searchableText(document).includes(normalized))
        .slice(0, max);
    },
    hydrate: (ids) =>
      ids.map((id) => byId.get(id)).filter((document): document is BanDocument => Boolean(document))
  };
}

function createTinyRepository(): BanRepository {
  if (tinyRepositoryCache) {
    return tinyRepositoryCache;
  }

  const fixture = getBanTinyFixture();
  tinyRepositoryCache = createInMemoryBanRepository({
    documents: fixture.documents,
    source: {
      kind: 'tiny',
      name: fixture.name,
      offline: true,
      bounded: false,
      officialUrl: BAN_DOWNLOAD_PROFILES.paris.url,
      downloadCommand: 'npm run ban:download'
    }
  });

  return tinyRepositoryCache;
}

function searchableText(document: BanDocument): string {
  return normalize(
    `${document.label} ${document.street_name} ${document.city_name} ${document.postcode} ${document.id}`
  );
}

function normalize(value: string): string {
  return value
    .normalize('NFD')
    .replace(/\p{Diacritic}/gu, '')
    .toLowerCase();
}

function clampSuggestionLimit(limit: number | undefined): number {
  if (!limit || !Number.isFinite(limit) || limit <= 0) {
    return DEFAULT_BAN_SUGGESTIONS;
  }

  return Math.min(Math.trunc(limit), MAX_BAN_SUGGESTIONS);
}

function parseLimit(value: string | undefined): number {
  if (!value) {
    return MAX_EXTERNAL_BAN_ROWS;
  }

  const parsed = Number(value);
  return Number.isFinite(parsed) && parsed > 0
    ? Math.min(Math.trunc(parsed), MAX_EXTERNAL_BAN_ROWS)
    : MAX_EXTERNAL_BAN_ROWS;
}

function repositoryCacheKey(csvPath: string, limit: number): string {
  const stats = statSync(csvPath);
  return `${csvPath}:${limit}:${stats.size}:${stats.mtimeMs}`;
}

function fileName(path: string): string {
  return path.split('/').filter(Boolean).at(-1) ?? 'ban.csv';
}

function inferOfficialUrl(path: string): string | undefined {
  const name = fileName(path);
  return Object.values(BAN_DOWNLOAD_PROFILES).find((profile) => profile.fileName === name)?.url;
}
