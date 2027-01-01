/*
 * FerrousDB C-ABI Header (ferrousdb.h)
 *
 * Stable C99 interface for embedding FerrousDB from C, C++, Python (ctypes/cffi),
 * Go (cgo), Node.js (FFI), Ruby, PHP, and Swift.
 */

#ifndef FERROUSDB_H
#define FERROUSDB_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct FerrousDbHandle FerrousDbHandle;
typedef struct FerrousConnHandle FerrousConnHandle;
typedef struct FerrousResultHandle FerrousResultHandle;
typedef struct FerrousStmtHandle FerrousStmtHandle;
typedef struct FerrousInterruptHandle FerrousInterruptHandle;

/* Status & granular error codes */
#define FERROUS_OK             0
#define FERROUS_ERR            1
#define FERROUS_ERR_SYNTAX     2
#define FERROUS_ERR_CONSTRAINT 3
#define FERROUS_ERR_TYPE       4
#define FERROUS_ERR_NOT_FOUND  5
#define FERROUS_ERR_BUSY       6
#define FERROUS_ERR_READONLY   7
#define FERROUS_ERR_CONFLICT   8
#define FERROUS_ERR_IO         9
#define FERROUS_ERR_LIMIT      10
#define FERROUS_ERR_INTERRUPT  11

/* Cell value types */
#define FERROUS_TYPE_NULL    0
#define FERROUS_TYPE_INTEGER 1
#define FERROUS_TYPE_REAL    2
#define FERROUS_TYPE_TEXT    3
#define FERROUS_TYPE_BOOLEAN 4
#define FERROUS_TYPE_BLOB    5

/* Version string (static, do not free) */
const char *ferrous_version(void);

/* Thread-local last error message, typed code & structured Diagnostic JSON */
char *ferrous_last_error(void);
int32_t ferrous_last_error_code(void);
char *ferrous_last_diagnostic_json(void);
void ferrous_string_free(char *s);

/* Database lifecycle & WAL maintenance */
FerrousDbHandle *ferrous_open(const char *path);
FerrousDbHandle *ferrous_open_read_only(const char *path);
FerrousDbHandle *ferrous_open_in_memory(void);
FerrousDbHandle *ferrous_open_encrypted(const char *path, const uint8_t key[32]);
int32_t ferrous_checkpoint(const FerrousDbHandle *db, int32_t truncate);
void ferrous_close(FerrousDbHandle *db);

/* Connections & transactions */
FerrousConnHandle *ferrous_connect(const FerrousDbHandle *db);
int32_t ferrous_conn_set_limits(
    FerrousConnHandle *conn,
    int32_t allow_read,
    int32_t allow_write,
    int32_t allow_schema,
    int32_t allow_unfiltered_write,
    int32_t allow_drop,
    int64_t max_rows_affected
);
/* Milliseconds a statement may run before it fails with FERROUS_ERR_LIMIT; <= 0 for no limit */
int32_t ferrous_conn_set_timeout_ms(FerrousConnHandle *conn, int64_t timeout_ms);
/* Stops, from another thread, a statement that starts after the handle was taken: it fails
 * with FERROUS_ERR_INTERRUPT. Does nothing if none is running. */
FerrousInterruptHandle *ferrous_interrupt_handle(const FerrousConnHandle *conn);
void ferrous_interrupt(const FerrousInterruptHandle *handle);
void ferrous_interrupt_handle_free(FerrousInterruptHandle *handle);
char *ferrous_preview_json(FerrousConnHandle *conn, const char *sql);
int32_t ferrous_restore_point_create(const FerrousConnHandle *conn, const char *name);
int32_t ferrous_restore_point_undo(FerrousConnHandle *conn, const char *name);
int32_t ferrous_begin(FerrousConnHandle *conn);
int32_t ferrous_begin_concurrent(FerrousConnHandle *conn);
int32_t ferrous_commit(FerrousConnHandle *conn);
int32_t ferrous_rollback(FerrousConnHandle *conn);
void ferrous_conn_close(FerrousConnHandle *conn);

/* Ad-hoc statement execution (returns FERROUS_OK or FERROUS_ERR_*; optional out_affected) */
int32_t ferrous_execute(FerrousConnHandle *conn, const char *sql, int64_t *out_affected);

/* Ad-hoc queries (returns NULL on error; check ferrous_last_error / ferrous_last_error_code) */
FerrousResultHandle *ferrous_query(const FerrousConnHandle *conn, const char *sql);

/* Prepared statements (1-based parameter indices matching ?1, ?2, ...) */
FerrousStmtHandle *ferrous_prepare(const FerrousConnHandle *conn, const char *sql);
size_t ferrous_stmt_param_count(const FerrousStmtHandle *stmt);
int32_t ferrous_stmt_bind_null(FerrousStmtHandle *stmt, size_t index);
int32_t ferrous_stmt_bind_int(FerrousStmtHandle *stmt, size_t index, int64_t val);
int32_t ferrous_stmt_bind_real(FerrousStmtHandle *stmt, size_t index, double val);
int32_t ferrous_stmt_bind_bool(FerrousStmtHandle *stmt, size_t index, int32_t val);
int32_t ferrous_stmt_bind_text(FerrousStmtHandle *stmt, size_t index, const char *val, size_t len);
int32_t ferrous_stmt_bind_blob(FerrousStmtHandle *stmt, size_t index, const uint8_t *val, size_t len);
void ferrous_stmt_clear_bindings(FerrousStmtHandle *stmt);
int32_t ferrous_stmt_execute(FerrousStmtHandle *stmt, FerrousConnHandle *conn, int64_t *out_affected);
FerrousResultHandle *ferrous_stmt_query(const FerrousStmtHandle *stmt, const FerrousConnHandle *conn);
void ferrous_stmt_free(FerrousStmtHandle *stmt);

/* Result set inspection */
size_t ferrous_result_row_count(const FerrousResultHandle *res);
size_t ferrous_result_col_count(const FerrousResultHandle *res);
char *ferrous_result_col_name(const FerrousResultHandle *res, size_t col);
int32_t ferrous_result_cell_type(const FerrousResultHandle *res, size_t row, size_t col);
int64_t ferrous_result_cell_int(const FerrousResultHandle *res, size_t row, size_t col);
double ferrous_result_cell_real(const FerrousResultHandle *res, size_t row, size_t col);
int32_t ferrous_result_cell_bool(const FerrousResultHandle *res, size_t row, size_t col);
char *ferrous_result_cell_text(const FerrousResultHandle *res, size_t row, size_t col);
/* Borrowed pointer into ResultSet (valid until ferrous_result_free); NULL if cell is not a BLOB. */
const uint8_t *ferrous_result_cell_blob(const FerrousResultHandle *res, size_t row, size_t col, size_t *out_len);
void ferrous_result_free(FerrousResultHandle *res);

#ifdef __cplusplus
}
#endif

#endif /* FERROUSDB_H */
