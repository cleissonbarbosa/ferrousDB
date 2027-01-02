// Node.js entry point for the FerrousDB WebAssembly runtime.

import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { FerrousWasmRuntime as Runtime, wasmImports } from "./runtime.mjs";

export { FerrousDatabase, FerrousError, wasmImports } from "./runtime.mjs";

export class FerrousWasmRuntime extends Runtime {
  static async load(wasmSource) {
    let bytes;
    if (wasmSource instanceof Uint8Array || wasmSource instanceof ArrayBuffer) {
      bytes = wasmSource;
    } else if (typeof wasmSource === "string" || wasmSource instanceof URL) {
      bytes = await readFile(wasmSource);
    } else {
      const defaultPath = fileURLToPath(
        new URL("./dist/ferrous_wasm.wasm", import.meta.url),
      );
      bytes = await readFile(defaultPath);
    }
    const { instance } = await WebAssembly.instantiate(bytes, wasmImports);
    return new FerrousWasmRuntime(instance);
  }
}

export {
  BetterFerrousDatabase,
  BetterStatement,
  bindSql,
  openDatabase,
} from "./better_sqlite3.mjs";
export { createDrizzleProxy, createFerrousDrizzleDriver } from "./drizzle.mjs";
