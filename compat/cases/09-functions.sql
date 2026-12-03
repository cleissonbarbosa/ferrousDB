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

-- # instr

SELECT instr('hello', 'l'), instr('hello', 'z');

-- # char and unicode

SELECT char(72, 105);
SELECT unicode('A');

-- # quote and hex

SELECT quote('it''s'), quote(1), quote(NULL);
SELECT hex('AB'), hex(X'0A');

-- # concat and concat_ws

SELECT concat('a', 1, NULL);
SELECT concat_ws('-', 'a', 'b');

-- # printf and format

SELECT printf('%05.2f|%d|%s', 3.14159, 42, 'x');
SELECT format('%s!', 'hi');

-- # abs

SELECT abs(-3), abs(-2.5);

-- # round

SELECT round(2.567, 2), round(2.5), round(-2.5);

-- # max and min of several values

SELECT max(1, 5, 3), min(1, 5, 3);

-- # Mathematical functions

SELECT sign(-4);
SELECT ceil(1.2), floor(1.8);
SELECT sqrt(16), power(2, 10);
SELECT mod(7, 3);

-- # coalesce, ifnull and nullif

SELECT coalesce(NULL, NULL, 3);
SELECT nullif(1, 1), nullif(1, 2);
SELECT ifnull(NULL, 'x');

-- # iif

SELECT iif(1 > 0, 'yes', 'no');

-- # typeof

SELECT typeof(1), typeof(1.5), typeof('a'), typeof(X'00'), typeof(NULL);

-- # date, time and datetime

SELECT date('2024-03-15');
SELECT time('2024-03-15 10:20:30');
SELECT datetime('2024-03-15 10:20:30');
SELECT date('2024-03-15', '+1 month');

-- # strftime, julianday and unixepoch

SELECT strftime('%Y-%m', '2024-03-15');
SELECT julianday('2024-03-15');
SELECT unixepoch('2024-03-15');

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

-- # json and json_array_length

SELECT json('{ "a" : 1 }');
SELECT json_array_length('[1, 2, 3]');

-- # -> and ->>

SELECT '{"a": 2}' -> '$.a';
SELECT '{"a": "x"}' ->> '$.a';

-- # json_each

SELECT value FROM json_each('[1, 2, 3]');

-- # randomblob and random

SELECT length(randomblob(16));
SELECT random() BETWEEN -9223372036854775808 AND 9223372036854775807;
