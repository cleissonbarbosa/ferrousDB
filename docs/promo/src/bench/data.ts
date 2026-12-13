// What `compat/tools/bench_gif.py` reads from the benchmark, and the races
// that are made of it. Who wins, and by how much, always comes from the data.

import type {Engine} from './look';

export type Measure = {text: string; seconds: number};
export type Row = {
	operation: string;
	sqlite: Measure;
	ferrous: Measure;
	// The two took the same time, as far as the benchmark prints it.
	same: boolean;
};
export type BenchProps = {
	theme: 'light' | 'dark';
	orders: string;
	rows: Row[];
	notes: string[];
};

/** How a race shows the work: rows that are put in groups, stops at the disk,
 * pages that are read, or rows that are written. */
export type Work =
	| {kind: 'group'}
	| {kind: 'flush'; stops: Record<Engine, string[]>}
	| {kind: 'count'}
	| {kind: 'load'};

export type RaceSpec = {
	operation: string;
	title: (orders: string) => string;
	sql: string;
	how?: Record<Engine, string>;
	work: Work;
};

// The statements are those of `compat/src/bench.rs`. What a race says of how
// each one works was seen, not assumed. The stops are the calls of `fsync` of
// one INSERT, timed one by one: the pages of the journal, its header and the
// database take the same time each, and so does the log. SQLite also flushes
// the folder of the journal, which took a thousandth of a millisecond and is
// not shown. The plans are SQLite's `SCAN orders USING COVERING INDEX` and
// FerrousDB's `O1TableCount`.
export const RACES: RaceSpec[] = [
	{
		operation: 'GROUP BY',
		title: (orders) => `Group ${orders} orders by status`,
		sql: 'SELECT status, count(*), sum(total) FROM orders GROUP BY status',
		work: {kind: 'group'},
	},
	{
		operation: 'INSERT one row, outside a transaction',
		title: () => 'Save one new order',
		sql: "INSERT INTO orders VALUES (?1, 1, 10.0, 'new')",
		how: {
			sqlite: 'waits for the disk 3 times, with its rollback journal',
			ferrous: 'waits for the disk once, with its write-ahead log',
		},
		work: {kind: 'flush', stops: {sqlite: ['journal', 'journal header', 'database'], ferrous: ['log']}},
	},
	{
		operation: 'Open the file and count the rows',
		title: (orders) => `Open the file and count ${orders} orders`,
		sql: 'SELECT count(*) FROM orders',
		how: {
			sqlite: 'reads an index from end to end',
			ferrous: 'reads the count it keeps',
		},
		work: {kind: 'count'},
	},
	{
		operation: 'Load the rows, in one transaction',
		title: (orders) => `Load ${orders} orders in one transaction`,
		sql: 'INSERT INTO orders VALUES (?1, ?2, ?3, ?4)',
		work: {kind: 'load'},
	},
];

export const slower = (row: Row) => Math.max(row.sqlite.seconds, row.ferrous.seconds);

/** The part of the race's time that this one takes: 1 for the slower. */
export const share = (row: Row, engine: Engine) => row[engine].seconds / slower(row);

export const winner = (row: Row): Engine | undefined =>
	row.same ? undefined : row.ferrous.seconds < row.sqlite.seconds ? 'ferrous' : 'sqlite';

/** "2.6", as the README and the benchmark say it. */
export const times = (row: Row) =>
	(slower(row) / Math.min(row.sqlite.seconds, row.ferrous.seconds)).toFixed(1);

/** What a clock that has run for `seconds` shows, in the unit and with the
 * decimals of `final`, which it stops at. */
export const reading = (seconds: number, final: Measure) => {
	if (seconds >= final.seconds) return final.text;
	const [number, unit] = final.text.split(' ');
	const decimals = number.split('.')[1]?.length ?? 0;
	const scale = final.seconds / parseFloat(number.replace(/,/g, ''));
	return `${(seconds / scale).toFixed(decimals)} ${unit}`;
};

/** How many times slower than life, with two figures. */
export const slowdown = (shown: number, row: Row) => {
	const exact = shown / slower(row);
	const step = 10 ** (Math.floor(Math.log10(exact)) - 1);
	return (Math.round(exact / step) * step).toLocaleString('en-US');
};
