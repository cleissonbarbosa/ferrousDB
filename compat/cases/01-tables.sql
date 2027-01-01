-- Tables and columns

CREATE TABLE src (a INTEGER, b TEXT);
INSERT INTO src VALUES (1, 'x'), (2, 'y');

-- # CREATE TABLE

CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER, score REAL, photo BLOB);
INSERT INTO people VALUES (1, 'Ann', 31, 9.5, X'00FF');
SELECT * FROM people;

-- # CREATE TABLE IF NOT EXISTS

CREATE TABLE t (a INTEGER);
CREATE TABLE IF NOT EXISTS t (a INTEGER);
-- SQLite refuses it.
CREATE TABLE t (a INTEGER);

-- # VARCHAR and CHAR, with a size

CREATE TABLE names (a VARCHAR(10));
-- SQLite keeps all of a text longer than the size.
INSERT INTO names VALUES ('a longer text than ten');
SELECT a FROM names;
CREATE TABLE chars (a CHARACTER(20));
CREATE TABLE nchars (a NVARCHAR(5));
CREATE TABLE clobs (a CLOB);

-- # Other names of integer types

CREATE TABLE ints (a INT);
CREATE TABLE bigints (a BIGINT);
CREATE TABLE smallints (a SMALLINT);
CREATE TABLE tinyints (a TINYINT);
CREATE TABLE int8s (a INT8);

-- # Other names of real types

CREATE TABLE doubles (a DOUBLE);
CREATE TABLE floats (a FLOAT);
CREATE TABLE precise (a DOUBLE PRECISION);
INSERT INTO doubles VALUES (1.5);
SELECT a FROM doubles;

-- # NUMERIC and DECIMAL

CREATE TABLE numerics (a NUMERIC);
CREATE TABLE decimals (a DECIMAL(10, 2));
INSERT INTO decimals VALUES (2.25);
SELECT a FROM decimals;

-- # DATE and DATETIME

CREATE TABLE dates (a DATE);
CREATE TABLE times (a DATETIME);
INSERT INTO dates VALUES ('2024-03-15');
SELECT a FROM dates;

-- # BOOLEAN

CREATE TABLE flags (a BOOLEAN);
INSERT INTO flags VALUES (TRUE), (FALSE);
SELECT a FROM flags;

-- # Columns without a type

CREATE TABLE anything (a, b);
INSERT INTO anything VALUES (1, 'x');
SELECT * FROM anything;

-- # INTEGER PRIMARY KEY is the rowid

CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
-- SQLite gives the row the next id.
INSERT INTO items (name) VALUES ('first');
INSERT INTO items (id, name) VALUES (NULL, 'second');
SELECT id, name FROM items;
SELECT rowid, name FROM items;

-- # AUTOINCREMENT

CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT);
INSERT INTO counted (name) VALUES ('a');
SELECT id FROM counted;

-- # STRICT

CREATE TABLE strict_t (a INTEGER, b TEXT) STRICT;
INSERT INTO strict_t VALUES (1, 'x');
-- SQLite refuses it.
INSERT INTO strict_t VALUES ('x', 1);

-- # WITHOUT ROWID

CREATE TABLE wr (k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID;
INSERT INTO wr VALUES ('a', 1);
SELECT * FROM wr;

-- # TEMP tables

CREATE TEMP TABLE scratch (a INTEGER);
INSERT INTO scratch VALUES (1);

-- # CREATE TABLE AS SELECT

CREATE TABLE copied AS SELECT * FROM src;
SELECT * FROM copied;
CREATE TABLE shown AS SELECT a * 2 AS twice, b || '!' AS said FROM src WHERE a > 1;
SELECT * FROM shown;
CREATE TABLE counted AS SELECT b, COUNT(*) AS n, AVG(a) AS mean FROM src GROUP BY b;
SELECT * FROM counted;
CREATE TABLE IF NOT EXISTS copied AS SELECT 1 AS other;
SELECT * FROM copied;
-- SQLite refuses it.
CREATE TABLE copied AS SELECT 1 AS other;

-- # CREATE TABLE AS SELECT of no rows

CREATE TABLE numbers (a INTEGER, r REAL, s TEXT, b BLOB);
CREATE TABLE made AS SELECT * FROM numbers;
INSERT INTO made VALUES (1, 2.5, 'x', X'00');
SELECT a, r, s, b, typeof(a), typeof(r) FROM made;
CREATE TABLE computed AS SELECT a + 1 AS n, r * 2 AS m, s || 'x' AS t FROM numbers;
INSERT INTO computed VALUES (1, 2.5, 'x');
SELECT * FROM computed;
CREATE TABLE both_numbers AS SELECT a AS n FROM numbers UNION ALL SELECT a + 1 FROM numbers;
INSERT INTO both_numbers VALUES (7);
SELECT n + 1 FROM both_numbers;

-- # DROP TABLE

CREATE TABLE gone (a INTEGER);
DROP TABLE gone;
DROP TABLE IF EXISTS gone;
-- SQLite refuses it.
DROP TABLE gone;

-- # Names in quotes

CREATE TABLE "Order Items" ("item id" INTEGER, `price` REAL);
INSERT INTO "Order Items" VALUES (1, 3.5);
SELECT "item id", `price` FROM "Order Items";

-- # Names in brackets

CREATE TABLE [Old Style] ([qty] INTEGER);
INSERT INTO [Old Style] VALUES (2);
SELECT [qty] FROM [Old Style];

-- # Columns named key, fulltext and spatial

CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL, fulltext TEXT, spatial INTEGER);
INSERT INTO setting (key, value, fulltext, spatial) VALUES ('theme', 'dark', 'words', 1);
SELECT key, value, fulltext, spatial FROM setting WHERE key = 'theme';

-- # The case of names

CREATE TABLE Mixed (Value INTEGER);
-- SQLite reads names without regard to case.
INSERT INTO mixed VALUES (1);
SELECT VALUE FROM MIXED;
