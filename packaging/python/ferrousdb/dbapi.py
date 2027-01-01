"""PEP 249 (DB-API 2.0) interface for FerrousDB."""

from __future__ import annotations

from typing import Any, Iterable, List, Optional, Sequence, Tuple

from . import (
    FERROUS_ERR_BUSY,
    FERROUS_ERR_CONFLICT,
    FERROUS_ERR_CONSTRAINT,
    FERROUS_ERR_INTERRUPT,
    FERROUS_ERR_IO,
    FERROUS_ERR_LIMIT,
    FERROUS_ERR_NOT_FOUND,
    FERROUS_ERR_READONLY,
    FERROUS_ERR_SYNTAX,
    FERROUS_ERR_TYPE,
    Connection as RawConnection,
    Database as RawDatabase,
    ExecutionLimits,
    FerrousError,
)

apilevel = "2.0"
threadsafety = 1
paramstyle = "qmark"


class Warning(Exception):
    pass


class Error(Exception):
    def __init__(
        self,
        message: str,
        *,
        code: Optional[int] = None,
        diagnostic: Optional[dict] = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.diagnostic = diagnostic


class InterfaceError(Error):
    pass


class DatabaseError(Error):
    pass


class DataError(DatabaseError):
    pass


class OperationalError(DatabaseError):
    pass


class IntegrityError(DatabaseError):
    pass


class InternalError(DatabaseError):
    pass


class ProgrammingError(DatabaseError):
    pass


class NotSupportedError(DatabaseError):
    pass


def _translate_error(err: FerrousError) -> Error:
    cls = {
        FERROUS_ERR_SYNTAX: ProgrammingError,
        FERROUS_ERR_NOT_FOUND: ProgrammingError,
        FERROUS_ERR_CONSTRAINT: IntegrityError,
        FERROUS_ERR_TYPE: DataError,
        FERROUS_ERR_BUSY: OperationalError,
        FERROUS_ERR_READONLY: OperationalError,
        FERROUS_ERR_CONFLICT: OperationalError,
        FERROUS_ERR_IO: OperationalError,
        FERROUS_ERR_LIMIT: OperationalError,
        FERROUS_ERR_INTERRUPT: OperationalError,
    }.get(err.code, DatabaseError)
    return cls(str(err), code=err.code, diagnostic=err.diagnostic)


def _sql_literal(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "TRUE" if value else "FALSE"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, (bytes, bytearray, memoryview)):
        return f"X'{bytes(value).hex()}'"
    if isinstance(value, str):
        escaped = value.replace("'", "''")
        return f"'{escaped}'"
    raise DataError(f"Unsupported parameter type: {type(value).__name__}")


def _bind_qmark(sql: str, parameters: Sequence[Any]) -> str:
    if not parameters:
        return sql
    out: List[str] = []
    idx = 0
    in_single = False
    in_double = False
    i = 0
    n = len(sql)
    while i < n:
        ch = sql[i]
        if in_single:
            out.append(ch)
            if ch == "'":
                if i + 1 < n and sql[i + 1] == "'":
                    out.append("'")
                    i += 2
                    continue
                in_single = False
            i += 1
            continue
        if in_double:
            out.append(ch)
            if ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "'":
            in_single = True
            out.append(ch)
            i += 1
            continue
        if ch == '"':
            in_double = True
            out.append(ch)
            i += 1
            continue
        if ch == "?":
            # Support positional `?` and 1-based `?N`.
            j = i + 1
            while j < n and sql[j].isdigit():
                j += 1
            if j > i + 1:
                pos = int(sql[i + 1 : j]) - 1
                if pos < 0 or pos >= len(parameters):
                    raise ProgrammingError(f"Parameter index ?{pos + 1} out of range")
                out.append(_sql_literal(parameters[pos]))
                i = j
            else:
                if idx >= len(parameters):
                    raise ProgrammingError("Not enough parameters supplied for '?' placeholders")
                out.append(_sql_literal(parameters[idx]))
                idx += 1
                i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _is_query_statement(sql: str) -> bool:
    head = sql.lstrip()
    upper = head.upper()
    return (
        upper.startswith("SELECT ")
        or upper.startswith("SELECT\n")
        or upper.startswith("SELECT\t")
        or upper.startswith("WITH ")
        or upper.startswith("EXPLAIN ")
        or upper.startswith("PRAGMA ")
        or " RETURNING " in upper
    )


class DBAPICursor:
    """PEP 249 compliant database cursor."""

    def __init__(self, conn: "DBAPIConnection") -> None:
        self._conn = conn
        self.description: Optional[Tuple[Tuple[Any, ...], ...]] = None
        self.rowcount: int = -1
        self.arraysize: int = 1
        self._rows: List[Tuple[Any, ...]] = []
        self._pos: int = 0
        self._closed: bool = False

    def _check_open(self) -> None:
        if self._closed:
            raise InterfaceError("Cursor is closed")
        self._conn._check_open()

    def execute(self, operation: str, parameters: Sequence[Any] = ()) -> "DBAPICursor":
        self._check_open()
        bound = _bind_qmark(operation, list(parameters))
        self._rows = []
        self._pos = 0
        self.description = None
        self.rowcount = -1
        try:
            if _is_query_statement(bound):
                cols, rows = self._conn._raw_conn.query(bound)
                self.description = tuple((c, None, None, None, None, None, None) for c in cols)
                self._rows = [tuple(r) for r in rows]
                self.rowcount = len(self._rows)
            else:
                affected = self._conn._raw_conn.execute(bound)
                self.rowcount = affected
        except FerrousError as err:
            raise _translate_error(err) from err
        return self

    def executemany(
        self, operation: str, seq_of_parameters: Iterable[Sequence[Any]]
    ) -> "DBAPICursor":
        self._check_open()
        total = 0
        for params in seq_of_parameters:
            self.execute(operation, params)
            if self.rowcount >= 0:
                total += self.rowcount
        self.rowcount = total
        return self

    def fetchone(self) -> Optional[Tuple[Any, ...]]:
        self._check_open()
        if self._pos >= len(self._rows):
            return None
        row = self._rows[self._pos]
        self._pos += 1
        return row

    def fetchmany(self, size: Optional[int] = None) -> List[Tuple[Any, ...]]:
        self._check_open()
        n = self.arraysize if size is None else int(size)
        if n <= 0:
            return []
        chunk = self._rows[self._pos : self._pos + n]
        self._pos += len(chunk)
        return chunk

    def fetchall(self) -> List[Tuple[Any, ...]]:
        self._check_open()
        rest = self._rows[self._pos :]
        self._pos = len(self._rows)
        return rest

    def setinputsizes(self, sizes: Any) -> None:
        self._check_open()

    def setoutputsize(self, size: Any, column: Any = None) -> None:
        self._check_open()

    def close(self) -> None:
        self._closed = True
        self._rows = []

    def __iter__(self) -> "DBAPICursor":
        return self

    def __next__(self) -> Tuple[Any, ...]:
        row = self.fetchone()
        if row is None:
            raise StopIteration
        return row

    def __enter__(self) -> "DBAPICursor":
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()


class DBAPIConnection:
    """PEP 249 compliant connection with FerrousDB safety extensions."""

    def __init__(
        self,
        raw_db: RawDatabase,
        raw_conn: RawConnection,
        *,
        limits: Optional[ExecutionLimits] = None,
    ) -> None:
        self._raw_db = raw_db
        self._raw_conn = raw_conn
        self._closed = False
        self._in_tx = False
        if limits is not None:
            self.set_limits(limits)

    def _check_open(self) -> None:
        if self._closed:
            raise InterfaceError("Connection is closed")

    def cursor(self) -> DBAPICursor:
        self._check_open()
        return DBAPICursor(self)

    def execute(self, sql: str, parameters: Sequence[Any] = ()) -> DBAPICursor:
        cur = self.cursor()
        return cur.execute(sql, parameters)

    def begin(self) -> None:
        self._check_open()
        try:
            self._raw_conn.execute("BEGIN")
            self._in_tx = True
        except FerrousError as err:
            raise _translate_error(err) from err

    def commit(self) -> None:
        self._check_open()
        if self._in_tx:
            try:
                self._raw_conn.execute("COMMIT")
            except FerrousError as err:
                raise _translate_error(err) from err
            finally:
                self._in_tx = False

    def rollback(self) -> None:
        self._check_open()
        if self._in_tx:
            try:
                self._raw_conn.execute("ROLLBACK")
            except FerrousError as err:
                raise _translate_error(err) from err
            finally:
                self._in_tx = False

    def set_limits(self, limits: ExecutionLimits) -> None:
        self._check_open()
        try:
            self._raw_conn.set_limits(limits)
        except FerrousError as err:
            raise _translate_error(err) from err

    def interrupt(self) -> None:
        """Stop the statement that another thread is running on this connection,
        as ``sqlite3.Connection.interrupt`` does."""
        self._check_open()
        self._raw_conn.interrupt()

    def preview(self, sql: str, parameters: Sequence[Any] = ()) -> dict:
        self._check_open()
        bound = _bind_qmark(sql, list(parameters))
        try:
            return self._raw_conn.preview(bound)
        except FerrousError as err:
            raise _translate_error(err) from err

    def create_restore_point(self, name: str) -> None:
        self._check_open()
        try:
            self._raw_conn.create_restore_point(name)
        except FerrousError as err:
            raise _translate_error(err) from err

    def restore_to(self, name: str) -> None:
        self._check_open()
        try:
            self._raw_conn.restore_to(name)
        except FerrousError as err:
            raise _translate_error(err) from err

    def close(self) -> None:
        if not self._closed:
            self._closed = True
            self._raw_conn.close()
            self._raw_db.close()

    def __enter__(self) -> "DBAPIConnection":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if exc_type is not None:
            self.rollback()
        else:
            self.commit()
        self.close()


def connect(
    database: str = ":memory:",
    *,
    read_only: bool = False,
    limits: Optional[ExecutionLimits] = None,
    lib_path: Optional[str] = None,
) -> DBAPIConnection:
    """Open a PEP 249 DB-API 2.0 connection to a FerrousDB database."""
    try:
        if database == ":memory:":
            raw_db = RawDatabase.in_memory(lib_path=lib_path)
        else:
            raw_db = RawDatabase.open(database, read_only=read_only, lib_path=lib_path)
        raw_conn = raw_db.connect()
        return DBAPIConnection(raw_db, raw_conn, limits=limits)
    except FerrousError as err:
        raise _translate_error(err) from err
