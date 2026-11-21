class A extends (B ?? C) {
  static #s = 1; #p; accessor = 2; 'constructor'() { super(); new.target; }
  static { var x = this.#p in A ? 1 : 2; }
  get [Symbol.iterator]() { return function* () { yield* this; }; }
  static async *gen() { for await (const x of y) yield x; }
}
label: { break label; }
import('m', { with: { type: 'json' } }).then(m => m?.default?.(0n, 0x1_0n, 1e-7, .5, 0o7, 0b1));
