-- INSERT, UPDATE and DELETE

CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, n INTEGER);
INSERT INTO t VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30);
CREATE TABLE d (a INTEGER DEFAULT 1, b TEXT);
CREATE TABLE u (id INTEGER, name TEXT);
CREATE TABLE changes (id INTEGER, n INTEGER);
INSERT INTO changes VALUES (1, 100);

-- # INSERT ... VALUES

INSERT INTO t VALUES (4, 'd', 40);
INSERT INTO t (name, id) VALUES ('e', 5);
INSERT INTO t VALUES (6, 'f', 60), (7, 'g', 70);
INSERT INTO t VALUES (8, 'h' || 'i', 2 * 40);
SELECT * FROM t;

-- # INSERT ... DEFAULT VALUES

INSERT INTO d DEFAULT VALUES;
SELECT * FROM d;

-- # INSERT ... SELECT

INSERT INTO u SELECT id, name FROM t WHERE n > 10;
INSERT INTO u (name, id) SELECT name, id + 20 FROM u ORDER BY id DESC LIMIT 2;
SELECT * FROM u ORDER BY id;

-- # WITH before INSERT

WITH RECURSIVE seq (x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM seq WHERE x < 4) INSERT INTO u SELECT x, 'n' || CAST(x AS TEXT) FROM seq;
WITH big AS (SELECT id, name FROM t WHERE n > 10) INSERT INTO u (name, id) SELECT name, id + 10 FROM big;
SELECT * FROM u ORDER BY id;
-- The tables of a WITH are for a SELECT.
WITH one AS (SELECT 1) INSERT INTO u VALUES (9, 'z');

-- # INSERT ... SELECT with UNION, WITH and subqueries

INSERT INTO u SELECT id, name FROM t WHERE n > 20 UNION ALL SELECT 99, 'z';
INSERT INTO u WITH big AS (SELECT id, name FROM t WHERE n > 20) SELECT id + 10, name FROM big;
INSERT INTO u SELECT s.id + 20, s.name FROM (SELECT id, name FROM t) AS s WHERE s.id IN (SELECT id FROM t WHERE n < 30);
INSERT INTO u VALUES (50, 'v') UNION VALUES (50, 'v');
SELECT * FROM u ORDER BY id;

-- # INSERT OR IGNORE

INSERT OR IGNORE INTO t VALUES (1, 'x', 0), (9, 'y', 90);
SELECT * FROM t;

-- # INSERT OR REPLACE and REPLACE

INSERT OR REPLACE INTO t VALUES (1, 'x', 0);
REPLACE INTO t VALUES (2, 'y', 0);
SELECT * FROM t;

-- # INSERT ... ON CONFLICT

INSERT INTO t VALUES (1, 'x', 0) ON CONFLICT (id) DO UPDATE SET n = n + 1;
INSERT INTO t VALUES (2, 'y', 0) ON CONFLICT DO NOTHING;
INSERT INTO t VALUES (3, 'z', 5) ON CONFLICT (id) DO UPDATE SET name = excluded.name;
SELECT * FROM t;

-- # RETURNING

INSERT INTO t VALUES (10, 'j', 100) RETURNING id, n * 2;
UPDATE t SET n = n + 1 WHERE id = 1 RETURNING n;
DELETE FROM t WHERE id = 2 RETURNING name;

-- # UPDATE

UPDATE t SET n = n * 2;
UPDATE t SET name = upper(name), n = n + 1 WHERE id >= 2;
UPDATE t SET n = NULL WHERE name = 'nobody';
SELECT * FROM t;

-- # UPDATE ... FROM

UPDATE t SET n = changes.n FROM changes WHERE changes.id = t.id;
SELECT * FROM t;
-- There may be no row to change.
CREATE TABLE none (id INTEGER PRIMARY KEY, n INTEGER);
UPDATE none SET n = changes.n FROM changes WHERE changes.id = none.id;
SELECT * FROM none;

-- # UPDATE with a subquery in SET

UPDATE t SET n = (SELECT max(n) FROM t) WHERE id = 1;
SELECT * FROM t;

-- # UPDATE with a subquery in WHERE

UPDATE t SET n = 0 WHERE id IN (SELECT id FROM changes);
UPDATE t SET n = n + 1 WHERE n = (SELECT max(n) FROM t);
UPDATE t SET name = 'z' WHERE EXISTS (SELECT 1 FROM changes WHERE changes.id = t.id);
SELECT * FROM t;

-- # DELETE

DELETE FROM t WHERE n > 15;
DELETE FROM t WHERE name IS NULL;
SELECT * FROM t;
DELETE FROM t;
SELECT count(*) FROM t;

-- # DELETE with a subquery in WHERE

DELETE FROM t WHERE id IN (SELECT id FROM changes);
SELECT * FROM t;
DELETE FROM t WHERE n < (SELECT max(n) FROM t);
SELECT * FROM t;
DELETE FROM t WHERE NOT EXISTS (SELECT 1 FROM changes WHERE changes.id = t.id) RETURNING id;
SELECT count(*) FROM t;

-- # DELETE of the rows that repeat, by rowid

INSERT INTO u VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, 'a');
DELETE FROM u WHERE rowid NOT IN (SELECT min(rowid) FROM u GROUP BY name);
SELECT * FROM u;
