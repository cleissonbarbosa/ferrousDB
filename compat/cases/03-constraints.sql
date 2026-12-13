-- Constraints

PRAGMA foreign_keys = ON;

-- # NOT NULL

CREATE TABLE t (a INTEGER NOT NULL);
-- SQLite refuses it.
INSERT INTO t VALUES (NULL);
INSERT INTO t VALUES (1);

-- # UNIQUE

CREATE TABLE t (a INTEGER UNIQUE);
INSERT INTO t VALUES (1);
-- SQLite refuses it.
INSERT INTO t VALUES (1);
-- Two NULLs are not the same value.
INSERT INTO t VALUES (NULL), (NULL);

-- # PRIMARY KEY

CREATE TABLE t (k TEXT PRIMARY KEY, v INTEGER);
INSERT INTO t VALUES ('a', 1);
-- SQLite refuses it.
INSERT INTO t VALUES ('a', 2);
-- SQLite lets a key that is not an INTEGER PRIMARY KEY be NULL.
INSERT INTO t VALUES (NULL, 3);

-- # PRIMARY KEY of several columns

CREATE TABLE pairs (a INTEGER, b INTEGER, PRIMARY KEY (a, b));
INSERT INTO pairs VALUES (1, 1), (1, 2);
-- SQLite refuses it.
INSERT INTO pairs VALUES (1, 1);

-- # UNIQUE of several columns

CREATE TABLE pairs (a INTEGER, b INTEGER, UNIQUE (a, b));
INSERT INTO pairs VALUES (1, 1), (1, 2);
-- SQLite refuses it.
INSERT INTO pairs VALUES (1, 1);

-- # CHECK

CREATE TABLE t (a INTEGER CHECK (a > 0), b TEXT, CONSTRAINT short CHECK (length(b) < 5));
INSERT INTO t VALUES (1, 'ok');
-- SQLite refuses it.
INSERT INTO t VALUES (0, 'ok');
-- SQLite refuses it.
INSERT INTO t VALUES (1, 'too long');
-- A CHECK that is NULL passes.
INSERT INTO t VALUES (NULL, NULL);

-- # DEFAULT

CREATE TABLE t (a INTEGER DEFAULT 7, b TEXT DEFAULT 'none', c REAL DEFAULT (1.0 / 4), d INTEGER);
INSERT INTO t (d) VALUES (1);
INSERT INTO t DEFAULT VALUES;
SELECT a, b, c, d FROM t;

-- # ON CONFLICT in a constraint

CREATE TABLE t (a INTEGER UNIQUE ON CONFLICT IGNORE);
INSERT INTO t VALUES (1);
INSERT INTO t VALUES (1);

-- # FOREIGN KEY

CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent (id));
INSERT INTO parent VALUES (1);
INSERT INTO child VALUES (1, 1);
-- SQLite refuses it.
INSERT INTO child VALUES (2, 9);
INSERT INTO child VALUES (3, NULL);
-- SQLite refuses it.
DELETE FROM parent WHERE id = 1;

-- # ON DELETE CASCADE

CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent (id) ON DELETE CASCADE);
INSERT INTO parent VALUES (1), (2);
INSERT INTO child VALUES (1, 1), (2, 1), (3, 2);
DELETE FROM parent WHERE id = 1;
SELECT id, parent FROM child;

-- # ON DELETE SET NULL

CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent (id) ON DELETE SET NULL);
INSERT INTO parent VALUES (1);
INSERT INTO child VALUES (1, 1);
DELETE FROM parent;
SELECT id, parent FROM child;

-- # ON UPDATE CASCADE

CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent (id) ON UPDATE CASCADE);
INSERT INTO parent VALUES (1);
INSERT INTO child VALUES (1, 1);
UPDATE parent SET id = 5;
SELECT id, parent FROM child;

-- # ON UPDATE CASCADE of keys that take the place of others

CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent (id) ON UPDATE CASCADE);
INSERT INTO parent VALUES (10), (13), (16);
INSERT INTO child VALUES (1, 10), (2, 13), (3, 16), (4, 13);
UPDATE parent SET id = id - 3;
SELECT id, parent FROM child ORDER BY id;

-- # ON UPDATE CASCADE through other tables

CREATE TABLE a (id INTEGER PRIMARY KEY);
CREATE TABLE b (id INTEGER PRIMARY KEY REFERENCES a (id) ON UPDATE CASCADE);
CREATE TABLE c (n INTEGER PRIMARY KEY, id INTEGER REFERENCES a (id) ON UPDATE CASCADE, FOREIGN KEY (id) REFERENCES b (id) ON UPDATE CASCADE);
INSERT INTO a VALUES (1), (2), (3);
INSERT INTO b VALUES (1), (2), (3);
INSERT INTO c VALUES (1, 1), (2, 2), (3, 3);
UPDATE a SET id = id - 1;
SELECT id FROM b ORDER BY id;
SELECT n, id FROM c ORDER BY n;

-- # ON UPDATE CASCADE in a table that points to itself

CREATE TABLE tree (id INTEGER PRIMARY KEY, up INTEGER REFERENCES tree (id) ON UPDATE CASCADE);
INSERT INTO tree VALUES (1, NULL), (2, 1), (3, 2), (4, 4);
UPDATE tree SET id = id - 1;
SELECT id, up FROM tree ORDER BY id;

-- # ON UPDATE SET NULL

CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent (id) ON UPDATE SET NULL);
INSERT INTO parent VALUES (10), (13), (16);
INSERT INTO child VALUES (1, 10), (2, 13), (3, 16);
UPDATE parent SET id = id - 3 WHERE id < 16;
SELECT id, parent FROM child ORDER BY id;

-- # FOREIGN KEY of several columns

CREATE TABLE parent (a INTEGER, b INTEGER, PRIMARY KEY (a, b));
CREATE TABLE child (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES parent (a, b));

-- # Foreign keys as SQLite has them unless asked

PRAGMA foreign_keys = OFF;
CREATE TABLE parent (id INTEGER PRIMARY KEY);
CREATE TABLE child (parent INTEGER REFERENCES parent (id));
-- SQLite checks foreign keys only after PRAGMA foreign_keys = ON.
INSERT INTO child VALUES (9);

-- # Generated columns

CREATE TABLE prices (net REAL, tax REAL, gross REAL GENERATED ALWAYS AS (net + tax) STORED, half REAL AS (net / 2) VIRTUAL);
INSERT INTO prices (net, tax) VALUES (10.0, 2.5);
SELECT net, tax, gross, half FROM prices;
UPDATE prices SET tax = 5.0;
SELECT gross FROM prices;
-- SQLite refuses it.
INSERT INTO prices VALUES (1.0, 1.0, 2.0, 0.5);
-- SQLite makes it VIRTUAL.
CREATE TABLE doubled (a INTEGER, b INTEGER AS (a * 2));
-- SQLite writes the number as text.
CREATE TABLE labels (net REAL, label TEXT AS ('net ' || net) VIRTUAL);
