// Loaded into every Node process of a debugged command, before its own code.
'use strict';
const { isMainThread } = require('node:worker_threads');
const dir = process.env.SEMADEX_DEBUG;
const tool = /[\\/](npm|npx|pnpm|yarn|corepack)(-cli)?(\.[cm]?js)?$/;
// Package managers only start the program that is meant.
if (dir && isMainThread && !tool.test(process.argv[1] || '')) {
  const inspector = require('node:inspector');
  const { inspect } = require('node:util');
  const fs = require('node:fs');
  const options = { depth: 2, maxArrayLength: 20, maxStringLength: 400, breakLength: 100, compact: 3 };
  const show = v => {
    try {
      return inspect(v, options);
    } catch (e) {
      return `(can't be shown: ${e})`;
    }
  };
  Object.defineProperty(globalThis, '__semadex', { value: Object.freeze({ show }) });
  // V8 can stop before a script that has a source map, but not before a CommonJS module.
  const Module = require('node:module');
  const compile = Module.prototype._compile;
  Module.prototype._compile = function (content, filename, ...rest) {
    const found = !/[\\/]node_modules[\\/]/.test(filename) && /\/\/[#@] ?sourceMappingURL=(\S+)\s*$/.exec(String(content).slice(-(1 << 24)));
    if (found) semadexLoads(filename, found[1]);
    return compile.call(this, content, filename, ...rest);
  };
  // The debugger reads the arguments here and sets its breakpoints.
  function semadexLoads(filename, map) {
    debugger;
  }
  inspector.open(0, '127.0.0.1');
  const file = `${dir}/${process.pid}`;
  fs.writeFileSync(`${file}.new`, JSON.stringify({ url: inspector.url(), pid: process.pid, argv: process.argv.slice(1) }), { mode: 0o600 });
  fs.renameSync(`${file}.new`, `${file}.json`);
  inspector.waitForDebugger();
}
