// Host-independent wrapper over FerrousDB's wasm32 linear-memory ABI.

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export class FerrousError extends Error {
  constructor(message, diagnostic = null) {
    super(message);
    this.name = "FerrousError";
    this.diagnostic = diagnostic;
  }
}

/**
 * What the module needs from who instantiates it: the time, which there is no
 * other way to know inside of it.
 * `WebAssembly.instantiate(bytes, wasmImports)`.
 */
export const wasmImports = { ferrous: { now_ms: () => Date.now() } };

export class FerrousWasmRuntime {
  constructor(instance) {
    this.exports = instance.exports;
    this.memory = instance.exports.memory;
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
    timeoutMs = null,
  } = {}) {
    this._checkOpen();
    if (timeoutMs !== null && !(Number.isSafeInteger(timeoutMs) && timeoutMs > 0)) {
      throw new FerrousError(
        `timeoutMs is ${timeoutMs}: use a whole number of milliseconds above 0, or null for no limit`,
      );
    }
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
    const timed = this.runtime.exports.ferrous_wasm_set_timeout_ms(
      this.handle,
      BigInt(timeoutMs ?? -1),
    );
    if (timed !== 0) throw this.runtime._lastError();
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
