"""Python ctypes bindings for FerrousDB (over crates/ferrous-ffi)."""

from __future__ import annotations

import ctypes
import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, List, Optional, Tuple

FERROUS_OK = 0
FERROUS_ERR = 1
FERROUS_ERR_SYNTAX = 2
FERROUS_ERR_CONSTRAINT = 3
FERROUS_ERR_TYPE = 4
FERROUS_ERR_NOT_FOUND = 5
FERROUS_ERR_BUSY = 6
FERROUS_ERR_READONLY = 7
FERROUS_ERR_CONFLICT = 8
FERROUS_ERR_IO = 9
FERROUS_ERR_LIMIT = 10
FERROUS_ERR_INTERRUPT = 11

FERROUS_TYPE_NULL = 0
FERROUS_TYPE_INTEGER = 1
FERROUS_TYPE_REAL = 2
FERROUS_TYPE_TEXT = 3
FERROUS_TYPE_BOOLEAN = 4
FERROUS_TYPE_BLOB = 5


class FerrousError(Exception):
    """Error raised by FerrousDB, carrying the structured Diagnostic dict when available."""

    def __init__(self, code: int, message: str, diagnostic: Optional[dict] = None) -> None:
        super().__init__(message)
        self.code = code
        self.diagnostic = diagnostic


@dataclass
class ExecutionLimits:
    allow_read: bool = True
    allow_write: bool = True
    allow_schema: bool = True
    allow_unfiltered_write: bool = True
    allow_drop: bool = True
    max_rows_affected: Optional[int] = None
    timeout_ms: Optional[int] = None
    """Milliseconds a statement may run before it fails and changes nothing."""


def _default_lib_name() -> str:
    if sys.platform == "darwin":
        return "libferrous_ffi.dylib"
    if sys.platform == "win32":
        return "ferrous_ffi.dll"
    return "libferrous_ffi.so"


def _load_library(lib_path: Optional[str] = None) -> ctypes.CDLL:
    candidates: List[Path] = []
    if lib_path:
        candidates.append(Path(lib_path))
    env_path = os.environ.get("FERROUS_FFI_LIB")
    if env_path:
        candidates.append(Path(env_path))
    here = Path(__file__).resolve().parent
    lib_name = _default_lib_name()
    candidates.extend(
        [
            here / lib_name,
            here.parent.parent.parent / "target" / "release" / lib_name,
            here.parent.parent.parent / "target" / "debug" / lib_name,
        ]
    )
    for cand in candidates:
        if cand.is_file():
            lib = ctypes.CDLL(str(cand))
            _configure_signatures(lib)
            return lib
    # Fall back to system linker search path
    lib = ctypes.CDLL(lib_name)
    _configure_signatures(lib)
    return lib


def _configure_signatures(lib: ctypes.CDLL) -> None:
    c_void_p = ctypes.c_void_p
    c_char_p = ctypes.c_char_p
    c_int32 = ctypes.c_int32
    c_int64 = ctypes.c_int64
    c_size_t = ctypes.c_size_t
    c_double = ctypes.c_double

    lib.ferrous_version.restype = c_char_p
    lib.ferrous_last_error.restype = c_void_p
    lib.ferrous_last_error_code.restype = c_int32
    lib.ferrous_last_diagnostic_json.restype = c_void_p
    lib.ferrous_string_free.argtypes = [c_void_p]

    lib.ferrous_open.argtypes = [c_char_p]
    lib.ferrous_open.restype = c_void_p
    lib.ferrous_open_read_only.argtypes = [c_char_p]
    lib.ferrous_open_read_only.restype = c_void_p
    lib.ferrous_open_in_memory.restype = c_void_p
    lib.ferrous_close.argtypes = [c_void_p]

    lib.ferrous_connect.argtypes = [c_void_p]
    lib.ferrous_connect.restype = c_void_p
    lib.ferrous_conn_close.argtypes = [c_void_p]
    lib.ferrous_conn_set_limits.argtypes = [
        c_void_p,
        c_int32,
        c_int32,
        c_int32,
        c_int32,
        c_int32,
        c_int64,
    ]
    lib.ferrous_conn_set_limits.restype = c_int32
    lib.ferrous_conn_set_timeout_ms.argtypes = [c_void_p, c_int64]
    lib.ferrous_conn_set_timeout_ms.restype = c_int32
    lib.ferrous_interrupt_handle.argtypes = [c_void_p]
    lib.ferrous_interrupt_handle.restype = c_void_p
    lib.ferrous_interrupt.argtypes = [c_void_p]
    lib.ferrous_interrupt.restype = None
    lib.ferrous_interrupt_handle_free.argtypes = [c_void_p]
    lib.ferrous_interrupt_handle_free.restype = None

    lib.ferrous_execute.argtypes = [c_void_p, c_char_p, ctypes.POINTER(c_int64)]
    lib.ferrous_execute.restype = c_int32
    lib.ferrous_query.argtypes = [c_void_p, c_char_p]
    lib.ferrous_query.restype = c_void_p
    lib.ferrous_preview_json.argtypes = [c_void_p, c_char_p]
    lib.ferrous_preview_json.restype = c_void_p
    lib.ferrous_restore_point_create.argtypes = [c_void_p, c_char_p]
    lib.ferrous_restore_point_create.restype = c_int32
    lib.ferrous_restore_point_undo.argtypes = [c_void_p, c_char_p]
    lib.ferrous_restore_point_undo.restype = c_int32

    lib.ferrous_result_row_count.argtypes = [c_void_p]
    lib.ferrous_result_row_count.restype = c_size_t
    lib.ferrous_result_col_count.argtypes = [c_void_p]
    lib.ferrous_result_col_count.restype = c_size_t
    lib.ferrous_result_col_name.argtypes = [c_void_p, c_size_t]
    lib.ferrous_result_col_name.restype = c_void_p
    lib.ferrous_result_cell_type.argtypes = [c_void_p, c_size_t, c_size_t]
    lib.ferrous_result_cell_type.restype = c_int32
    lib.ferrous_result_cell_int.argtypes = [c_void_p, c_size_t, c_size_t]
    lib.ferrous_result_cell_int.restype = c_int64
    lib.ferrous_result_cell_real.argtypes = [c_void_p, c_size_t, c_size_t]
    lib.ferrous_result_cell_real.restype = c_double
    lib.ferrous_result_cell_bool.argtypes = [c_void_p, c_size_t, c_size_t]
    lib.ferrous_result_cell_bool.restype = c_int32
    lib.ferrous_result_cell_text.argtypes = [c_void_p, c_size_t, c_size_t]
    lib.ferrous_result_cell_text.restype = c_void_p
    lib.ferrous_result_cell_blob.argtypes = [
        c_void_p,
        c_size_t,
        c_size_t,
        ctypes.POINTER(c_size_t),
    ]
    lib.ferrous_result_cell_blob.restype = ctypes.POINTER(ctypes.c_uint8)
    lib.ferrous_result_free.argtypes = [c_void_p]


def _take_cstr(lib: ctypes.CDLL, ptr: Any) -> Optional[str]:
    if not ptr:
        return None
    try:
        raw = ctypes.cast(ptr, ctypes.c_char_p).value
        return raw.decode("utf-8") if raw is not None else None
    finally:
        lib.ferrous_string_free(ptr)


def _raise_last_error(lib: ctypes.CDLL) -> None:
    code = int(lib.ferrous_last_error_code())
    msg = _take_cstr(lib, lib.ferrous_last_error()) or "FerrousDB error"
    diag_raw = _take_cstr(lib, lib.ferrous_last_diagnostic_json())
    diag = json.loads(diag_raw) if diag_raw else None
    raise FerrousError(code, msg, diag)


class _Interrupt:
    """What stops the statements of a connection. It is freed when nothing
    refers to it any more, and not when the connection is closed, which another
    thread may do while it is being used."""

    def __init__(self, lib: ctypes.CDLL, connection: Any) -> None:
        self._lib = lib
        self._handle = lib.ferrous_interrupt_handle(connection)
        if not self._handle:
            _raise_last_error(lib)

    def ask(self) -> None:
        self._lib.ferrous_interrupt(self._handle)

    def __del__(self) -> None:
        if getattr(self, "_handle", None):
            self._lib.ferrous_interrupt_handle_free(self._handle)


class Connection:
    def __init__(self, lib: ctypes.CDLL, handle: Any) -> None:
        self._lib = lib
        self._handle = handle
        self._interrupt = _Interrupt(lib, handle)

    def close(self) -> None:
        if self._handle:
            self._lib.ferrous_conn_close(self._handle)
            self._handle = None

    def __enter__(self) -> "Connection":
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()

    def interrupt(self) -> None:
        """Stop the statement that this connection is running in another thread.

        It fails with ``FERROUS_ERR_INTERRUPT`` and changes nothing, unless it
        ends first. Does nothing if none is running. This is the one method
        that may be called while another thread is using the connection.
        """
        self._interrupt.ask()

    def set_limits(self, limits: ExecutionLimits) -> None:
        timeout = limits.timeout_ms
        if timeout is not None and timeout <= 0:
            raise ValueError(
                f"timeout_ms is {timeout}: use a number of milliseconds above 0, "
                "or None for no limit"
            )
        cap = -1 if limits.max_rows_affected is None else int(limits.max_rows_affected)
        rc = self._lib.ferrous_conn_set_limits(
            self._handle,
            int(limits.allow_read),
            int(limits.allow_write),
            int(limits.allow_schema),
            int(limits.allow_unfiltered_write),
            int(limits.allow_drop),
            cap,
        )
        if rc != FERROUS_OK:
            _raise_last_error(self._lib)
        rc = self._lib.ferrous_conn_set_timeout_ms(
            self._handle, -1 if timeout is None else int(timeout)
        )
        if rc != FERROUS_OK:
            _raise_last_error(self._lib)

    def execute(self, sql: str) -> int:
        affected = ctypes.c_int64(0)
        rc = self._lib.ferrous_execute(
            self._handle, sql.encode("utf-8"), ctypes.byref(affected)
        )
        if rc != FERROUS_OK:
            _raise_last_error(self._lib)
        return int(affected.value)

    def query(self, sql: str) -> Tuple[List[str], List[List[Any]]]:
        res = self._lib.ferrous_query(self._handle, sql.encode("utf-8"))
        if not res:
            _raise_last_error(self._lib)
        try:
            nrows = int(self._lib.ferrous_result_row_count(res))
            ncols = int(self._lib.ferrous_result_col_count(res))
            columns = [
                _take_cstr(self._lib, self._lib.ferrous_result_col_name(res, c)) or ""
                for c in range(ncols)
            ]
            rows: List[List[Any]] = []
            for r in range(nrows):
                row: List[Any] = []
                for c in range(ncols):
                    ty = int(self._lib.ferrous_result_cell_type(res, r, c))
                    if ty == FERROUS_TYPE_NULL:
                        row.append(None)
                    elif ty == FERROUS_TYPE_INTEGER:
                        row.append(int(self._lib.ferrous_result_cell_int(res, r, c)))
                    elif ty == FERROUS_TYPE_REAL:
                        row.append(float(self._lib.ferrous_result_cell_real(res, r, c)))
                    elif ty == FERROUS_TYPE_BOOLEAN:
                        row.append(bool(self._lib.ferrous_result_cell_bool(res, r, c)))
                    elif ty == FERROUS_TYPE_TEXT:
                        row.append(
                            _take_cstr(
                                self._lib, self._lib.ferrous_result_cell_text(res, r, c)
                            )
                        )
                    elif ty == FERROUS_TYPE_BLOB:
                        blen = ctypes.c_size_t(0)
                        bptr = self._lib.ferrous_result_cell_blob(
                            res, r, c, ctypes.byref(blen)
                        )
                        row.append(bytes(bptr[: blen.value]) if bptr else b"")
                    else:
                        row.append(None)
                rows.append(row)
            return columns, rows
        finally:
            self._lib.ferrous_result_free(res)

    def preview(self, sql: str) -> dict:
        ptr = self._lib.ferrous_preview_json(self._handle, sql.encode("utf-8"))
        if not ptr:
            _raise_last_error(self._lib)
        raw = _take_cstr(self._lib, ptr) or "{}"
        return json.loads(raw)

    def create_restore_point(self, name: str) -> None:
        rc = self._lib.ferrous_restore_point_create(self._handle, name.encode("utf-8"))
        if rc != FERROUS_OK:
            _raise_last_error(self._lib)

    def restore_to(self, name: str) -> None:
        rc = self._lib.ferrous_restore_point_undo(self._handle, name.encode("utf-8"))
        if rc != FERROUS_OK:
            _raise_last_error(self._lib)


class Database:
    def __init__(self, lib: ctypes.CDLL, handle: Any) -> None:
        self._lib = lib
        self._handle = handle

    @classmethod
    def open(
        cls, path: str, *, read_only: bool = False, lib_path: Optional[str] = None
    ) -> "Database":
        lib = _load_library(lib_path)
        fn = lib.ferrous_open_read_only if read_only else lib.ferrous_open
        handle = fn(str(path).encode("utf-8"))
        if not handle:
            _raise_last_error(lib)
        return cls(lib, handle)

    @classmethod
    def in_memory(cls, *, lib_path: Optional[str] = None) -> "Database":
        lib = _load_library(lib_path)
        handle = lib.ferrous_open_in_memory()
        if not handle:
            _raise_last_error(lib)
        return cls(lib, handle)

    def connect(self) -> Connection:
        handle = self._lib.ferrous_connect(self._handle)
        if not handle:
            _raise_last_error(self._lib)
        return Connection(self._lib, handle)

    def close(self) -> None:
        if self._handle:
            self._lib.ferrous_close(self._handle)
            self._handle = None

    def __enter__(self) -> "Database":
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()


# PEP 249 (DB-API 2.0) and LangGraph exports.
from .dbapi import (  # noqa: E402
    DBAPIConnection,
    DBAPICursor,
    DatabaseError,
    DataError,
    Error,
    IntegrityError,
    InterfaceError,
    InternalError,
    NotSupportedError,
    OperationalError,
    ProgrammingError,
    Warning,
    apilevel,
    connect,
    paramstyle,
    threadsafety,
)
from .langgraph import CheckpointTuple, FerrousSaver  # noqa: E402

__all__ = [
    "Connection",
    "Database",
    "ExecutionLimits",
    "FerrousError",
    "apilevel",
    "threadsafety",
    "paramstyle",
    "connect",
    "DBAPIConnection",
    "DBAPICursor",
    "Warning",
    "Error",
    "InterfaceError",
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "FerrousSaver",
    "CheckpointTuple",
]
