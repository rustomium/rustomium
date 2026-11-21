function f(a, ...b) { return [a, ...b].map(x => x ** 2); }
class C extends Array { #p = 1; static { } get p() { return this.#p; } }
async function* g() { yield* [1]; await null; }
let { x = 1, ...y } = { z: /a(?<n>b)\k<n>/v };
f`t${1}`?.[0] ?? 1;
