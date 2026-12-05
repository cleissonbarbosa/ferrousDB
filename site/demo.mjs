import { FerrousWasmRuntime } from "./runtime.mjs";

const panel = document.querySelector("#sql-preview");
const tryButton = document.querySelector("#try-demo");
const previewButton = document.querySelector("#run-preview");
const checkButton = document.querySelector("#check-value");
const previewResult = document.querySelector("#preview-result");
const savedRole = document.querySelector("#saved-role");
const status = document.querySelector("#demo-status");
const recovery = document.querySelector("#demo-recovery");
const updateSql = document.querySelector("#update-sql").textContent.trim();

let database;
let opening;

async function createDemoDatabase() {
  const response = await fetch(new URL("./ferrous_wasm.wasm", import.meta.url));
  if (!response.ok) {
    throw new Error(`Could not fetch the WebAssembly module (HTTP ${response.status})`);
  }

  const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), {});
  const db = new FerrousWasmRuntime(instance).openMemory();
  try {
    db.execute(`CREATE TABLE users (
      id INTEGER PRIMARY KEY, name TEXT NOT NULL, role TEXT, active BOOLEAN
    )`);
    db.execute("INSERT INTO users VALUES (1, 'Ann', 'admin', true), (2, 'Bob', 'member', false)");
    db.setLimits({
      allowSchema: false,
      allowDrop: false,
      allowUnfilteredWrite: false,
      maxRowsAffected: 1,
    });
    return db;
  } catch (error) {
    db.close();
    throw error;
  }
}

function openDemo() {
  if (database) return Promise.resolve(database);
  if (!opening) {
    previewButton.disabled = true;
    recovery.hidden = true;
    status.textContent = "Loading the FerrousDB engine…";
    opening = createDemoDatabase()
      .then((db) => {
        database = db;
        status.textContent = "Database ready. Select Preview change.";
        return database;
      })
      .finally(() => {
        opening = undefined;
        previewButton.disabled = false;
      });
  }
  return opening;
}

function reportError(error, message) {
  console.error(error);
  status.textContent = message;
  recovery.hidden = false;
}

tryButton.addEventListener("click", () => {
  panel.focus({ preventScroll: true });
  openDemo().catch((error) => {
    reportError(error, "Could not load the SQL engine. Select Preview change to retry.");
  });
});

previewButton.addEventListener("click", async () => {
  previewResult.hidden = true;
  savedRole.textContent = "";
  recovery.hidden = true;

  try {
    const db = await openDemo();
    const preview = db.preview(updateSql);
    const [change] = preview.changes;
    if (preview.rows_affected !== 1 || change?.op !== "update") {
      throw new Error("Expected one row update from the SQL preview");
    }

    const [, name, before] = change.old;
    const [, , after] = change.new;
    document.querySelector("#row-name").textContent = name;
    document.querySelector("#role-before").textContent = before;
    document.querySelector("#role-after").textContent = after;
    status.textContent = "Preview ready. One row would change.";
    previewResult.hidden = false;
  } catch (error) {
    reportError(error, "Could not preview the change. Select Preview change to retry.");
  }
});

checkButton.addEventListener("click", () => {
  recovery.hidden = true;
  try {
    const result = database.query("SELECT role FROM users WHERE id = 2");
    const [[role]] = result.rows;
    savedRole.textContent = `Saved role: ${role}`;
  } catch (error) {
    reportError(error, "Could not read the saved role. Try checking the current value again.");
  }
});

previewButton.hidden = false;
