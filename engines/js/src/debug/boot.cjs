// Loaded into every Node process and worker thread of a debugged command, before its own code.
'use strict';
(() => {
const { threadId } = require('node:worker_threads');
const dir = process.env.SEMADEX_DEBUG;
const tool = /[\\/](npm|npx|pnpm|yarn|corepack)(-cli)?(\.[cm]?js)?$/;
// Package managers only start the program that is meant.
if (dir && !tool.test(process.argv[1] || '')) {
  const inspector = require('node:inspector');
  const fs = require('node:fs');
  SETUP(require);
  // Bun has no bindings to say something to the debugger.
  if (process.versions.bun) globalThis.__semadexLog = said => fs.appendFileSync(`${dir}/logs`, `${said}\n`, { mode: 0o600 });
  try {
    inspector.open(0, '127.0.0.1');
  } catch {
    // `node --test` has none itself: it starts a process for each file, and those are joined.
    if (!process.versions.bun) return;
    console.error(`The debugger needs a newer Bun: ${process.versions.bun} has no inspector for it, 1.4.5 has.`);
    return;
  }
  const file = `${dir}/${process.pid}-${threadId}`;
  fs.writeFileSync(`${file}.new`, JSON.stringify({ url: inspector.url(), pid: process.pid, worker: threadId, bun: process.versions.bun, argv: process.argv.slice(1) }), { mode: 0o600 });
  fs.renameSync(`${file}.new`, `${file}.json`);
  inspector.waitForDebugger();
  // Playwright and others start a browser: its pages are debugged too.
  const processes = require('node:child_process');
  const spawn = processes.spawn;
  let browsers = 0;
  processes.spawn = function (program, args, ...rest) {
    const has = name => Array.isArray(args) && args.find(a => String(a).startsWith(name));
    const profile = has('--user-data-dir=')?.slice('--user-data-dir='.length);
    if (!profile || !has('--remote-debugging-')) return spawn.call(this, program, args, ...rest);
    if (!has('--remote-debugging-port')) args = ['--remote-debugging-port=0', ...args];
    const child = spawn.call(this, program, args, ...rest);
    const name = `${file}-${++browsers}`;
    fs.writeFileSync(`${name}.new`, JSON.stringify({ profile, ready: `${name}.ready` }), { mode: 0o600 });
    fs.renameSync(`${name}.new`, `${name}.json`);
    // Its first page is not to be opened before the breakpoints can be set.
    for (let i = 0; i < 500 && !fs.existsSync(`${name}.ready`); i++) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
    return child;
  };
  require('node:module').syncBuiltinESMExports();
}
})();
