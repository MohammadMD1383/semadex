// Loaded into every Node process and worker thread of a debugged command, before its own code.
'use strict';
const { threadId } = require('node:worker_threads');
const dir = process.env.SEMADEX_DEBUG;
const tool = /[\\/](npm|npx|pnpm|yarn|corepack)(-cli)?(\.[cm]?js)?$/;
// Package managers only start the program that is meant.
if (dir && !tool.test(process.argv[1] || '')) {
  const inspector = require('node:inspector');
  const fs = require('node:fs');
  SETUP(require);
  inspector.open(0, '127.0.0.1');
  const file = `${dir}/${process.pid}-${threadId}`;
  fs.writeFileSync(`${file}.new`, JSON.stringify({ url: inspector.url(), pid: process.pid, worker: threadId, argv: process.argv.slice(1) }), { mode: 0o600 });
  fs.renameSync(`${file}.new`, `${file}.json`);
  inspector.waitForDebugger();
}
