import fs from "node:fs";
const bytes = fs.readFileSync(process.argv[2]);
const { instance, module } = await WebAssembly.instantiate(bytes, {});
console.log("imports:", WebAssembly.Module.imports(module).length);
const w = instance.exports;
const put = (s) => { const b = new TextEncoder().encode(s); const p = w.arena_alloc(b.length); new Uint8Array(w.memory.buffer, p, b.length).set(b); return [p, b.length]; };
const out = () => new TextDecoder().decode(new Uint8Array(w.memory.buffer, w.arena_out_ptr(), w.arena_out_len()));
for (const [track, car, slot, seed] of [["neon-harbor", "aurelia-gt", 0, 11], ["sakura-pass", "ronin-gtx", 3, 5], ["skyline-loop", "vanta-r", 1, 2]]) {
  const [p, n] = put(JSON.stringify({ track, cars: [{ car, slot, bot: { skill: 0.8, seed } }] }));
  if (w.ace_new(p, n) !== 0) throw new Error(out());
  let fin = -1;
  for (let t = 0; t < 40000 && fin < 0; t++) {
    w.ace_step(0, 0);
    fin = new Float64Array(w.memory.buffer, w.ace_frame(), 14)[12];
  }
  console.log(track, car, slot, seed, "wasm finish tick", fin);
}
