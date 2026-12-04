// Zero-dependency JavaScript wrapper over FerrousDB's wasm32 linear-memory ABI.

import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export class FerrousError extends Error {
  constructor(message, diagnostic = null) {
    super(message);
    this.name = "FerrousError";
    this.diagnostic = diagnostic;
  }
}

export class FerrousWasmRuntime {
  constructor(instance) {
    this.exports = instance.exports;
    this.memory = instance.exports.memory;
  }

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
    const { instance } = await WebAssembly.instantiate(bytes, {});
    return new FerrousWasmRuntime(instance);
  }

  _writeBytes(bytes) {
    const ptr = this.exports.ferrous_wasm_alloc(bytes.length);
    new Uint8Array(this.memory.buffer, ptr, bytes.length).set(bytes);
    return { ptr, len: bytes.length };
  }

  _freeBytes(ptr, len) {
    if (ptr) {
      this.exports.ferrous_wasm_dealloc(ptr, len);
    }
  }

  _takeBuffer(bufPtr) {
    if (!bufPtr) return null;
    try {
      const ptr = this.exports.ferrous_wasm_buf_ptr(bufPtr);
      const len = this.exports.ferrous_wasm_buf_len(bufPtr);
      const view = new Uint8Array(this.memory.buffer, ptr, len);
      return new Uint8Array(view);
    } finally {
      this.exports.ferrous_wasm_buf_free(bufPtr);
    }
  }

  _takeString(bufPtr) {
    const bytes = this._takeBuffer(bufPtr);
    return bytes ? decoder.decode(bytes) : null;
  }

  _lastError() {
    const msg =
      this._takeString(this.exports.ferrous_wasm_last_error()) ??
      "FerrousDB WASM error";
    const diagRaw = this._takeString(
      this.exports.ferrous_wasm_last_diagnostic_json(),
    );
    let diag = null;
    if (diagRaw) {
      try {
        diag = JSON.parse(diagRaw);
      } catch {
        diag = null;
      }
    }
    return new FerrousError(msg, diag);
  }

  openMemory() {
    const handle = this.exports.ferrous_wasm_open_memory();
    if (!handle) throw this._lastError();
    return new FerrousDatabase(this, handle);
  }

  openBytes(bytes, { readOnly = false } = {}) {
    const u8 = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
    const { ptr, len } = this._writeBytes(u8);
    try {
      const handle = readOnly
        ? this.exports.ferrous_wasm_open_bytes_read_only(ptr, len)
        : this.exports.ferrous_wasm_open_bytes(ptr, len);
      if (!handle) throw this._lastError();
      return new FerrousDatabase(this, handle);
    } finally {
      this._freeBytes(ptr, len);
    }
  }
}

export class FerrousDatabase {
  constructor(runtime, handle) {
    this.runtime = runtime;
    this.handle = handle;
  }

  _checkOpen() {
    if (!this.handle) {
      throw new FerrousError("Database handle is already closed");
    }
  }

  setLimits({
    allowRead = true,
    allowWrite = true,
    allowSchema = true,
    allowUnfilteredWrite = true,
    allowDrop = true,
    maxRowsAffected = -1,
  } = {}) {
    this._checkOpen();
    const rc = this.runtime.exports.ferrous_wasm_set_limits(
      this.handle,
      allowRead ? 1 : 0,
      allowWrite ? 1 : 0,
      allowSchema ? 1 : 0,
      allowUnfilteredWrite ? 1 : 0,
      allowDrop ? 1 : 0,
      BigInt(maxRowsAffected === null ? -1 : maxRowsAffected),
    );
    if (rc !== 0) throw this.runtime._lastError();
  }

  execute(sql) {
    this._checkOpen();
    const { ptr, len } = this.runtime._writeBytes(encoder.encode(sql));
    try {
      const rc = this.runtime.exports.ferrous_wasm_execute(
        this.handle,
        ptr,
        len,
      );
      if (rc !== 0) throw this.runtime._lastError();
    } finally {
      this.runtime._freeBytes(ptr, len);
    }
  }

  query(sql) {
    this._checkOpen();
    const { ptr, len } = this.runtime._writeBytes(encoder.encode(sql));
    try {
      const buf = this.runtime.exports.ferrous_wasm_query_json(
        this.handle,
        ptr,
        len,
      );
      if (!buf) throw this.runtime._lastError();
      return JSON.parse(this.runtime._takeString(buf));
    } finally {
      this.runtime._freeBytes(ptr, len);
    }
  }

  preview(sql) {
    this._checkOpen();
    const { ptr, len } = this.runtime._writeBytes(encoder.encode(sql));
    try {
      const buf = this.runtime.exports.ferrous_wasm_preview_json(
        this.handle,
        ptr,
        len,
      );
      if (!buf) throw this.runtime._lastError();
      return JSON.parse(this.runtime._takeString(buf));
    } finally {
      this.runtime._freeBytes(ptr, len);
    }
  }

  exportBytes() {
    this._checkOpen();
    const buf = this.runtime.exports.ferrous_wasm_export_bytes(this.handle);
    if (!buf) throw this.runtime._lastError();
    return this.runtime._takeBuffer(buf);
  }

  close() {
    if (this.handle) {
      this.runtime.exports.ferrous_wasm_close(this.handle);
      this.handle = 0;
    }
  }
}

export {
  BetterFerrousDatabase,
  BetterStatement,
  bindSql,
  openDatabase,
} from "./better_sqlite3.mjs";
export { createDrizzleProxy, createFerrousDrizzleDriver } from "./drizzle.mjs";
