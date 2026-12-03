-- PRAGMA, the schema and other statements

CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'x');
CREATE INDEX t_name ON t (name);
INSERT INTO t VALUES (1, 'a');

-- # PRAGMA foreign_keys

PRAGMA foreign_keys = ON;
PRAGMA foreign_keys;

-- # PRAGMA table_info and index_list

PRAGMA table_info(t);
SELECT name, type FROM pragma_table_info('t');
PRAGMA index_list(t);

-- # PRAGMA user_version

PRAGMA user_version;
PRAGMA user_version = 3;

-- # Other PRAGMAs

PRAGMA journal_mode;
PRAGMA integrity_check;
PRAGMA foreign_key_check;

-- # sqlite_schema

SELECT type, name FROM sqlite_schema;
SELECT name FROM sqlite_master WHERE type = 'table';

-- # EXPLAIN

EXPLAIN QUERY PLAN SELECT * FROM t WHERE name = 'a';

-- # ANALYZE and VACUUM

ANALYZE;
VACUUM;

-- # ATTACH

ATTACH DATABASE ':memory:' AS other;
CREATE TABLE other.x (a INTEGER);
DETACH other;

-- # Schema-qualified names

-- FerrousDB refuses an unquoted schema qualifier, even main.
SELECT main.t.id FROM main.t;
CREATE TABLE main.scoped (a INTEGER);
CREATE TABLE "main.scoped" (a INTEGER);
INSERT INTO "main.scoped" VALUES (1);
SELECT "main.scoped".a FROM "main.scoped";

-- # Comments

SELECT 1 -- to the end of the line
;
SELECT /* in the middle */ 2;
