import type { BetterFerrousDatabase, ExecutionLimits, PreviewResult } from "./index.js";

export type DrizzleProxyMethod = "run" | "all" | "values" | "get";

export type DrizzleProxyCallback = (
  sql: string,
  params: unknown[],
  method: DrizzleProxyMethod,
) => Promise<{ rows: unknown[] | undefined }>;

export interface FerrousDrizzleDriver {
  db: BetterFerrousDatabase;
  callback: DrizzleProxyCallback;
  preview(sql: string, params?: unknown[]): PreviewResult;
  setLimits(limits: ExecutionLimits): BetterFerrousDatabase;
  close(): void;
}

export function createDrizzleProxy(db: BetterFerrousDatabase): DrizzleProxyCallback;
export function createFerrousDrizzleDriver(db: BetterFerrousDatabase): FerrousDrizzleDriver;
