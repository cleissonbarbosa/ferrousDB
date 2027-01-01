-- SELECT

CREATE TABLE sales (id INTEGER PRIMARY KEY, region TEXT, product TEXT, amount INTEGER, price REAL);
INSERT INTO sales VALUES
  (1, 'north', 'apple', 10, 1.5),
  (2, 'north', 'pear', 5, 2.0),
  (3, 'south', 'apple', 7, 1.5),
  (4, 'south', 'plum', NULL, 3.0),
  (5, 'east', 'apple', 3, 1.25),
  (6, 'east', 'pear', 8, 2.0);

-- # SELECT without FROM

SELECT 1, 'a', NULL, 2 * 3;

-- # Aggregates without FROM

SELECT count(*), max(4), count(DISTINCT 5), - 27 * count(*) + sum(3);
SELECT total(1), avg(6), group_concat('x'), sum(NULL);
SELECT count(*), max(4) WHERE 1 = 2;
SELECT count(*) AS n HAVING n > 1;
SELECT 1 AS one, count(*) GROUP BY one;
SELECT id FROM sales WHERE id = (SELECT max(4));
SELECT count(*) UNION ALL SELECT max(2) ORDER BY 1;

-- # Columns, * and aliases

SELECT * FROM sales;
SELECT product AS p, amount * price AS total FROM sales;
SELECT sales.product FROM sales;
SELECT s.product FROM sales AS s;
SELECT s.product FROM sales s;

-- # WHERE

SELECT id FROM sales WHERE amount > 5;
SELECT id FROM sales WHERE region = 'north' AND (amount < 8 OR price > 1.9);
SELECT id FROM sales WHERE amount IS NULL;
SELECT id FROM sales WHERE NOT amount > 5;

-- # ORDER BY

SELECT id, amount FROM sales ORDER BY amount DESC, id;
SELECT id FROM sales ORDER BY price, id DESC;
SELECT id, amount * price AS total FROM sales ORDER BY total, id;
SELECT id FROM sales ORDER BY lower(product), id;

-- # ORDER BY a column's place

SELECT product, id FROM sales ORDER BY 2 DESC;

-- # NULLS FIRST and NULLS LAST

SELECT id FROM sales ORDER BY amount NULLS LAST, id;

-- # LIMIT and OFFSET

SELECT id FROM sales ORDER BY id LIMIT 2;
SELECT id FROM sales ORDER BY id LIMIT 2 OFFSET 3;
-- SQLite reads LIMIT 3, 2 as LIMIT 2 OFFSET 3.
SELECT id FROM sales ORDER BY id LIMIT 3, 2;
-- A negative LIMIT is no limit in SQLite.
SELECT id FROM sales ORDER BY id LIMIT -1 OFFSET 4;

-- # DISTINCT

SELECT DISTINCT product FROM sales;
SELECT DISTINCT region, product FROM sales;

-- # Aggregates

SELECT count(*), count(amount), sum(amount), avg(amount), min(amount), max(amount) FROM sales;
SELECT sum(price), avg(price) FROM sales;
SELECT count(DISTINCT product) FROM sales;
SELECT sum(amount), max(amount) FROM sales WHERE id > 100;
SELECT count(*) FROM sales WHERE id > 100;

-- # total

SELECT total(amount) FROM sales;
SELECT total(amount) FROM sales WHERE id > 100;

-- # GROUP BY

SELECT region, count(*), sum(amount) FROM sales GROUP BY region;
SELECT region, product, count(*) FROM sales GROUP BY region, product;
SELECT product, sum(amount * price) FROM sales GROUP BY product;
SELECT length(product), count(*) FROM sales GROUP BY length(product);
SELECT region, count(*) AS n FROM sales GROUP BY region ORDER BY n DESC, region;

-- # HAVING

SELECT region, sum(amount) FROM sales GROUP BY region HAVING sum(amount) > 10;
SELECT product FROM sales GROUP BY product HAVING count(*) > 1;

-- # A column that is not grouped

-- SQLite takes it from one of the rows of the group.
SELECT region, product FROM sales WHERE product = 'apple' GROUP BY region;
-- With max, from the row that has the max.
SELECT region, product, max(amount) FROM sales GROUP BY region;

-- # group_concat and string_agg

SELECT group_concat(product) FROM sales WHERE region = 'north';
SELECT region, group_concat(product, '/') FROM sales GROUP BY region;
SELECT string_agg(product, ',') FROM sales WHERE region = 'east';
SELECT group_concat(DISTINCT product) FROM sales;
SELECT group_concat(DISTINCT product, '/') FROM sales;

-- # FILTER

SELECT count(*) FILTER (WHERE amount > 5) FROM sales;

-- # Window functions

SELECT id, row_number() OVER (ORDER BY price DESC, id) AS n FROM sales ORDER BY id;
SELECT id, sum(amount) OVER (PARTITION BY region) FROM sales;
SELECT id, rank() OVER (ORDER BY price) AS r FROM sales ORDER BY id;
SELECT id, lag(amount) OVER (ORDER BY id) AS before FROM sales ORDER BY id;
SELECT id, row_number() OVER (ORDER BY id) AS n, product, price FROM sales ORDER BY id;
SELECT sales.*, rank() OVER (ORDER BY price) AS r FROM sales ORDER BY id;
SELECT id, count(*) FILTER (WHERE amount > 5) OVER (PARTITION BY region) AS big FROM sales ORDER BY id;
SELECT sum(DISTINCT amount) OVER () FROM sales;

-- # A window function inside an expression

SELECT id, round(avg(price) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), 2) AS moving FROM sales ORDER BY id;
SELECT id, amount - lag(amount) OVER (ORDER BY id) AS change FROM sales ORDER BY id;
SELECT id, CASE WHEN row_number() OVER (PARTITION BY region ORDER BY id) = 1 THEN region ELSE '' END AS first FROM sales ORDER BY id;
SELECT region, sum(amount) AS total, round(100.0 * sum(amount) / sum(sum(amount)) OVER (), 1) AS share FROM sales GROUP BY region ORDER BY region;
SELECT id FROM sales WHERE row_number() OVER (ORDER BY id) < 3;
SELECT sum(row_number() OVER ()) OVER () FROM sales;

-- # VALUES as a query

VALUES (1, 'a'), (2, 'b');

-- # rowid

SELECT rowid, id FROM sales WHERE id < 3;
SELECT oid, _rowid_ FROM sales WHERE id = 1;
