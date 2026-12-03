-- Transactions

CREATE TABLE t (a INTEGER);
INSERT INTO t VALUES (1);

-- # BEGIN and COMMIT

BEGIN;
INSERT INTO t VALUES (2);
UPDATE t SET a = a * 10;
COMMIT;
SELECT a FROM t;

-- # ROLLBACK

BEGIN;
INSERT INTO t VALUES (2);
DELETE FROM t WHERE a = 1;
ROLLBACK;
SELECT a FROM t;

-- # BEGIN DEFERRED, IMMEDIATE and EXCLUSIVE

BEGIN DEFERRED;
COMMIT;
BEGIN IMMEDIATE;
COMMIT;
BEGIN EXCLUSIVE TRANSACTION;
END TRANSACTION;

-- # A statement that fails in a transaction

BEGIN;
INSERT INTO t VALUES (2);
-- SQLite refuses it, and keeps the transaction open.
INSERT INTO nothing VALUES (1);
INSERT INTO t VALUES (3);
COMMIT;
SELECT a FROM t;

-- # Tables made in a transaction

BEGIN;
CREATE TABLE u (b TEXT);
INSERT INTO u VALUES ('x');
ROLLBACK;
-- SQLite refuses it: u was never made.
SELECT * FROM u;

-- # BEGIN in a transaction, COMMIT outside one

BEGIN;
-- SQLite refuses it.
BEGIN;
COMMIT;
-- SQLite refuses it.
COMMIT;
-- SQLite refuses it.
ROLLBACK;

-- # SAVEPOINT, RELEASE and ROLLBACK TO

-- An outer savepoint opens a transaction.
SAVEPOINT s;
INSERT INTO t VALUES (2);
SAVEPOINT inner_one;
INSERT INTO t VALUES (3);
SAVEPOINT later;
INSERT INTO t VALUES (4);
ROLLBACK TRANSACTION TO SAVEPOINT inner_one;
-- Rolling back removed the later savepoint.
RELEASE later;
INSERT INTO t VALUES (5);
ROLLBACK TO inner_one;
RELEASE SAVEPOINT s;
SELECT a FROM t ORDER BY a;

-- # Savepoints with the same name

BEGIN;
SAVEPOINT repeated;
INSERT INTO t VALUES (6);
SAVEPOINT RePeAtEd;
INSERT INTO t VALUES (7);
RELEASE repeated;
SELECT a FROM t ORDER BY a;
ROLLBACK TO REPEATED;
RELEASE repeated;
INSERT INTO t VALUES (8);
ROLLBACK;
SELECT a FROM t ORDER BY a;
