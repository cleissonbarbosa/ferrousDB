// Everything that was measured, in one chart: how fast FerrousDB is, where
// the speed of SQLite is 1. A longer bar is a faster one, as in the races.

import React from 'react';
import {Row, times, winner} from './data';
import {ENGINES, FIGURES, HEIGHT, LINEAR, MARGIN, NAMES, SANS, Theme, WIDTH, during, mix} from './look';
import {SEAT} from './runner';

const TOP = 142;
const LINE = 30;
const BAR = 14;
const CHART = 304;
const CHART_END = 556;

const label = (operation: string) => operation.replace(', outside a transaction', '');

export const Board: React.FC<{
	rows: Row[];
	orders: string;
	notes: string[];
	theme: Theme;
	// Seconds since it began to come in; and since it began to leave.
	u: number;
	gone: number;
}> = ({rows, orders, notes, theme, u, gone}) => {
	const speed = (row: Row) => row.sqlite.seconds / row.ferrous.seconds;
	const sorted = [...rows].sort((a, b) => speed(b) - speed(a));
	const most = Math.max(1, ...rows.map(speed));
	const unit = (CHART_END - CHART) / most;
	const out = 1 - during(gone, [0, 0.1], [0, 1], LINEAR);
	const fade = (delay: number) => during(u, [delay, delay + 0.2]) * out;
	const bottom = TOP + LINE * rows.length;
	const base: React.CSSProperties = {position: 'absolute', whiteSpace: 'pre'};

	return (
		<>
			<div style={{...base, left: MARGIN, top: 26, font: `700 27px/34px ${SANS}`, color: theme.ink, opacity: fade(0.1)}}>
				SQLite and FerrousDB, doing the same work
			</div>
			<div style={{...base, left: MARGIN, top: 64, font: `400 15px/22px ${SANS}`, color: theme.muted, opacity: fade(0.15)}}>
				{`${orders} orders, on files. The longer the bar, the faster FerrousDB is.`}
			</div>
			{ENGINES.map((engine) => (
				<div
					key={engine}
					style={{
						...base,
						left: SEAT.x[engine] - 60,
						width: 120,
						textAlign: 'center',
						top: 117,
						font: `650 14px/20px ${SANS}`,
						color: theme.ink,
						opacity: fade(0.45),
					}}
				>
					{NAMES[engine]}
				</div>
			))}

			<svg width={WIDTH} height={HEIGHT} style={{position: 'absolute', inset: 0}}>
				{sorted.map((row, i) => {
					const y = TOP + i * LINE + LINE / 2;
					const grown = during(u, [0.3 + i * 0.04, 0.95 + i * 0.04]);
					const width = Math.max(0.01, unit * speed(row) * grown);
					const r = Math.min(4, width / 2);
					const x = CHART;
					return (
						<path
							key={row.operation}
							d={`M${x} ${y - BAR / 2}h${width - r}a${r} ${r} 0 0 1 ${r} ${r}v${BAR - 2 * r}a${r} ${r} 0 0 1 ${-r} ${r}h${-(width - r)}Z`}
							fill={theme.ferrous}
							opacity={grown > 0 ? out : 0}
						/>
					);
				})}
				<g opacity={fade(0.3)}>
					<line x1={CHART} x2={CHART} y1={TOP} y2={bottom} stroke={theme.idle} strokeWidth={1} />
					<line x1={CHART + unit} x2={CHART + unit} y1={TOP - 6} y2={bottom} stroke={theme.sqlite} strokeWidth={2} />
				</g>
			</svg>
			<div
				style={{
					...base,
					left: CHART + unit - 6,
					top: 114,
					font: `400 14px/20px ${SANS}`,
					color: theme.ink,
					opacity: fade(0.35),
				}}
			>
				SQLite's speed
			</div>

			{sorted.map((row, i) => {
				const delay = 0.15 + i * 0.04;
				const y = TOP + i * LINE;
				const ahead = winner(row) === 'ferrous';
				const tip = CHART + unit * Math.max(speed(row), ahead ? 0 : 1);
				const line: React.CSSProperties = {...base, top: y, lineHeight: `${LINE}px`};
				return (
					<React.Fragment key={row.operation}>
						<div
							style={{
								...line,
								left: MARGIN,
								font: `400 16px/${LINE}px ${SANS}`,
								color: theme.ink,
								opacity: fade(delay),
								transform: `translateX(${(1 - during(u, [delay, delay + 0.2])) * -8}px)`,
							}}
						>
							{label(row.operation)}
						</div>
						<div
							style={{
								...line,
								left: tip + 8,
								font: `650 15px/${LINE}px ${SANS}`,
								color: theme.ink,
								opacity: fade(delay + 0.45),
							}}
						>
							{row.same ? 'same' : `${times(row)}× ${ahead ? 'faster' : 'slower'}`}
						</div>
						{ENGINES.map((engine) => (
							<div
								key={engine}
								style={{
									...line,
									right: WIDTH - SEAT.x[engine] - 30,
									font: `400 15px/${LINE}px ${FIGURES}`,
									color: engine === 'ferrous' ? theme.ink : theme.muted,
									opacity: fade(delay + 0.25),
								}}
							>
								{row[engine].text}
							</div>
						))}
					</React.Fragment>
				);
			})}
			<div
				style={{
					...base,
					left: MARGIN,
					top: bottom + 10,
					font: `400 12.5px/17px ${SANS}`,
					color: mix(theme.muted, theme.ground, 0.95),
					opacity: fade(0.7),
				}}
			>
				{notes.join('\n')}
			</div>
		</>
	);
};
