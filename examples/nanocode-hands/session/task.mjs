// No commands, paths or credentials come from the model.
import assert from "node:assert/strict";
export const file = "answer.mjs";
export const initial = (marker) =>
  "export const marker = '" + marker + "';\nexport const add = (a,b) => a+b;\n";
export const extra = "export const twice = x => add(x,x);\n";
export const build = `set -eu
umask 077
set -C
m=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \\n')
printf "export const marker = '%s';\\nexport const add = (a,b) => a+b;\\n" "$m" > answer.mjs
printf 'built %s\\n' "$m"`;
export const verify = `set -eu
node --input-type=module <<'NODE'
import { appendFileSync } from 'node:fs';
import assert from 'node:assert/strict';
const { add, marker } = await import('./answer.mjs');
assert.equal(add(19,23),42);
appendFileSync('answer.mjs', ${JSON.stringify(extra)});
const { twice } = await import('./answer.mjs?changed');
assert.equal(twice(21),42);
console.log('verified',marker,twice(21));
NODE`;
export function result(phase, proof, output) {
  if (phase === "a") {
    assert.match(output, /^built [a-f0-9]{32}$/);
    proof.marker = output.slice(6);
  } else assert.equal(output, "verified " + proof.marker + " 42");
}
