// rustOmium testbench JS harness (our own code; MIT OR Apache-2.0).
//
// Runs one benchmark test the same way in every engine: the oxjs shell
// (no event loop: a plain loop, result printed), rustOmium's web view and
// Chrome (one iteration per task, result left in `__tbResult` for the
// driver to poll).
//
// Before this file the page defines:
// - `__tbConfig`: {minIters, maxIters, minTimeMs, maxTimeMs} (a page
//   reads it from its query string instead, see `jsbench.rs`);
// - `__tbSetup()`: returns {run: function () -> checksum?, validate?}.
(function () {
    var g = typeof globalThis !== "undefined" ? globalThis : this;
    var cfg = g.__tbConfig || {};
    var minIters = cfg.minIters || 1;
    var maxIters = cfg.maxIters || minIters;
    var minTimeMs = cfg.minTimeMs || 0;
    var maxTimeMs = cfg.maxTimeMs || 1e9;
    var hasPerf = typeof performance !== "undefined" && typeof performance.now === "function" && !performance.__tbShim;
    var now = hasPerf ? function () { return performance.now(); } : function () { return Date.now(); };
    var result = { times: [], checksum: null, error: null, warning: null, timer: hasPerf ? "performance.now" : "Date.now" };
    var browser = typeof setTimeout === "function" && typeof document !== "undefined";
    g.__tbResult = null;

    function describe(e) {
        var s = String(e);
        if (e && e.stack && String(e.stack).indexOf(s) < 0) s += " | " + e.stack;
        return s.slice(0, 600);
    }
    function finish(err) {
        if (err !== null) result.error = describe(err);
        var json = JSON.stringify(result);
        g.__tbResult = json;
        if (!browser && typeof print === "function") print("__TB__" + json);
    }

    var bench;
    try {
        bench = g.__tbSetup();
    } catch (e) {
        finish(e);
        return;
    }
    var start = Date.now();
    // Runs one iteration; returns true when another one should follow.
    function step() {
        var t0 = now();
        var d0 = Date.now();
        var sum = bench.run();
        var dt = now() - t0;
        var dd = Date.now() - d0;
        // An engine whose performance.now() does not advance within a task
        // (rustOmium snapshots it per task): fall back to Date.now().
        if (hasPerf && dd >= 4 && dt * 2 < dd) {
            dt = dd;
            result.timer = "Date.now (performance.now() did not advance during the iteration)";
        }
        result.times.push(dt);
        if (sum !== undefined && sum !== null) {
            var c = typeof sum === "number" ? sum : String(sum);
            if (result.checksum === null) result.checksum = c;
            else if (result.checksum !== c) result.warning = "checksum changed between iterations";
        }
        var n = result.times.length;
        var total = Date.now() - start;
        return n < maxIters && (n < minIters || total < minTimeMs) && total < maxTimeMs;
    }
    function done() {
        if (bench.validate) {
            try {
                bench.validate();
            } catch (e) {
                result.warning = "validate(): " + describe(e);
            }
        }
        finish(null);
    }
    if (browser) {
        var tick = function () {
            var more;
            try {
                more = step();
            } catch (e) {
                finish(e);
                return;
            }
            if (more) setTimeout(tick, 0);
            else done();
        };
        setTimeout(tick, 0);
    } else {
        try {
            while (step()) { }
        } catch (e) {
            finish(e);
            return;
        }
        done();
    }
})();
