-- Subqueries, WITH and compound SELECT

CREATE TABLE t (id INTEGER PRIMARY KEY, grp TEXT, n INTEGER);
INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 20), (3, 'b', 30), (4, 'c', NULL);

-- # Scalar subqueries

SELECT id, (SELECT max(n) FROM t) FROM t;
SELECT id FROM t WHERE n = (SELECT max(n) FROM t);

-- # IN (SELECT ...)

SELECT id FROM t WHERE grp IN (SELECT grp FROM t WHERE n > 15);
SELECT id FROM t WHERE id NOT IN (SELECT id FROM t WHERE n IS NULL);

-- # EXISTS

SELECT id FROM t AS x WHERE EXISTS (SELECT 1 FROM t AS y WHERE y.grp = x.grp AND y.id <> x.id);
SELECT id FROM t AS x WHERE NOT EXISTS (SELECT 1 FROM t AS y WHERE y.n > x.n);

-- # Correlated subqueries

SELECT id, (SELECT count(*) FROM t AS y WHERE y.grp = x.grp) FROM t AS x;
SELECT id, (SELECT count(*) FROM t AS y WHERE y.n = x.n AND y.grp = 'a') AS same FROM t AS x;
SELECT id, (SELECT sum(y.n) FROM t AS y WHERE y.id = x.id AND y.n > 15) AS big FROM t AS x;
SELECT id FROM t AS x WHERE NOT EXISTS (SELECT 1 FROM t AS y WHERE y.id = x.n) ORDER BY id;
SELECT id FROM t AS x WHERE x.grp <> 'b' AND EXISTS (SELECT 1 FROM t AS y JOIN t AS z ON z.id = y.id + 1 WHERE y.id = x.id AND z.n > 15);

-- # Subqueries in FROM

SELECT grp, total FROM (SELECT grp, sum(n) AS total FROM t GROUP BY grp) WHERE total > 15;
SELECT * FROM (VALUES (1), (2));
-- One that gives no rows, or only NULLs.
SELECT s.n + 1 FROM (SELECT id, n FROM t WHERE id > 100) AS s JOIN t ON t.id = s.id;
SELECT sum(m + 1) FROM (SELECT max(n) AS m FROM t WHERE id > 100);

-- # WITH

WITH big AS (SELECT * FROM t WHERE n > 15) SELECT id FROM big;
WITH a AS (SELECT 1 AS x), b AS (SELECT x + 1 AS y FROM a) SELECT y FROM b;

-- # WITH RECURSIVE

WITH RECURSIVE c (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5) SELECT x FROM c;
-- As many steps as it takes.
WITH RECURSIVE c (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 12000) SELECT count(*), max(x) FROM c;
-- The first SELECT can be VALUES.
WITH RECURSIVE c (x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM c WHERE x < 5) SELECT sum(x) FROM c;
-- UNION leaves out the rows that it already has, which is what ends this one.
WITH RECURSIVE c (x) AS (SELECT 1 UNION SELECT (x * 2) % 7 FROM c) SELECT x FROM c ORDER BY x;
-- A LIMIT ends one that would go on.
WITH RECURSIVE c (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 4) SELECT x FROM c;
-- It may come to a row with a NULL, as the root of a tree has for its parent.
WITH RECURSIVE up (id, next) AS (SELECT id, nullif(id - 1, 0) FROM t WHERE id = 3 UNION ALL SELECT t.id, nullif(t.id - 1, 0) FROM t JOIN up ON t.id = up.next) SELECT id, next FROM up;
-- It is recursive by what it reads, with the word or without it.
WITH c (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) SELECT x FROM c;

-- # VALUES as a query

WITH v (a, b) AS (VALUES (1, 'x'), (2, 'y')) SELECT a, b FROM v;
SELECT column1, column2 FROM (VALUES (1, 'x'), (2, 'y'));
SELECT 1 UNION ALL VALUES (2), (3);
VALUES (1), (2);

-- # UNION and UNION ALL

SELECT grp FROM t UNION SELECT 'z';
SELECT grp FROM t UNION ALL SELECT grp FROM t WHERE n > 15;
SELECT id FROM t UNION SELECT n FROM t ORDER BY 1;

-- # INTERSECT and EXCEPT

SELECT grp FROM t INTERSECT SELECT grp FROM t WHERE n > 15;
SELECT grp FROM t EXCEPT SELECT grp FROM t WHERE n > 15;
