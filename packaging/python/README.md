# `ferrousdb`

Python `ctypes` bindings for [FerrousDB](https://github.com/cleissonbarbosa/FerrousDB) over its stable C-ABI (`ferrous_ffi`), including a PEP 249 (DB-API 2.0) interface and a LangGraph `FerrousSaver` checkpoint store.

## Install

```sh
pip install ferrousdb
```

The Python wheel does not bundle the native `ferrous_ffi` shared library yet. Build it from the repository and point `FERROUS_FFI_LIB` to the compiled library:

```sh
git clone https://github.com/cleissonbarbosa/FerrousDB.git
cd FerrousDB
cargo build --locked --release -p ferrous_ffi
export FERROUS_FFI_LIB="$PWD/target/release/libferrous_ffi.so"  # .dylib on macOS, ferrous_ffi.dll on Windows
```

## Quick start (PEP 249 DB-API 2.0)

```python
from ferrousdb import ExecutionLimits, connect

with connect("app.ferrous") as conn:  # or ":memory:"
    cur = conn.cursor()
    cur.execute(
        "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL)"
    )
    cur.execute("INSERT INTO users (name) VALUES (?)", ("Ada",))

    # Preview a change before running it:
    preview = conn.preview("UPDATE users SET name = ? WHERE id = ?", ("Ada Lovelace", 1))
    print(preview["changes"])

    # Enforce engine-level guardrails:
    conn.set_limits(
        ExecutionLimits(allow_unfiltered_write=False, allow_drop=False, timeout_ms=5000)
    )

    cur.execute("SELECT id, name FROM users ORDER BY id")
    print(cur.fetchall())
```

`timeout_ms` is the longest that each statement may run. `conn.interrupt()`, called from another
thread, stops the one that is running. Either way it fails and changes nothing.

## LangGraph checkpointer

```python
from ferrousdb import FerrousSaver

saver = FerrousSaver.from_conn_string("agent.ferrous")
```

## Documentation & License

- [SQL Reference](https://github.com/cleissonbarbosa/FerrousDB/blob/main/docs/sql.md)
- [C-ABI Header (`ferrousdb.h`)](https://github.com/cleissonbarbosa/FerrousDB/blob/main/crates/ferrous-ffi/include/ferrousdb.h)

Licensed under [AGPL-3.0-or-later](https://github.com/cleissonbarbosa/FerrousDB/blob/main/LICENSE).
