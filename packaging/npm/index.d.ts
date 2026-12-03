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
}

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
