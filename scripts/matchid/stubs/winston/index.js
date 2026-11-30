// Minimal stand-in for `winston`, used only by gen-deces-backend-replay.ts
// so deces-backend's logger.ts loads without matchID's node_modules.
// Log lines are dropped: the generator only needs buildRequest's output.
'use strict';
const noop = () => {};
const logger = { info: noop, warn: noop, error: noop, verbose: noop, debug: noop, log: noop };
module.exports = {
  createLogger: () => logger,
  format: { printf: (fn) => fn, combine: (...f) => f, timestamp: () => noop, json: () => noop },
  transports: { Console: function Console() {} },
};
