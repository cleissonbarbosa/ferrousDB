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
