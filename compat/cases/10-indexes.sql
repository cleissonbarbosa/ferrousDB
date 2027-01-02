-- Indexes

CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT);
INSERT INTO t VALUES (1, 10, 'x'), (2, 20, 'y'), (3, 10, 'z');
CREATE TABLE kept (k INTEGER);
CREATE INDEX kept_k ON kept (k);
INSERT INTO kept VALUES (1), (2);

-- # CREATE INDEX

CREATE INDEX t_a ON t (a);
SELECT id FROM t WHERE a = 10;
CREATE INDEX IF NOT EXISTS t_a ON t (a);
-- SQLite refuses it.
CREATE INDEX t_a ON t (b);

-- # Indexes of several columns, and DESC

CREATE INDEX t_ab ON t (a, b DESC);
SELECT id FROM t WHERE a = 10 AND b = 'z';

-- # NULL in a column of an index that is within bounds

INSERT INTO t VALUES (4, 10, NULL);
CREATE INDEX t_ab ON t (a, b);
SELECT COUNT(*) FROM t WHERE a = 10 AND b < 'z';
SELECT id FROM t WHERE a = 10 AND b > 'a';

-- # CREATE UNIQUE INDEX

CREATE UNIQUE INDEX t_b ON t (b);
-- SQLite refuses it.
INSERT INTO t VALUES (4, 30, 'x');

-- # A UNIQUE index on values that repeat

-- SQLite refuses it.
CREATE UNIQUE INDEX t_a ON t (a);

-- # Partial indexes

CREATE INDEX t_big ON t (a) WHERE a > 15;
SELECT id FROM t WHERE a > 15;

-- # Indexes on expressions

CREATE INDEX t_lower ON t (lower(b));
SELECT id FROM t WHERE lower(b) = 'y';

-- # What an index finds after changes

CREATE INDEX t_a ON t (a);
UPDATE t SET a = 20 WHERE id = 1;
DELETE FROM t WHERE id = 2;
SELECT id FROM t WHERE a = 20;
SELECT id FROM t WHERE a = 10;

-- # DROP INDEX

CREATE INDEX t_a ON t (a);
DROP INDEX t_a;
DROP INDEX IF EXISTS t_a;
-- SQLite refuses it.
DROP INDEX t_a;

-- # REINDEX

REINDEX kept_k;

-- # INDEXED BY and NOT INDEXED

SELECT k FROM kept INDEXED BY kept_k WHERE k = 1;
SELECT k FROM kept NOT INDEXED WHERE k = 1;
