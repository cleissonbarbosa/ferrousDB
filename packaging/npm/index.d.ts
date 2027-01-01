export interface Diagnostic {
  code: string;
  numeric_code: number;
  variant: string;
  message: string;
  location?: { line: number; column: number };
  hint?: string;
  suggestions?: string[];
}

export interface ExecutionLimits {
  allowRead?: boolean;
  allowWrite?: boolean;
  allowSchema?: boolean;
  allowUnfilteredWrite?: boolean;
  allowDrop?: boolean;
  maxRowsAffected?: number | null;
  /** Milliseconds a statement may run before it fails and changes nothing. */
  timeoutMs?: number | null;
}

/** What `WebAssembly.instantiate` needs to load `ferrous_wasm.wasm`. */
export const wasmImports: { ferrous: { now_ms: () => number } };

export interface QueryResult {
  columns: string[];
  rows: unknown[][];
}

export interface PreviewResult {
  changes: Array<
    | { op: "insert"; table: string; row_id: number; values: unknown[] }
    | { op: "update"; table: string; row_id: number; old: unknown[]; new: unknown[] }
    | { op: "delete"; table: string; row_id: number; old: unknown[] }
  >;
  schema_changes: string[];
  rows_affected: number;
  volatile_functions?: string[];
  may_differ: boolean;
  note?: string;
}

export class FerrousError extends Error {
  readonly diagnostic: Diagnostic | null;
}

export class FerrousWasmRuntime {
  static load(wasmSource?: Uint8Array | ArrayBuffer | string | URL): Promise<FerrousWasmRuntime>;
  openMemory(): FerrousDatabase;
  openBytes(bytes: Uint8Array | ArrayBuffer, options?: { readOnly?: boolean }): FerrousDatabase;
}

export class FerrousDatabase {
  setLimits(limits?: ExecutionLimits): void;
  execute(sql: string): void;
  query(sql: string): QueryResult;
  preview(sql: string): PreviewResult;
  exportBytes(): Uint8Array;
  close(): void;
}

export class BetterStatement {
  readonly source: string;
  raw(toggle?: boolean): this;
  run(...params: unknown[]): { changes: number; lastInsertRowid: number };
  get(...params: unknown[]): Record<string, unknown> | unknown[] | undefined;
  all(...params: unknown[]): Array<Record<string, unknown> | unknown[]>;
  iterate(...params: unknown[]): Generator<Record<string, unknown> | unknown[]>;
}

export class BetterFerrousDatabase {
  readonly name: string;
  readonly readonly: boolean;
  readonly memory: boolean;
  readonly open: boolean;
  readonly inTransaction: boolean;
  prepare(sql: string): BetterStatement;
  exec(sql: string): this;
  transaction<T extends (...args: any[]) => any>(fn: T): T;
  pragma(str: string, options?: { simple?: boolean }): unknown;
  setLimits(limits?: ExecutionLimits): this;
  preview(sql: string, ...params: unknown[]): PreviewResult;
  flush(): void;
  exportBytes(): Uint8Array;
  close(): void;
}

export function bindSql(sql: string, params?: unknown[]): string;
export function openDatabase(
  filename?: string,
  options?: {
    readonly?: boolean;
    limits?: ExecutionLimits | null;
    wasmSource?: Uint8Array | ArrayBuffer | string | URL;
  },
): Promise<BetterFerrousDatabase>;
export { createDrizzleProxy, createFerrousDrizzleDriver } from "./drizzle.js";
