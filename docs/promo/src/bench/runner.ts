// Where the two logos are, at any time: on the board, at the start of a race,
// running it, or docked at its end.

import type {RaceSpec, Row} from './data';
import {share} from './data';
import {Engine, IN_OUT, LINEAR, OUT, during} from './look';
import {POSTER, RACE, READY, RUN, boardAt, raceAt} from './time';

export const TILE = 60;
export const START = 62;
export const FINISH = 778;
export const LANE: Record<Engine, number> = {sqlite: 196, ferrous: 342};

/** Where the logos are on the board, over the column of their times. */
export const SEAT = {
	size: 32,
	y: 98,
	x: {sqlite: 688, ferrous: 778} as Record<Engine, number>,
};

export type Pose = {
	x: number;
	y: number;
	size: number;
	lift: number;
	turn: number;
	scale: number;
	// How much of the wait at a stop is over; nothing when it is not waiting.
	wait?: number;
};

export type Entry = {spec: RaceSpec; row: Row};

/** How far along its race, from 0 to 1, after `u` seconds of it. */
export const progress = (row: Row, engine: Engine, u: number) =>
	Math.min(1, Math.max(0, (u - READY) / (RUN * share(row, engine))));

/** A runner that stops at the disk goes fast from one stop to the next: the
 * time of a commit goes in waiting. */
const DASH = 0.17;

export const place = ({spec, row}: Entry, engine: Engine, u: number) => {
	const p = progress(row, engine, u);
	if (spec.work.kind !== 'flush') return {at: p, moving: p > 0 && p < 1, wait: undefined};
	const stops = spec.work.stops[engine].length;
	const leg = (RUN * share(row, engine)) / stops;
	const dash = Math.min(0.45, DASH / leg);
	const index = Math.min(stops - 1, Math.floor(p * stops));
	const part = p * stops - index;
	const moving = p > 0 && part < dash;
	return {
		at: p === 0 ? 0 : (index + IN_OUT(Math.min(1, part / dash))) / stops,
		moving,
		wait: p > 0 && p < 1 && !moving ? (part - dash) / (1 - dash) : undefined,
	};
};

// The horse gallops and the feather glides.
const GALLOP = 0.3;

const gait = (engine: Engine, since: number) => {
	if (engine === 'ferrous') {
		const beat = (since / GALLOP) * Math.PI;
		return {lift: Math.abs(Math.sin(beat)) * 7, turn: Math.sin(beat * 2) * 4};
	}
	return {lift: 2 + Math.sin(since * 7) * 2, turn: 4 + Math.sin(since * 5) * 1.5};
};

export const pose = (entries: Entry[], engine: Engine, t: number): Pose => {
	const seat: Pose = {x: SEAT.x[engine], y: SEAT.y, size: SEAT.size, lift: 0, turn: 0, scale: 1};
	const dock: Pose = {x: FINISH, y: LANE[engine], size: TILE, lift: 0, turn: 0, scale: 1};
	const between = (from: Pose, to: Pose, k: number): Pose => ({
		...to,
		x: from.x + (to.x - from.x) * k,
		y: from.y + (to.y - from.y) * k,
		size: from.size + (to.size - from.size) * k,
	});

	if (t < POSTER) return seat;
	const end = boardAt(entries.length);
	if (t >= end) return between(dock, seat, during(t, [end, end + 0.6], [0, 1], IN_OUT));

	const index = Math.min(entries.length - 1, Math.floor((t - POSTER) / RACE));
	const u = t - raceAt(index);
	const start = {...dock, x: START};
	const entry = entries[index];
	const {at, moving, wait} = place(entry, engine, u);
	if (u < READY) {
		// To the start, and a step back before the race.
		const k = during(u, [0.02, READY - 0.14], [0, 1], IN_OUT);
		const back = during(u, [READY - 0.14, READY], [0, 5], LINEAR);
		const here = between(index === 0 ? seat : dock, start, k);
		return {...here, x: here.x - back, turn: -back * 0.8};
	}
	const took = READY + RUN * share(entry.row, engine);
	const done = u - took;
	if (done >= 0) {
		// It lands in its place at the end, and settles.
		return {...dock, scale: 1 + 0.12 * Math.exp(-done * 9) * Math.cos(done * 16), turn: -5 * Math.exp(-done * 10)};
	}
	const x = START + (FINISH - START) * at - during(u, [READY, READY + 0.1], [5, 0], OUT);
	return {...dock, x, wait, ...(moving ? gait(engine, u - READY) : {lift: 0, turn: 0})};
};
