// Build Ace's physics for the browser and put it where the web app serves it.
//   node crates/arena/scripts/build-wasm.mjs
// Then check it still matches the server: node crates/arena/scripts/parity.mjs apps/web/public/arena/arena.wasm
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../..");
execFileSync("cargo", ["build", "-p", "orvyn-arena", "--release", "--target", "wasm32-unknown-unknown"], { cwd: root, stdio: "inherit" });
const from = path.join(root, "target/wasm32-unknown-unknown/release/orvyn_arena.wasm");
const to = path.join(root, "apps/web/public/arena/arena.wasm");
fs.mkdirSync(path.dirname(to), { recursive: true });
fs.copyFileSync(from, to);
console.log(`arena.wasm: ${(fs.statSync(to).size / 1024).toFixed(0)} KB → ${path.relative(root, to)}`);
