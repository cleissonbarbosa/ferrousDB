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

-- # Subqueries in FROM

SELECT grp, total FROM (SELECT grp, sum(n) AS total FROM t GROUP BY grp) WHERE total > 15;
SELECT * FROM (VALUES (1), (2));

-- # WITH

WITH big AS (SELECT * FROM t WHERE n > 15) SELECT id FROM big;
WITH a AS (SELECT 1 AS x), b AS (SELECT x + 1 AS y FROM a) SELECT y FROM b;

-- # WITH RECURSIVE

WITH RECURSIVE c (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5) SELECT x FROM c;

-- # UNION and UNION ALL

SELECT grp FROM t UNION SELECT 'z';
SELECT grp FROM t UNION ALL SELECT grp FROM t WHERE n > 15;
SELECT id FROM t UNION SELECT n FROM t ORDER BY 1;

-- # INTERSECT and EXCEPT

SELECT grp FROM t INTERSECT SELECT grp FROM t WHERE n > 15;
SELECT grp FROM t EXCEPT SELECT grp FROM t WHERE n > 15;
