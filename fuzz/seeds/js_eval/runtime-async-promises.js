async function* ag() { yield 1; await null; yield 2; }
(async () => { for await (const v of ag()) { print(v); } })();
Promise.all([1, Promise.resolve(2)]).then(a => print(a.join()));
