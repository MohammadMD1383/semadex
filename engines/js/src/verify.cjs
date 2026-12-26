// Reads files as Node does before it runs them, without running them. The names come on stdin,
// one JSON array of [file, isModule]; each file that Node refuses gives a line of JSON.
"use strict";
const vm = require("vm");
const fs = require("fs");
const wrapped = ["exports", "require", "module", "__filename", "__dirname"];

function script(text, filename) {
  vm.compileFunction(text, wrapped, { filename });
}
function module_(text, identifier) {
  new vm.SourceTextModule(text, { identifier });
}
function place(error, file) {
  const at = String(error.stack).split("\n");
  const line = at[0].startsWith(file + ":") ? Number(at[0].slice(file.length + 1)) : 1;
  const mark = at.slice(0, 4).find((l) => /^\s*\^+\s*$/.test(l));
  return { line, col: mark ? mark.indexOf("^") + 1 : 1 };
}
for (const [file, kind] of JSON.parse(fs.readFileSync(0, "utf8"))) {
  // A mark after `#!` would not be counted right, so the line stays as a comment.
  let text;
  try {
    text = fs.readFileSync(file, "utf8").replace(/^\uFEFF/, "").replace(/^#!/, "//");
  } catch {
    continue;
  }
  let first;
  for (const read of kind === "module" ? [module_] : kind === "script" ? [script] : [script, module_]) {
    try {
      read(text, file);
      first = undefined;
      break;
    } catch (e) {
      // With `import` in it the file was meant as a module, and only that error helps.
      if (!first || /^\s*(import|export)\b/m.test(text)) first = e;
    }
  }
  if (first) process.stdout.write(JSON.stringify({ file, message: String(first.message), ...place(first, file) }) + "\n");
}
