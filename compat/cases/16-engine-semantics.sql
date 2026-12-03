-- Deliberate differences in engine semantics

CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE b (id INTEGER PRIMARY KEY, name TEXT);
INSERT INTO a VALUES (1, 'z'), (2, 'x');
INSERT INTO b VALUES (1, 'b'), (2, 'a');

-- # REAL cast to TEXT

-- FerrousDB uses the shortest representation that reads back as the same number.
SELECT CAST(1e16 AS TEXT) AS written;

-- # HEX of NULL

-- FerrousDB propagates NULL and SQLite returns empty text.
SELECT HEX(NULL) AS written;

-- # ORDER BY result-column name

-- FerrousDB resolves name to the result column b.name even without AS.
SELECT a.id AS id, b.name FROM a JOIN b ON a.id = b.id ORDER BY name;
SELECT a.id AS id, b.name AS selected_name FROM a JOIN b ON a.id = b.id ORDER BY selected_name;

-- # Untyped view column

-- FerrousDB requires each view column to have a type.
CREATE VIEW untyped AS SELECT NULL % 3 AS c FROM a;
CREATE VIEW typed AS SELECT CAST(NULL AS INTEGER) AS c FROM a;

-- # Dropping the last regular column

CREATE TABLE generated_only (a REAL, b TEXT GENERATED ALWAYS AS ('') VIRTUAL);
-- FerrousDB allows the table to keep only its generated column.
ALTER TABLE generated_only DROP COLUMN a;

-- # Constant SET with no matching row

CREATE TABLE numbers (id INTEGER PRIMARY KEY, i INTEGER, r REAL);
INSERT INTO numbers VALUES (1, 7, 2.5);
-- FerrousDB validates a constant SET value even for an empty result.
UPDATE numbers SET i = CAST('x' AS INTEGER) WHERE 1 = 0;
-- This INTEGER is not representable exactly as a REAL.
UPDATE numbers SET r = 9007199254740993 WHERE 1 = 0;
SELECT id, i, r FROM numbers;

-- # Foreign keys inside a trigger

PRAGMA foreign_keys = ON;
CREATE TABLE events (id INTEGER PRIMARY KEY);
CREATE TABLE tree (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES tree (id));
CREATE TRIGGER store_event AFTER INSERT ON events
BEGIN
    INSERT INTO tree (id, parent) VALUES (NEW.id, 3);
END;
-- FerrousDB checks the foreign key after each trigger statement. SQLite sees parent 3 at the end of the outer INSERT.
INSERT INTO events VALUES (19), (20), (3);
SELECT id, parent FROM tree ORDER BY id;
