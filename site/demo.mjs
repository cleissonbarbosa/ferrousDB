const playground = document.querySelector('#playground');
const panel = document.querySelector('#sql-preview');
const editor = document.querySelector('#sql-input');
const status = document.querySelector('#demo-status');
const hint = document.querySelector('#demo-hint');
const recovery = document.querySelector('#demo-recovery');
const output = document.querySelector('#sql-result');
const currentRows = document.querySelector('#current-rows');
const actionButtons = [...document.querySelectorAll('[data-action]')];
const exampleButtons = [...document.querySelectorAll('[data-example]')];
const applyButton = document.querySelector('[data-action="apply"]');

const examples = {
  update: editor.value,
  select: 'SELECT name, role, active\nFROM users\nORDER BY id;',
  insert: "INSERT INTO users (id, name, role, active)\nVALUES (3, 'Cara', 'member', true);",
  delete: 'DELETE FROM users\nWHERE id = 2;',
  hint: 'SELECT nme, role FROM users;',
};

const actionLabels = {
  start: 'Opening the sample database…',
  query: 'Running the query…',
  preview: 'Calculating the preview…',
  apply: 'Applying the change…',
  inspect: 'Reading current rows…',
  reset: 'Resetting the sample database…',
};

const userColumns = ['id', 'name', 'role', 'active'];
const sqlActions = new Set(['query', 'preview', 'apply']);
let worker;
let pending;
let ready = false;
let previewedSql;
let nextRequest = 0;

function showStatus(message, state, detail = '') {
  if (status.textContent !== message) status.textContent = message;
  panel.dataset.state = state;
  hint.textContent = detail;
  hint.hidden = !detail;
}

function refreshControls() {
  editor.readOnly = Boolean(pending);
  applyButton.disabled = !previewedSql;
  for (const button of [...actionButtons, ...exampleButtons]) {
    button.setAttribute('aria-disabled', String(Boolean(pending) || button.disabled));
  }
}

function clearResults() {
  output.replaceChildren();
  currentRows.replaceChildren();
  previewedSql = undefined;
}

function formatValue(value) {
  if (value === undefined) return '—';
  if (value === null) return 'NULL';
  return typeof value === 'object' ? JSON.stringify(value) : String(value);
}

function showTable(target, label, columns, rows, { rowHeaders = false, total = rows.length } = {}) {
  const block = document.createElement('div');
  block.className = 'result-block';
  const title = document.createElement('h3');
  title.textContent = label;
  block.append(title);

  if (total > rows.length) {
    const caption = document.createElement('p');
    caption.textContent = `Showing ${rows.length} of ${total} rows.`;
    block.append(caption);
  }
  if (rows.length === 0) {
    const empty = document.createElement('p');
    empty.textContent = 'No rows returned.';
    block.append(empty);
    target.replaceChildren(block);
    return;
  }

  const viewport = document.createElement('div');
  viewport.className = 'result-table';
  viewport.tabIndex = 0;
  viewport.setAttribute('role', 'region');
  viewport.setAttribute('aria-label', label);
  const table = document.createElement('table');
  table.setAttribute('aria-label', label);
  const header = table.createTHead().insertRow();
  for (const column of columns) {
    const cell = document.createElement('th');
    cell.scope = 'col';
    cell.textContent = column;
    header.append(cell);
  }
  const body = table.createTBody();
  for (const values of rows) {
    const row = body.insertRow();
    values.forEach((value, index) => {
      const rowHeader = index === 0 && rowHeaders;
      const cell = document.createElement(rowHeader ? 'th' : 'td');
      if (rowHeader) cell.scope = 'row';
      if (rowHeaders && index === 2) cell.className = 'before';
      if (rowHeaders && index === 3) cell.className = 'after';
      cell.textContent = formatValue(value);
      row.append(cell);
    });
  }
  viewport.append(table);
  block.append(viewport);
  target.replaceChildren(block);
}

function showRows(target, label, result) {
  showTable(target, label, result.columns, result.rows, { total: result.totalRows });
}

function showPreview(preview) {
  const rows = [];
  for (const change of preview.changes) {
    const before = change.old ?? [];
    const after = change.new ?? change.values ?? [];
    const name = after[1] ?? before[1] ?? `Row ${change.row_id}`;
    const rowStart = rows.length;
    for (let column = 0; column < Math.max(before.length, after.length); column += 1) {
      if (JSON.stringify(before[column]) === JSON.stringify(after[column])) continue;
      rows.push([name, userColumns[column] ?? `Column ${column + 1}`, before[column], after[column]]);
    }
    if (rows.length === rowStart) rows.push([name, 'All fields', 'Unchanged', 'Unchanged']);
  }

  showTable(output, 'Proposed change', ['Row', 'Field', 'Before', 'After'], rows, { rowHeaders: true });
}

function finishRequest() {
  clearTimeout(pending.timer);
  const request = pending;
  pending = undefined;
  return request;
}

function restartWorker(message) {
  worker?.terminate();
  worker = undefined;
  ready = false;
  if (pending) finishRequest();
  clearResults();
  showStatus(message, 'error');
  recovery.hidden = false;
  refreshControls();
}

function startTimer(duration) {
  return setTimeout(() => {
    restartWorker('The operation took too long. Try again to open a fresh sample database.');
  }, duration);
}

function receiveResult({ data }) {
  if (data.id !== pending?.id) return;
  if (data.initialized) {
    ready = true;
    clearTimeout(pending.timer);
    pending.timer = startTimer(8000);
    showStatus(actionLabels[pending.action], 'busy');
    return;
  }
  const { action, sql } = finishRequest();
  if (data.unavailable) {
    restartWorker('Could not start or run the SQL engine. Try an action again to retry.');
    return;
  }
  if (data.error) {
    showStatus(data.error, 'error', data.hint);
    refreshControls();
    return;
  }
  ready = true;
  const result = data.result;
  switch (action) {
    case 'start':
      showStatus('Database ready. Edit the SQL or choose an example.', 'ready');
      break;
    case 'query':
      showRows(output, 'Query result', result);
      showStatus('Query complete.', 'success');
      break;
    case 'preview':
      if (result.rows_affected > 0) {
        previewedSql = sql;
        showPreview(result);
        const count = result.rows_affected;
        showStatus(`Preview contains ${count} ${count === 1 ? 'row' : 'rows'}.`, 'success', result.note);
      } else {
        showStatus('This statement would change zero rows.', 'ready');
      }
      break;
    case 'inspect':
      showRows(previewedSql ? currentRows : output, 'Current users', result);
      showStatus('Current sample data loaded.', 'success');
      break;
    case 'apply':
      showRows(output, 'Current users', result);
      showStatus('Change applied to the sample database.', 'success');
      break;
    case 'reset':
      showRows(output, 'Current users', result);
      showStatus('Sample database reset.', 'success');
      break;
  }
  refreshControls();
}

function run(action) {
  if (pending || (action === 'start' && ready)) return;
  const sql = editor.value.trim();
  if (sqlActions.has(action) && !sql) {
    showStatus('Enter a SQL statement first.', 'error');
    editor.focus();
    return;
  }
  if (action === 'apply' && previewedSql !== sql) return;
  if (action !== 'start' && action !== 'inspect') clearResults();
  if (action === 'inspect') currentRows.replaceChildren();
  recovery.hidden = true;
  showStatus(ready ? actionLabels[action] : 'Loading the FerrousDB engine…', 'busy');

  try {
    if (!worker) {
      worker = new Worker(new URL('./demo-worker.mjs', import.meta.url), { type: 'module' });
      worker.addEventListener('message', receiveResult);
      worker.addEventListener('error', (error) => {
        if (error.currentTarget !== worker) return;
        error.preventDefault();
        restartWorker('Could not load the SQL playground. Try an action again to retry.');
      });
    }
    pending = { id: ++nextRequest, action, sql, timer: startTimer(ready ? 8000 : 40000) };
    refreshControls();
    worker.postMessage({ id: pending.id, action, sql });
  } catch {
    restartWorker('Could not open the SQL playground in this browser.');
  }
}

function editorChanged() {
  for (const button of exampleButtons) {
    button.setAttribute('aria-pressed', String(examples[button.dataset.example] === editor.value));
  }
  clearResults();
  refreshControls();
  showStatus('Run a query or preview a change.', ready ? 'ready' : 'idle');
}

for (const button of actionButtons) {
  button.addEventListener('click', () => run(button.dataset.action));
}
for (const button of exampleButtons) {
  button.addEventListener('click', () => {
    if (pending) return;
    editor.value = examples[button.dataset.example];
    editorChanged();
    editor.focus({ preventScroll: true });
  });
}
editor.addEventListener('input', editorChanged);
editor.addEventListener('keydown', (event) => {
  if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
    event.preventDefault();
    run(event.shiftKey ? 'preview' : 'query');
  }
});
document.querySelector('#try-demo').addEventListener('click', (event) => {
  if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  if (window.location.hash !== '#sql-preview') history.pushState(null, '', '#sql-preview');
  panel.scrollIntoView();
  editor.focus({ preventScroll: true });
  run('start');
});
playground.hidden = false;

if ('IntersectionObserver' in window && window.matchMedia('(prefers-reduced-motion: no-preference)').matches) {
  const observer = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      if (entry.isIntersecting) {
        entry.target.classList.add('in-view');
        observer.unobserve(entry.target);
      }
    }
  }, { threshold: 0.2 });
  document.querySelectorAll('.evidence, .install').forEach((section) => observer.observe(section));
}
