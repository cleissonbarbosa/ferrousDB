# `ferrousdb` (Python)

Python `ctypes` bindings over FerrousDB's stable C-ABI (`crates/ferrous-ffi`).

```sh
cargo build --locked --release -p ferrous_ffi
PYTHONPATH=packaging/python python3 -m unittest discover -s packaging/python/tests -v
```
