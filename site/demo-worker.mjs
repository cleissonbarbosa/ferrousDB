import { FerrousError, FerrousWasmRuntime, wasmImports } from "./runtime.mjs";

const sampleQuery = "SELECT id, name, role, active FROM users ORDER BY id;";
const maxResults = 100;

let runtime;
let database;
let previewedSql;

function createSampleDatabase() {
  const db = runtime.openMemory();
  try {
    db.execute(`CREATE TABLE users (
      id INTEGER PRIMARY KEY, name TEXT NOT NULL, role TEXT, active BOOLEAN
    )`);
    db.execute("INSERT INTO users VALUES (1, 'Ann', 'admin', true), (2, 'Bob', 'member', false)");
    db.setLimits({
      allowSchema: false,
      allowDrop: false,
      allowUnfilteredWrite: false,
      maxRowsAffected: 10,
    });
    return db;
  } catch (error) {
    db.close();
    throw error;
  }
}

async function startDatabase() {
  const response = await fetch(new URL("./ferrous_wasm.wasm", import.meta.url));
  if (!response.ok) {
    throw new Error(`WebAssembly download failed (HTTP ${response.status})`);
  }

  const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), wasmImports);
  runtime = new FerrousWasmRuntime(instance);
  database = createSampleDatabase();
}

function readRows(sql) {
  const { columns, rows } = database.query(sql);
  return { columns, rows: rows.slice(0, maxResults), totalRows: rows.length };
}

function executeAction(action, sql) {
  switch (action) {
    case "start":
      return null;
    case "query":
      previewedSql = undefined;
      return readRows(sql);
    case "preview": {
      previewedSql = undefined;
      const preview = database.preview(sql);
      if (preview.rows_affected > 0) previewedSql = sql;
      return preview;
    }
    case "inspect":
      return readRows(sampleQuery);
    case "apply":
      if (sql !== previewedSql) {
        throw new FerrousError("Preview the current statement before applying it.");
      }
      previewedSql = undefined;
      database.execute(sql);
      return readRows(sampleQuery);
    case "reset": {
      const freshDatabase = createSampleDatabase();
      database.close();
      database = freshDatabase;
      previewedSql = undefined;
      return readRows(sampleQuery);
    }
    default:
      throw new Error(`Unknown playground action: ${action}`);
  }
}

self.addEventListener("message", async ({ data: { id, action, sql } }) => {
  try {
    if (!database) {
      await startDatabase();
      if (action !== "start") self.postMessage({ id, initialized: true });
    }
    self.postMessage({ id, result: executeAction(action, sql) });
  } catch (error) {
    self.postMessage({
      id,
      error: error.message,
      hint: error.diagnostic?.hint,
      unavailable: !(error instanceof FerrousError) && (!database || error instanceof WebAssembly.RuntimeError),
    });
  }
});
