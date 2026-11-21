class A { #x = 1; static s = 2; get x() { return this.#x; } *g() { yield* [1, 2]; } }
class B extends A { constructor() { super(); this.y = [...this.g()]; } }
var b = new B(); b.x + b.y.length;
