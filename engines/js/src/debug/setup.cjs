(function (require) {
  const { inspect } = require('node:util');
  const options = { depth: 2, maxArrayLength: 20, maxStringLength: 400, breakLength: 100, compact: 3 };
  const show = v => {
    try {
      return inspect(v, options);
    } catch (e) {
      return `(can't be shown: ${e})`;
    }
  };
  // V8 can stop before a script that has a source map, but not before a CommonJS module.
  const Module = require('node:module');
  const compile = Module.prototype._compile;
  const watched = function (content, filename, ...rest) {
    const found = !/[\\/]node_modules[\\/]/.test(filename) && /\/\/[#@] ?sourceMappingURL=(\S+)\s*$/.exec(String(content).slice(-(1 << 24)));
    if (found) semadexLoads(filename, found[1]);
    return compile.call(this, content, filename, ...rest);
  };
  Module.prototype._compile = watched;
  // The debugger reads the arguments here and sets its breakpoints.
  function semadexLoads(filename, map) {
    debugger;
  }
  const leave = close => {
    if (Module.prototype._compile === watched) Module.prototype._compile = compile;
    delete globalThis.__semadex;
    if (close) setImmediate(() => require('node:inspector').close());
  };
  Object.defineProperty(globalThis, '__semadex', { value: Object.freeze({ show, leave }), configurable: true });
})
