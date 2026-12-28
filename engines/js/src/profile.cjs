// Runs in each process and worker of a program that is measured, before its own code.
"use strict";
const { Session } = require("node:inspector");
const { Worker, isMainThread, threadId } = require("node:worker_threads");
const { writeFileSync } = require("node:fs");
const to = process.env.SEMADEX_PROFILE;
const script = process.argv[1] ?? "";
// Package managers and what only starts other programs are not what somebody asks about.
const starter = /[\\/](npm|npx|pnpm|pnpx|yarn|yarnpkg|corepack|cross-env|dotenv)(-cli)?(\.[cm]?js)?$/;
const session = to && !starter.test(script) && !script.includes("/.yarn/releases/") && new Session();
let connected = false;
try {
  if (session) session.connect(), (connected = true);
} catch {
  // Threads of Node's own have no inspector.
}
if (connected) {
  const ask = (method, params) => {
    let answer;
    // Inside of its own thread the answer is there at once.
    session.post(method, params, (_, a) => (answer = a));
    return answer;
  };
  ask("Profiler.enable");
  ask("Profiler.setSamplingInterval", { interval: 500 });
  ask("Profiler.start");
  let done = false;
  const write = () => {
    if (done) return;
    done = true;
    const profile = ask("Profiler.stop")?.profile;
    if (!profile) return;
    const seen = new Set(profile.nodes.map((n) => n.callFrame.scriptId));
    const maps = {};
    // Tells of all code that was loaded, with the source map that each names.
    session.on("Debugger.scriptParsed", ({ params: s }) => {
      if (s.sourceMapURL && seen.has(s.scriptId)) maps[s.scriptId] = s.sourceMapURL;
    });
    ask("Debugger.enable");
    const command = isMainThread ? process.argv.slice(1) : [`worker ${threadId}`];
    const memory = process.resourceUsage().maxRSS * 1024;
    writeFileSync(`${to}/${process.pid}-${threadId}.json`, JSON.stringify({ profile, maps, command, pid: process.pid, memory }));
  };
  process.on("exit", write);
  const seconds = Number(process.env.SEMADEX_PROFILE_SECONDS);
  if (isMainThread && seconds) {
    // A thread that never comes to rest hears no signal, but the inspector interrupts it.
    globalThis[Symbol.for("semadex.profile")] = write;
    const delay = process.platform === "win32" ? seconds * 1000 : seconds * 1000 + 1000;
    const code = `const { Session } = require("node:inspector");
      setTimeout(() => {
        const s = new Session();
        s.connectToMainThread();
        s.post("Runtime.evaluate", { expression: 'globalThis[Symbol.for("semadex.profile")](); process.kill(process.pid, "SIGKILL")' });
      }, ${delay});`;
    new Worker(code, { eval: true, execArgv: [], stdout: false, env: { ...process.env, SEMADEX_PROFILE: "" } }).unref();
  }
  if (isMainThread) {
    for (const [signal, code] of [["SIGTERM", 143], ["SIGINT", 130]]) {
      // Where the program listens too, it decides how to end.
      process.on(signal, () => {
        if (process.listenerCount(signal) === 1) process.exit(code);
        else setTimeout(write, 500).unref();
      });
    }
  }
}
