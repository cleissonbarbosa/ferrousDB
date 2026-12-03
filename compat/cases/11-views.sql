-- Views

CREATE TABLE emp (id INTEGER PRIMARY KEY, name TEXT, dept TEXT, salary INTEGER);
INSERT INTO emp VALUES (1, 'Ana', 'eng', 100), (2, 'Bia', 'eng', 120), (3, 'Caio', 'ops', 90);
CREATE TABLE depts (code TEXT, title TEXT);
INSERT INTO depts VALUES ('eng', 'Engineering'), ('ops', 'Operations');

-- # CREATE VIEW

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
SELECT * FROM eng;
SELECT name FROM eng WHERE id > 1;

-- # Views that name their columns

CREATE VIEW pay (who, amount) AS SELECT name, salary FROM emp;
SELECT who FROM pay WHERE amount > 95;

-- # Views of aggregates and joins

CREATE VIEW by_dept AS SELECT dept, count(*) AS n, sum(salary) AS total FROM emp GROUP BY dept;
SELECT * FROM by_dept;
CREATE VIEW titled AS SELECT e.name, d.title FROM emp AS e JOIN depts AS d ON d.code = e.dept;
SELECT * FROM titled;

-- # A view of a view

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
CREATE VIEW eng_names AS SELECT upper(name) AS name FROM eng;
SELECT * FROM eng_names;

-- # A view follows its table

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
INSERT INTO emp VALUES (4, 'Duda', 'eng', 80);
UPDATE emp SET dept = 'ops' WHERE id = 1;
SELECT * FROM eng;

-- # A view in a join

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
SELECT e.name, x.salary FROM eng AS e JOIN emp AS x ON x.id = e.id;

-- # Changing rows through a view

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
-- SQLite refuses it.
INSERT INTO eng VALUES (9, 'Eva');
-- SQLite refuses it.
DELETE FROM eng;

-- # DROP VIEW

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
DROP VIEW eng;
DROP VIEW IF EXISTS eng;
-- SQLite refuses it.
SELECT * FROM eng;

-- # Dropping a table that a view reads

CREATE VIEW eng AS SELECT id, name FROM emp WHERE dept = 'eng';
-- SQLite drops the table and keeps the view.
DROP TABLE emp;

-- # CREATE VIEW IF NOT EXISTS

CREATE VIEW IF NOT EXISTS v1 AS SELECT 1 AS one;
CREATE VIEW IF NOT EXISTS v1 AS SELECT 2 AS one;
SELECT * FROM v1;

-- # TEMP views

CREATE TEMP VIEW t1 AS SELECT 1 AS one;
SELECT * FROM t1;
