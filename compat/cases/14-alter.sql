-- ALTER TABLE

CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
INSERT INTO t VALUES (1, 'a'), (2, 'b');

-- # RENAME TO

ALTER TABLE t RENAME TO u;
SELECT * FROM u;
-- SQLite refuses it.
SELECT * FROM t;

-- # ADD COLUMN

ALTER TABLE t ADD COLUMN age INTEGER;
ALTER TABLE t ADD score REAL DEFAULT 1.5;
ALTER TABLE t ADD COLUMN code TEXT NOT NULL DEFAULT 'x';
SELECT * FROM t;
-- SQLite refuses it: a NOT NULL column needs a default.
ALTER TABLE t ADD COLUMN must INTEGER NOT NULL;

-- # RENAME COLUMN

ALTER TABLE t RENAME COLUMN name TO title;
SELECT title FROM t;
-- SQLite refuses it.
SELECT name FROM t;

-- # DROP COLUMN

ALTER TABLE t ADD COLUMN extra INTEGER;
ALTER TABLE t DROP COLUMN extra;
SELECT * FROM t;
-- SQLite does not drop a PRIMARY KEY.
ALTER TABLE t DROP COLUMN id;

-- # A renamed column in a view and an index

CREATE INDEX t_name ON t (name);
CREATE VIEW names AS SELECT name FROM t;
ALTER TABLE t RENAME COLUMN name TO title;
SELECT * FROM names;

-- # ADD CONSTRAINT

ALTER TABLE t ADD CONSTRAINT positive CHECK (id > 0);
-- SQLite refuses it.
INSERT INTO t VALUES (0, 'zero');
