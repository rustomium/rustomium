var o = new Proxy({ p: 1 }, { has(t, k) { return k === 'p'; } });
with (o) { p = 2; }
function f(s) { var x = 1; return eval(s); }
f('var y = x + 1; y') + JSON.stringify({ a: [1, 'b', null] });
