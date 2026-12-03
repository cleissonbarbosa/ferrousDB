-- Functions

-- # lower, upper and length

SELECT lower('ABC'), upper('abc'), length('hello'), length(NULL);
SELECT length('ção');
-- SQLite's lower and upper change only ASCII letters.
SELECT upper('ção');

-- # substr and substring

SELECT substr('hello', 2, 3), substr('hello', -3);
SELECT substring('hello', 2);

-- # replace

SELECT replace('a-b-c', '-', '+');

-- # trim, ltrim and rtrim

SELECT trim('  x  ');
SELECT ltrim('xxa', 'x');
SELECT rtrim('a  ');
SELECT trim('xyaxy', 'xy');

-- # instr

SELECT instr('hello', 'l'), instr('hello', 'z');

-- # char and unicode

SELECT char(72, 105);
SELECT unicode('A');
-- FerrousDB gives NULL for what is made of NULL; SQLite takes it for the character 0.
SELECT char(65, NULL);
-- SQLite gives NULL for a text that starts with the character 0.
SELECT unicode(char(0));

-- # quote and hex

SELECT quote('it''s'), quote(1), quote(NULL);
SELECT quote(0.1), quote(-2.5);
-- FerrousDB has a BOOLEAN type, which SQLite writes as 1 or 0.
SELECT quote(1 = 1);
-- FerrousDB writes a REAL with the fewest digits that read back as the same number.
SELECT quote(1e100);
SELECT hex('AB'), hex(X'0A');

-- # concat and concat_ws

-- FerrousDB writes no number as text without CAST.
SELECT concat('a', 1, NULL);
SELECT concat('a', NULL, 'b');
SELECT concat_ws('-', 'a', 'b');

-- # printf and format

SELECT printf('%05.2f|%d|%s', 3.14159, 42, 'x');
SELECT format('%s!', 'hi');
SELECT printf('%-5s|%+d|%x|%.1f|%%', 'ab', 3, 255, 0.25);
-- FerrousDB gives NULL for what is made of NULL.
SELECT printf('%s|%d', NULL, NULL);
-- FerrousDB writes a number with %s only after CAST.
SELECT printf('%s', 12);
SELECT printf('%-05d|%+x|% d|%05s', 42, 255, 7, 'ab');
SELECT printf('%5%|%.3s|%-4d|', 'abcdef', 7);
SELECT printf('%08.3f|%+.2f|%.0f', -3.14159, 2.5, 0.5);
SELECT printf('%.4f', 100.00855);
SELECT printf('%.20f', 0.1);
SELECT printf('%d%%', 50);
-- SQLite's %s stops at a character 0.
SELECT hex(printf('%s', 'a' || char(0) || 'b'));
SELECT printf('%c', 65);
-- SQLite gives an empty string for this conversion.
SELECT printf('%F', 1.25);

-- # abs

SELECT abs(-3), abs(-2.5);

-- # round

SELECT round(2.567, 2), round(2.5), round(-2.5);
SELECT round(0.125, 2), round(2.675, 2), round(7);
SELECT round(0.49999999999999994), round(-0.5);
SELECT round(1.005, 2), round(2.345, 2), round(123.456, 1);
SELECT round(100.00855, 4);
SELECT round(1e300, 2);

-- # max and min of several values

SELECT max(1, 5, 3), min(1, 5, 3);
-- FerrousDB makes whole numbers REAL among REALs.
SELECT max(3, 2.5);
-- FerrousDB makes whole numbers REAL among REALs.
SELECT min(2, 3.5);

-- # Mathematical functions

SELECT sign(-4);
-- This SQLite is built without its mathematical functions.
SELECT ceil(1.2), floor(1.8);
-- This SQLite is built without its mathematical functions.
SELECT sqrt(16), power(2, 10);
-- This SQLite is built without its mathematical functions.
SELECT mod(7, 3);

-- # coalesce, ifnull and nullif

SELECT coalesce(NULL, NULL, 3);
SELECT nullif(1, 1), nullif(1, 2);
SELECT ifnull(NULL, 'x');
-- FerrousDB makes whole numbers REAL among REALs.
SELECT ifnull(1, 2.5);
-- FerrousDB makes whole numbers REAL among REALs.
SELECT coalesce(NULL, 1, 2.5);

-- # iif

SELECT iif(1 > 0, 'yes', 'no');
-- FerrousDB makes whole numbers REAL among REALs.
SELECT iif(1 > 0, 1, 2.5);

-- # typeof

SELECT typeof(1), typeof(1.5), typeof('a'), typeof(X'00'), typeof(NULL);
-- FerrousDB has a BOOLEAN type, which SQLite does not.
SELECT typeof(1 > 0);

-- # date, time and datetime

SELECT date('2024-03-15');
SELECT time('2024-03-15 10:20:30');
SELECT datetime('2024-03-15 10:20:30');
SELECT date('2024-03-15', '+1 month');
SELECT datetime('2024-01-31 10:20:30', '+1 month', 'start of day');
SELECT date('2024-03-15', 'weekday 0'), date('2024-03-15', 'start of year');
SELECT datetime(1710460800, 'unixepoch'), date(2460384.5);
SELECT datetime(1710460800, 'auto'), datetime(2460384.5, 'auto');
SELECT datetime(2460384.5, 'julianday');
SELECT datetime('2024-03-15T10:20:30Z'), datetime('2024-03-15 10:20:30+02:00');
SELECT datetime('2024-03-15 10:20:30', '+02:00');
SELECT datetime('2024-03-15 10:20:30', '-0001-02-03 04:05:06');
SELECT datetime('2024-03-15 10:20:30', 'end of month');
-- FerrousDB uses the last day of December 9999. SQLite gives NULL.
SELECT date('9999-12-15', 'end of month');
SELECT date('2024-01-31', '+1 month', 'floor'), date('2024-01-31', '+1 month', 'ceiling');
SELECT date('2024-03-15', 'weekday -1');
SELECT datetime('2024-03-15', 'subsec');
SELECT time('10:20:30.9999');
SELECT date('0000-01-01', '-1 day');
SELECT date(date('0000-01-01', '-1 day'));
-- SQLite gives NULL for a time before julian day 0.
SELECT date('-4713-11-24', '-1 day');
-- SQLite takes it for the first of March.
SELECT date('2024-02-30');
-- FerrousDB has no time zone but UTC. SQLite's date is the machine's local one, so only its type is read.
SELECT typeof(date('2024-03-15', 'localtime'));

-- # strftime, julianday and unixepoch

SELECT strftime('%Y-%m', '2024-03-15');
SELECT strftime('%d/%m/%Y %H:%M %j %w', '2024-03-05 07:08:09');
SELECT julianday('2024-03-15');
SELECT unixepoch('2024-03-15');
SELECT strftime('%f', '2024-03-15 10:20:30.123756');
SELECT strftime('%J', '2024-03-22 23:02:03.124');
SELECT strftime('%F', '2024-03-15');
SELECT unixepoch('2024-03-15 10:20:30.5', 'subsec');
SELECT julianday('-4713-11-24 12:00:00');

-- # The current date and time

SELECT length(CURRENT_TIMESTAMP);
SELECT length(CURRENT_DATE), length(CURRENT_TIME);

-- # json_extract

-- SQLite gives the value with the type it has in the JSON.
SELECT json_extract('{"a": {"b": [1, 2]}}', '$.a.b[1]');
SELECT json_extract('{"a": "x"}', '$.a');

-- # json_type and json_valid

SELECT json_type('{"a": 1}', '$.a');
SELECT json_valid('{"a":'), json_valid('[1]');

-- # json_object and json_array

SELECT json_object('a', 1, 'b', 'x');
SELECT json_array(1, 'two', NULL);
-- FerrousDB has a BOOLEAN type, which SQLite writes as 1 or 0.
SELECT json_array(1 = 1);
-- FerrousDB has a BOOLEAN type, which SQLite writes as 1 or 0.
SELECT json_object('a', 1 = 0);
-- FerrousDB writes a REAL with the fewest digits that read back as the same number.
SELECT json_array(1e-5);

-- # json and json_array_length

SELECT json('{ "a" : 1 }');
SELECT json_array_length('[1, 2, 3]');

-- # -> and ->>

SELECT '{"a": 2}' -> '$.a';
SELECT '{"a": "x"}' ->> '$.a';
SELECT '{"a": [1, 2]}' -> 'a', '[1, 2, 3]' -> -1;
-- FerrousDB gives TEXT, as JSON_EXTRACT does.
SELECT '{"a": 2}' ->> '$.a';
-- FerrousDB gives TEXT, so '9' is the larger.
SELECT max('{"n": 9}' ->> '$.n', '{"n": 10}' ->> '$.n');
-- FerrousDB gives TEXT, which is equal to '2'; SQLite's INTEGER 2 is not.
SELECT '{"a": [1, 2]}' ->> '$.a[1]' = '2';
SELECT CAST('{"n": 9}' ->> '$.n' AS INTEGER) < CAST('{"n": 10}' ->> '$.n' AS INTEGER);
SELECT '{"a": 1}' -> '';

-- # json_each

SELECT value FROM json_each('[1, 2, 3]');

-- # randomblob and random

SELECT length(randomblob(16));
SELECT random() BETWEEN -9223372036854775808 AND 9223372036854775807;
