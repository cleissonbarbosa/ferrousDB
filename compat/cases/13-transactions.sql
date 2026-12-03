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

-- Outside a transaction, SQLite starts one.
SAVEPOINT s;
INSERT INTO t VALUES (2);
SAVEPOINT inner_one;
INSERT INTO t VALUES (3);
ROLLBACK TO inner_one;
RELEASE s;
SELECT a FROM t;
