-- Expressions

CREATE TABLE t (a INTEGER, b TEXT);
INSERT INTO t VALUES (1, 'Apple'), (2, 'banana'), (NULL, NULL);

-- # Arithmetic

SELECT 1 + 2 * 3, (1 + 2) * 3, -5 + 2, 2 - -2;
SELECT a * 10 FROM t;
SELECT +3;
SELECT 7 % 3, -7 % 3;
-- SQLite takes the whole part of each number.
SELECT 5.5 % 2;

-- # Integer overflow

-- SQLite gives a real number.
SELECT 9223372036854775807 + 1;
SELECT 9223372036854775807 * 2;
-- SQLite refuses it.
SELECT abs(-9223372036854775808);

-- # Text joined with ||

SELECT 'a' || 'b', 'x' || NULL;
-- SQLite writes the number as text.
SELECT 'n' || 1;
SELECT 1 || 2;
SELECT 'r' || 2.5;

-- # Comparisons

SELECT 1 < 2, 2 <= 2, 3 > 4, 'a' < 'b', 'B' < 'a', 1 <> 2, 1 != 1;
SELECT 1 == 1;

-- # NULL and three-valued logic

SELECT NULL AND 1 = 0, NULL OR 1 = 1, NULL AND 1 = 1, NOT NULL, NULL = 1;
SELECT a FROM t WHERE a <> 1;
-- SQLite takes 0 as false and other numbers as true.
SELECT NULL AND 0, NULL OR 1;

-- # IS NULL and IS NOT NULL

SELECT NULL IS NULL, 1 IS NOT NULL;
SELECT a FROM t WHERE b IS NULL;

-- # IS and IS NOT between values

SELECT 1 IS 1;
SELECT NULL IS NOT 1;
SELECT a FROM t WHERE a IS NOT 1;
SELECT a FROM t WHERE b IS 'Apple';

-- # IS DISTINCT FROM

SELECT 1 IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL;

-- # ISNULL and NOTNULL

SELECT a ISNULL, a NOTNULL FROM t;

-- # IN with a list

SELECT a FROM t WHERE a IN (1, 3);
SELECT a FROM t WHERE a NOT IN (1, 3);
SELECT 1 IN (NULL, 2), 1 NOT IN (NULL, 2);

-- # BETWEEN

SELECT a FROM t WHERE a BETWEEN 1 AND 2;
SELECT 5 NOT BETWEEN 1 AND 3;

-- # CASE

SELECT CASE WHEN a > 1 THEN 'big' WHEN a = 1 THEN 'one' ELSE 'none' END FROM t;
SELECT CASE a WHEN 1 THEN 'x' WHEN 2 THEN 'y' END FROM t;

-- # LIKE

SELECT b FROM t WHERE b NOT LIKE '%an%';
SELECT 'abc' LIKE 'a_c';
-- SQLite's LIKE does not tell ASCII capitals from small letters.
SELECT b FROM t WHERE b LIKE 'a%';
SELECT b FROM t WHERE b LIKE 'A%';

-- # LIKE ... ESCAPE

SELECT 'a_c' LIKE 'a\_c' ESCAPE '\', 'abc' LIKE 'a\_c' ESCAPE '\';

-- # GLOB

SELECT b FROM t WHERE b GLOB 'A*';
SELECT 'abc' GLOB 'a?c';
SELECT b FROM t WHERE b NOT GLOB '[A-Z]*';

-- # COLLATE

SELECT b FROM t WHERE b = 'apple' COLLATE NOCASE;
SELECT b FROM t ORDER BY b COLLATE NOCASE;
SELECT 'a ' = 'a' COLLATE RTRIM;
SELECT b FROM t WHERE b COLLATE NOCASE IN ('APPLE', 'BANANA');
SELECT b FROM t ORDER BY b COLLATE BINARY DESC;

-- # COLLATE after a position in ORDER BY

INSERT INTO t VALUES (3, 'Cherry');
SELECT b FROM t ORDER BY 1 COLLATE NOCASE;
SELECT DISTINCT b FROM t ORDER BY b COLLATE NOCASE;

-- # CAST

SELECT CAST('12' AS INTEGER), CAST(5 AS TEXT), CAST('2.5' AS REAL);
SELECT CAST(NULL AS TEXT), CAST(1 AS REAL);
-- SQLite drops the fraction.
SELECT CAST(3.9 AS INTEGER);
-- SQLite takes the number at the start of the text, or 0.
SELECT CAST('12abc' AS INTEGER);
SELECT CAST('abc' AS INTEGER);
SELECT CAST(X'41' AS TEXT);
SELECT CAST('a' AS BLOB);

-- # Bitwise operators

SELECT 6 & 3;
SELECT 6 | 3;
SELECT ~0;
SELECT 1 << 4, 256 >> 2;
SELECT 6 | 1 & 3, 1 << 2 + 1;
SELECT a FROM t WHERE a & 1 = 1;
