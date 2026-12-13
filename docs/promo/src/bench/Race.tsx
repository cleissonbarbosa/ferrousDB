// One race: the same statement in both, each on its lane. A runner is as far
// along as the share of its own time that has passed, so when one is done the
// place of the other says how far behind it is.

import React from 'react';
import {Dock, Track, Wait} from './Track';
import {Tile} from './Tile';
import {reading, share, slowdown, slower, times, winner} from './data';
import {ENGINES, FIGURES, HEIGHT, LINEAR, MARGIN, MONO, NAMES, SANS, Theme, WIDTH, during} from './look';
import {Entry, FINISH, LANE, START, place, pose} from './runner';
import {RACE, READY, RUN} from './time';

const VERDICT = 462;

export const Race: React.FC<{
	entry: Entry;
	entries: Entry[];
	theme: Theme;
	orders: string;
	t: number;
	// Seconds since this race began.
	u: number;
}> = ({entry, entries, theme, orders, t, u}) => {
	const {spec, row} = entry;
	const won = winner(row);
	const over = READY + RUN;
	const last = entry === entries[entries.length - 1];
	const clip = `sweep-${entries.indexOf(entry)}`;
	// Words come and go in a few pictures; a GIF keeps every step of a fade.
	const left = 1 - during(u, [RACE, RACE + 0.1], [0, 1], LINEAR);
	const enter = (delay: number) => during(u, [0.16 + delay, 0.36 + delay]);
	const text = (delay: number): React.CSSProperties => ({
		position: 'absolute',
		opacity: enter(delay) * left,
		transform: `translateY(${(1 - enter(delay)) * 10 - (1 - left) * 8}px)`,
		whiteSpace: 'pre',
	});
	const verdict = during(u, [over + 0.1, over + 0.36]);

	return (
		<>
			<div style={{...text(0), left: MARGIN, top: 26, font: `700 27px/34px ${SANS}`, color: theme.ink}}>
				{spec.title(orders)}
			</div>
			<div style={{...text(0.05), left: MARGIN, top: 64, font: `400 15px/22px ${MONO}`, color: theme.muted}}>
				{spec.sql}
			</div>

			<svg width={WIDTH} height={HEIGHT} style={{position: 'absolute', inset: 0}} opacity={last ? left : 1}>
				{ENGINES.map((engine) => {
					// On its way back to the start, a runner takes away the race
					// that was and leaves behind it the one that comes.
					// The first one waits for the board to be gone.
					const sweep = entry === entries[0] && u < 0.14 ? WIDTH : pose(entries, engine, t).x;
					const [from, to] = u < READY ? [sweep, WIDTH] : u >= RACE && !last ? [0, sweep] : [0, WIDTH];
					const {at, wait} = place(entry, engine, u);
					const took = RUN * share(row, engine);
					const y = LANE[engine];
					return (
						<g key={engine} clipPath={`url(#${clip}-${engine})`}>
							<clipPath id={`${clip}-${engine}`}>
								<rect x={from} y={0} width={Math.max(0, to - from)} height={HEIGHT} />
							</clipPath>
							<Dock theme={theme} y={y} color={theme[engine]} landed={u - READY - took} />
							<Track {...{engine, theme, orders, at, took, y}} work={spec.work} ran={u - READY} />
							{wait === undefined ? null : (
								<Wait x={pose(entries, engine, t).x} y={y} done={wait} color={theme[engine]} theme={theme} />
							)}
						</g>
					);
				})}
			</svg>

			{ENGINES.map((engine, i) => {
				const measure = row[engine];
				const ran = Math.max(0, u - READY) / RUN;
				const done = ran >= share(row, engine);
				return (
					<React.Fragment key={engine}>
						<div style={{...text(0.06 + i * 0.04), left: MARGIN, top: LANE[engine] - 70, lineHeight: '28px'}}>
							<span style={{font: `650 20px/28px ${SANS}`, color: theme.ink}}>{NAMES[engine]}</span>
							{spec.how ? (
								<span style={{font: `400 16px/28px ${SANS}`, color: theme.muted}}>{`   ${spec.how[engine]}`}</span>
							) : null}
						</div>
						<div
							style={{
								...text(0.06 + i * 0.04),
								right: MARGIN,
								top: LANE[engine] - 74,
								font: `${done ? 700 : 500} 27px/34px ${FIGURES}`,
								color: done ? theme.ink : theme.muted,
							}}
						>
							{reading(ran * slower(row), measure)}
						</div>
					</React.Fragment>
				);
			})}

			{won && spec.work.kind !== 'flush' ? <Mark {...{entry, theme, u, won, opacity: left}} /> : null}

			<div
				style={{
					position: 'absolute',
					left: MARGIN,
					top: VERDICT - 28,
					display: 'flex',
					alignItems: 'center',
					opacity: verdict * left,
					transform: `translateY(${(1 - verdict) * 14 - (1 - left) * 8}px)`,
				}}
			>
				{won ? (
					<div style={{position: 'relative', width: 72, height: 56}}>
						<Tile engine={won} theme={theme} x={28} y={28} size={56} />
					</div>
				) : null}
				<span style={{font: `700 40px/56px ${SANS}`, color: theme.ink, whiteSpace: 'pre'}}>
					{won ? `${NAMES[won]} is ${times(row)}× faster` : 'Both take the same time'}
				</span>
			</div>
			<div
				style={{
					...text(0.1),
					right: MARGIN,
					top: VERDICT + 2,
					textAlign: 'right',
					font: `400 14px/20px ${SANS}`,
					color: theme.muted,
				}}
			>
				{`slowed down\n${slowdown(RUN, row)} times`}
			</div>
		</>
	);
};

/** On the lane of the slower one, where it was when the other was done. */
const Mark: React.FC<{entry: Entry; theme: Theme; u: number; won: 'sqlite' | 'ferrous'; opacity: number}> = ({
	entry: {row},
	theme,
	u,
	won,
	opacity,
}) => {
	const lost = won === 'sqlite' ? 'ferrous' : 'sqlite';
	const at = READY + RUN * share(row, won);
	const k = during(u, [at, at + 0.2]);
	if (u < at) return null;
	const x = START + (FINISH - START) * share(row, won);
	const y = LANE[lost];
	// The words go on the side that has room.
	const before = x > WIDTH / 2;
	return (
		<div style={{opacity: k * opacity}}>
			<svg width={WIDTH} height={HEIGHT} style={{position: 'absolute', inset: 0}}>
				<line x1={x} x2={x} y1={y - 38 * k} y2={y + 54 * k} stroke={theme.ground} strokeWidth={6} />
				<line x1={x} x2={x} y1={y - 38 * k} y2={y + 54 * k} stroke={theme.ink} strokeWidth={2} />
			</svg>
			<div
				style={{
					position: 'absolute',
					top: y + 36,
					...(before ? {right: WIDTH - x + 8} : {left: x + 8}),
					font: `400 15px/20px ${SANS}`,
					color: theme.ink,
					whiteSpace: 'pre',
				}}
			>
				{`${NAMES[lost]} was here when ${NAMES[won]} finished`}
			</div>
		</div>
	);
};
