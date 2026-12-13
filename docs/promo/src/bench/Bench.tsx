// The GIF of the benchmark: the board, the races, and the board again. The
// two logos are never cut: they leave the board to race, and come back to it.

import React from 'react';
import {AbsoluteFill, useCurrentFrame, useVideoConfig} from 'remotion';
import {Board} from './Board';
import {Race} from './Race';
import {Tile} from './Tile';
import type {BenchProps} from './data';
import {RACES} from './data';
import {ENGINES, SANS, THEMES} from './look';
import {Entry, pose} from './runner';
import {BOARD, POSTER, RACE, READY, boardAt, raceAt} from './time';

/** The races there are measures for. */
export const entriesOf = (props: BenchProps): Entry[] =>
	RACES.flatMap((spec) => {
		const row = props.rows.find((one) => one.operation === spec.operation);
		return row ? [{spec, row}] : [];
	});

export const Bench: React.FC<BenchProps> = (props) => {
	const t = useCurrentFrame() / useVideoConfig().fps;
	const theme = THEMES[props.theme];
	const entries = entriesOf(props);
	const back = boardAt(entries.length);
	const board = {rows: props.rows, orders: props.orders, notes: props.notes, theme};

	return (
		<AbsoluteFill style={{background: theme.ground, fontFamily: SANS}}>
			{t < POSTER + 0.1 ? <Board {...board} u={BOARD} gone={t - POSTER} /> : null}
			{entries.map((entry, i) => {
				const u = t - raceAt(i);
				return u >= 0 && u < RACE + (i < entries.length - 1 ? READY : 0.1) ? (
					<Race key={i} {...{entry, entries, theme, t, u}} orders={props.orders} />
				) : null;
			})}
			{t >= back ? <Board {...board} u={t - back} gone={-1} /> : null}
			{ENGINES.map((engine) => (
				<Tile key={engine} engine={engine} theme={theme} {...pose(entries, engine, t)} />
			))}
		</AbsoluteFill>
	);
};
