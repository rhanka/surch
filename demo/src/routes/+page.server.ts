import { demoQueries } from '#lib/demoQueries.ts';
import { loadEngineConfig } from '#lib/server/config.ts';
import { getBanTinyFixture } from '#lib/server/fixture.ts';

export function load() {
  const fixture = getBanTinyFixture();
  const engines = loadEngineConfig();

  return {
    fixture,
    engines: [engines.surch, engines.opensearch],
    queries: demoQueries
  };
}
