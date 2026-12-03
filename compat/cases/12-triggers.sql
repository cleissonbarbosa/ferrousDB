-- Triggers

CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER);
CREATE TABLE log (what TEXT, id INTEGER, value INTEGER);
INSERT INTO accounts VALUES (1, 100), (2, 50);
CREATE TABLE small (n INTEGER CHECK (n < 100));
CREATE VIEW rich AS SELECT id, balance FROM accounts WHERE balance > 60;

-- # AFTER INSERT

CREATE TRIGGER logged AFTER INSERT ON accounts FOR EACH ROW BEGIN
  INSERT INTO log VALUES ('insert', NEW.id, NEW.balance);
END;
INSERT INTO accounts VALUES (3, 10), (4, 20);
SELECT * FROM log;

-- # AFTER UPDATE, with OLD and NEW

CREATE TRIGGER changed AFTER UPDATE ON accounts BEGIN
  INSERT INTO log VALUES ('update', NEW.id, NEW.balance - OLD.balance);
END;
UPDATE accounts SET balance = balance + 5;
SELECT * FROM log;

-- # AFTER UPDATE OF a column

CREATE TRIGGER only_balance AFTER UPDATE OF balance ON accounts BEGIN
  INSERT INTO log VALUES ('balance', NEW.id, NEW.balance);
END;
UPDATE accounts SET id = id WHERE id = 1;
UPDATE accounts SET balance = 0 WHERE id = 2;
SELECT * FROM log;

-- # AFTER DELETE

CREATE TRIGGER removed AFTER DELETE ON accounts BEGIN
  INSERT INTO log VALUES ('delete', OLD.id, OLD.balance);
END;
DELETE FROM accounts WHERE balance < 80;
SELECT * FROM log;

-- # WHEN

CREATE TRIGGER big AFTER INSERT ON accounts WHEN NEW.balance > 500 BEGIN
  INSERT INTO log VALUES ('big', NEW.id, NEW.balance);
END;
INSERT INTO accounts VALUES (5, 1000), (6, 1);
SELECT * FROM log;

-- # Triggers with several statements

CREATE TRIGGER twice AFTER INSERT ON accounts BEGIN
  INSERT INTO log VALUES ('first', NEW.id, 1);
  UPDATE accounts SET balance = balance * 2 WHERE id = NEW.id;
END;
INSERT INTO accounts VALUES (7, 3);
SELECT * FROM log;
SELECT balance FROM accounts WHERE id = 7;

-- # A trigger that fails undoes the statement

CREATE TRIGGER kept_small AFTER INSERT ON accounts BEGIN
  INSERT INTO small VALUES (NEW.balance);
END;
-- SQLite refuses it, and keeps neither row.
INSERT INTO accounts VALUES (10, 1), (11, 500);
SELECT count(*) FROM accounts;

-- # BEFORE

CREATE TRIGGER early BEFORE INSERT ON accounts BEGIN
  INSERT INTO log VALUES ('before', NEW.id, NEW.balance);
END;
INSERT INTO accounts VALUES (8, 8);
SELECT * FROM log;

-- # RAISE

CREATE TRIGGER guard BEFORE DELETE ON accounts BEGIN
  SELECT RAISE(ABORT, 'accounts are kept');
END;
-- SQLite refuses it with the trigger's message.
DELETE FROM accounts;

-- # INSTEAD OF, on a view

CREATE TRIGGER into_rich INSTEAD OF INSERT ON rich BEGIN
  INSERT INTO accounts VALUES (NEW.id, NEW.balance);
END;
INSERT INTO rich VALUES (9, 900);
SELECT * FROM accounts;

-- # DROP TRIGGER

CREATE TRIGGER logged AFTER INSERT ON accounts BEGIN
  INSERT INTO log VALUES ('insert', NEW.id, NEW.balance);
END;
DROP TRIGGER logged;
DROP TRIGGER IF EXISTS logged;
INSERT INTO accounts VALUES (12, 1);
SELECT count(*) FROM log;
