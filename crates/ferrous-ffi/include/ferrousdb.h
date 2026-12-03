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

/* Status codes */
#define FERROUS_OK 0
#define FERROUS_ERR 1

/* Cell value types */
#define FERROUS_TYPE_NULL 0
#define FERROUS_TYPE_INTEGER 1
#define FERROUS_TYPE_REAL 2
#define FERROUS_TYPE_TEXT 3
#define FERROUS_TYPE_BOOLEAN 4
#define FERROUS_TYPE_BLOB 5

/* Version string (static, do not free) */
const char *ferrous_version(void);

/* Thread-local last error message (owned C string, free with ferrous_string_free; NULL if none) */
char *ferrous_last_error(void);
void ferrous_string_free(char *s);

/* Database lifecycle */
FerrousDbHandle *ferrous_open(const char *path);
FerrousDbHandle *ferrous_open_in_memory(void);
FerrousDbHandle *ferrous_open_encrypted(const char *path, const uint8_t key[32]);
void ferrous_close(FerrousDbHandle *db);

/* Connections */
FerrousConnHandle *ferrous_connect(const FerrousDbHandle *db);
void ferrous_conn_close(FerrousConnHandle *conn);

/* Statement execution (returns FERROUS_OK or FERROUS_ERR; optional out_affected) */
int32_t ferrous_execute(FerrousConnHandle *conn, const char *sql, int64_t *out_affected);

/* Queries (returns NULL on error; check ferrous_last_error) */
FerrousResultHandle *ferrous_query(const FerrousConnHandle *conn, const char *sql);
size_t ferrous_result_row_count(const FerrousResultHandle *res);
size_t ferrous_result_col_count(const FerrousResultHandle *res);
char *ferrous_result_col_name(const FerrousResultHandle *res, size_t col);
int32_t ferrous_result_cell_type(const FerrousResultHandle *res, size_t row, size_t col);
int64_t ferrous_result_cell_int(const FerrousResultHandle *res, size_t row, size_t col);
double ferrous_result_cell_real(const FerrousResultHandle *res, size_t row, size_t col);
int32_t ferrous_result_cell_bool(const FerrousResultHandle *res, size_t row, size_t col);
char *ferrous_result_cell_text(const FerrousResultHandle *res, size_t row, size_t col);
void ferrous_result_free(FerrousResultHandle *res);

#ifdef __cplusplus
}
#endif

#endif /* FERROUSDB_H */
