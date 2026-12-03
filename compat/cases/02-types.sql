-- Values and types

CREATE TABLE v (i INTEGER, r REAL, t TEXT, b BLOB);

-- # Values of the column's type

INSERT INTO v VALUES (1, 1.5, 'x', X'01');
SELECT i, r, t, b FROM v;

-- # Text that reads as a number, in an INTEGER column

-- SQLite keeps '12' as the integer 12.
INSERT INTO v (i) VALUES ('12');
SELECT i FROM v;

-- # Text in an INTEGER column

-- SQLite keeps 'abc' as text.
INSERT INTO v (i) VALUES ('abc');
SELECT i FROM v;

-- # An integer in a REAL column

-- SQLite keeps 2 as 2.0.
INSERT INTO v (r) VALUES (2);
SELECT r FROM v;

-- # A number in a TEXT column

-- SQLite keeps 42 as the text '42'.
INSERT INTO v (t) VALUES (42);
SELECT t FROM v;

-- # TRUE and FALSE

SELECT TRUE, FALSE;
SELECT 1 = 1, 1 < 0;
-- SQLite's TRUE is the integer 1.
SELECT TRUE + 1;

-- # Integers at their limits

SELECT 9223372036854775807, -9223372036854775808;
-- SQLite reads it as a real number.
SELECT 9223372036854775808;

-- # Real numbers

SELECT 1.5, 2.0, .5, 1E-3;
SELECT 1e10;
SELECT 0.1 + 0.2;

-- # Integer division and remainder

SELECT 7 / 2, -7 / 2, 7 % 3, -7 % 3, 7.0 / 2;

-- # Division by zero

-- SQLite gives NULL.
SELECT 1 / 0;
SELECT 1 % 0;
SELECT 1.0 / 0;

-- # Blobs

SELECT X'48656C6C6F', length(X'0102');

-- # Comparing values of other types

SELECT 1 = 1.0, 1 < 2.5;
-- SQLite orders every number before every text.
SELECT 1 < 'a';
SELECT '1' = 1;

-- # Sorting values of all types

CREATE TABLE mixed (x);
INSERT INTO mixed VALUES (NULL), (2), (1.5), ('b'), ('a'), (X'00');
SELECT x FROM mixed ORDER BY x;
