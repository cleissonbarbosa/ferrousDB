-- Joins

CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, author INTEGER);
INSERT INTO authors VALUES (1, 'Ana'), (2, 'Bruno'), (3, 'Clara');
INSERT INTO books VALUES (10, 'Rio', 1), (11, 'Mar', 1), (12, 'Sol', 2), (13, 'Lua', NULL);
CREATE TABLE prizes (author INTEGER, prize TEXT);
INSERT INTO prizes VALUES (1, 'gold');
CREATE TABLE ages (id INTEGER, age INTEGER);
INSERT INTO ages VALUES (1, 40), (2, 35);
CREATE TABLE sales (book INTEGER, copies INTEGER);
INSERT INTO sales VALUES (10, 100), (12, 50), (10, 20);

-- # JOIN ... ON

SELECT a.name, b.title FROM authors AS a JOIN books AS b ON b.author = a.id;
SELECT a.name, b.title FROM authors a INNER JOIN books b ON b.author = a.id AND b.title <> 'Mar';

-- # LEFT JOIN

SELECT a.name, b.title FROM authors AS a LEFT JOIN books AS b ON b.author = a.id;
SELECT a.name FROM authors AS a LEFT JOIN books AS b ON b.author = a.id WHERE b.id IS NULL;
SELECT a.name, count(b.id) FROM authors AS a LEFT OUTER JOIN books AS b ON b.author = a.id GROUP BY a.name;

-- # CROSS JOIN

SELECT a.name, b.title FROM authors AS a CROSS JOIN books AS b WHERE a.id = 3;

-- # Tables parted by commas

SELECT a.name, b.title FROM authors AS a, books AS b WHERE b.author = a.id;
SELECT * FROM prizes, ages;
SELECT a.name, b.title, s.copies FROM sales s, authors a, books b WHERE s.book = b.id AND b.author = a.id AND s.copies > 30;
SELECT a.name, sum(s.copies) FROM authors a, books b, sales s WHERE b.author = a.id AND s.book = b.id GROUP BY a.name ORDER BY a.name;
SELECT x.title, y.title FROM books x, books y WHERE x.author = y.author AND x.id < y.id;
SELECT a.name, b.title, p.prize FROM authors a, books b LEFT JOIN prizes p ON p.author = a.id WHERE b.author = a.id;
-- Both tables have an id.
SELECT id FROM authors, books;
-- The same name twice.
SELECT 1 FROM authors, authors;

-- # Commas where a SELECT is inside another statement

CREATE VIEW written AS SELECT a.name, b.title FROM authors a, books b WHERE b.author = a.id;
SELECT * FROM written WHERE title <> 'Mar';
CREATE TABLE kept AS SELECT a.name, b.title FROM authors a, books b WHERE b.author = a.id;
SELECT * FROM kept;
INSERT INTO prizes SELECT a.id, b.title FROM authors a, books b WHERE b.author = a.id AND b.id > 11;
SELECT * FROM prizes;
UPDATE ages SET age = age + s.copies FROM books b, sales s WHERE b.author = ages.id AND s.book = b.id AND s.copies > 30;
SELECT * FROM ages;

-- # Commas in WITH, UNION and subqueries

WITH w AS (SELECT a.name, b.id FROM authors a, books b WHERE b.author = a.id) SELECT w.name, s.copies FROM w, sales s WHERE s.book = w.id;
WITH RECURSIVE up (id, n) AS (SELECT 10, 0 UNION ALL SELECT b.id, up.n + 1 FROM up, books b WHERE b.id = up.id + 1) SELECT * FROM up;
SELECT x.name, g.age FROM (SELECT id, name FROM authors WHERE id < 3) x, ages g WHERE g.id = x.id;
SELECT a.name FROM authors a, prizes p WHERE p.author = a.id UNION SELECT b.title FROM books b, sales s WHERE s.book = b.id;
SELECT name FROM authors WHERE id IN (SELECT b.author FROM books b, sales s WHERE s.book = b.id);
SELECT a.name FROM authors a WHERE EXISTS (SELECT 1 FROM books b, sales s WHERE s.book = b.id AND b.author = a.id);
SELECT a.name, (SELECT sum(s.copies) FROM books b, sales s WHERE s.book = b.id AND b.author = a.id) FROM authors a;
SELECT b.title, row_number() OVER (PARTITION BY a.id ORDER BY b.id) FROM authors a, books b WHERE b.author = a.id;

-- # Commas before RIGHT JOIN and FULL JOIN

SELECT a.name, g.age, b.title FROM authors a, ages g RIGHT JOIN books b ON b.author = a.id AND g.id = a.id;
SELECT a.name, g.age, b.title FROM authors a, ages g FULL JOIN books b ON b.author = a.id AND g.id = a.id;

-- # Brackets around tables

SELECT a.name, b.title FROM (authors a CROSS JOIN books b) WHERE a.id = 3;
SELECT a.name, b.title FROM (authors a LEFT JOIN books b ON b.author = a.id);
SELECT a.name, b.title, p.prize FROM prizes p, (authors a JOIN books b ON b.author = a.id) WHERE p.author = a.id;
SELECT a.name, b.title, s.copies FROM authors a LEFT JOIN (books b JOIN sales s ON s.book = b.id) ON b.author = a.id;

-- # RIGHT JOIN

SELECT a.name, b.title FROM authors AS a RIGHT JOIN books AS b ON b.author = a.id;

-- # FULL JOIN

SELECT a.name, b.title FROM authors AS a FULL OUTER JOIN books AS b ON b.author = a.id;

-- # USING

SELECT title, prize FROM books JOIN prizes USING (author);

-- # NATURAL JOIN

SELECT name, age FROM authors NATURAL JOIN ages;

-- # A table joined to itself

SELECT x.title, y.title FROM books AS x JOIN books AS y ON x.author = y.author AND x.id < y.id;

-- # Three tables

SELECT a.name, sum(s.copies) FROM authors AS a JOIN books AS b ON b.author = a.id JOIN sales AS s ON s.book = b.id GROUP BY a.name;

-- # Columns named without their table

SELECT name, title FROM authors JOIN books ON author = authors.id;
-- SQLite refuses it: both tables have an id.
SELECT id FROM authors JOIN books ON books.author = authors.id;
