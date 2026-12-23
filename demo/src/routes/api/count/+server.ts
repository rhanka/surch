import { json } from '@sveltejs/kit';
import { runBanQuery, parseEngineId } from '#lib/server/engines.ts';
import { toDemoErrorResponse } from '#lib/server/demoErrors.ts';
import type { RequestHandler } from './$types';

export const POST: RequestHandler = async ({ request, fetch }) => {
  const body = await request.json().catch(() => ({}));
  const engine = parseEngineId(body.engine ?? 'surch');

  try {
    return json(await runBanQuery({ engine, queryId: 'count' }, fetch));
  } catch (error) {
    const formatted = toDemoErrorResponse(error);

    if (formatted) {
      return json(formatted.body, { status: formatted.status });
    }

    throw error;
  }
};
