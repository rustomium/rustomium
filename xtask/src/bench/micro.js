// rustOmium testbench microbenchmarks (our own code; MIT OR Apache-2.0).
//
// Each entry takes a scale `n` (>= 1) and returns a checksum, so a wrong
// result shows up next to a slow one. The work grows linearly with `n`.
// They exercise the interpreter's hot paths one at a time: property
// access, calls, closures, string building, arrays, regular expressions
// and JSON. Deterministic: no Math.random, no Date.
var __tbMicro = {
    "prop-access": function (n) {
        var objs = [];
        for (var i = 0; i < 64; i++) objs.push({ x: i, y: i * 2, z: i * 3, w: 0 });
        var sum = 0;
        for (var r = 0; r < 600 * n; r++) {
            for (var j = 0; j < objs.length; j++) {
                var o = objs[j];
                o.w = o.x + o.y - o.z + r;
                sum = (sum + o.w) | 0;
            }
        }
        return sum;
    },

    "calls": function (n) {
        function add(a, b) { return a + b; }
        var counter = {
            v: 0,
            inc: function (d) { this.v = (this.v + d) | 0; return this.v; },
        };
        var sum = 0;
        for (var i = 0; i < 40000 * n; i++) {
            sum = add(sum, i & 7) | 0;
            counter.inc(i & 3);
        }
        return (sum + counter.v) | 0;
    },

    "closures": function (n) {
        function makeAdder(k) { return function (x) { return x + k; }; }
        var total = 0;
        for (var r = 0; r < 200 * n; r++) {
            var fns = [];
            for (var i = 0; i < 100; i++) fns.push(makeAdder(i));
            var acc = r;
            for (var j = 0; j < fns.length; j++) acc = fns[j](acc) & 0xffff;
            total = (total + acc) | 0;
        }
        return total;
    },

    "string-build": function (n) {
        var len = 0;
        for (var r = 0; r < 40 * n; r++) {
            var s = "";
            for (var i = 0; i < 200; i++) s += "item" + i + ",";
            var parts = [];
            for (var k = 0; k < 200; k++) parts.push(String.fromCharCode(97 + (k % 26)));
            len += s.length + parts.join("-").length + s.indexOf("item199");
        }
        return len;
    },

    "array-ops": function (n) {
        var seed = 12345;
        function next() { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed; }
        var check = 0;
        for (var r = 0; r < 20 * n; r++) {
            var a = [];
            for (var i = 0; i < 500; i++) a.push(next() % 1000);
            var b = a.map(function (x) { return x * 2; }).filter(function (x) { return x % 3 === 0; });
            b.sort(function (p, q) { return p - q; });
            var s = b.reduce(function (acc, x) { return (acc + x) | 0; }, 0);
            while (a.length > 250) a.pop();
            check = (check + s + a.length + (b[0] | 0)) | 0;
        }
        return check;
    },

    "regex": function (n) {
        var text = "";
        for (var i = 0; i < 100; i++) text += "user" + i + "@example" + (i % 7) + ".com; id=" + (i * 37) + " ";
        var email = /([a-z]+\d+)@([a-z]+\d)\.com/g;
        var digits = /\d+/g;
        var count = 0;
        for (var r = 0; r < 10 * n; r++) {
            var m;
            email.lastIndex = 0;
            while ((m = email.exec(text)) !== null) count += m[1].length;
            count += text.replace(digits, "#").length;
            count += /id=(\d+) user99/.test(text) ? 1 : 0;
        }
        return count;
    },

    "json": function (n) {
        var data = { items: [] };
        for (var i = 0; i < 100; i++) {
            data.items.push({ id: i, name: "name" + i, tags: ["a", "b", "c"], nested: { ok: i % 2 === 0, v: i / 4 } });
        }
        var total = 0;
        for (var r = 0; r < 15 * n; r++) {
            var text = JSON.stringify(data);
            var back = JSON.parse(text);
            total = (total + text.length + back.items[r % 100].id) | 0;
        }
        return total;
    },

    "map-set": function (n) {
        var total = 0;
        for (var r = 0; r < 20 * n; r++) {
            var m = new Map();
            var s = new Set();
            for (var i = 0; i < 500; i++) {
                m.set("k" + i, i);
                s.add(i % 97);
            }
            for (var j = 0; j < 500; j += 3) total = (total + m.get("k" + j)) | 0;
            total = (total + s.size + m.size) | 0;
        }
        return total;
    },
};
