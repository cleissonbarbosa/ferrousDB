// The work under a runner: what is done is in its color, what is left is grey.

import React from 'react';
import {random} from 'remotion';
import type {Work} from './data';
import {Engine, MONO, OUT, SANS, Theme, during, mix} from './look';
import {CORNER} from './Tile';
import {FINISH, START, TILE} from './runner';

const FROM = START + 42;
const TO = FINISH - 42;
const STATUSES = ['new', 'paid', 'sent', 'done'];
const PITCH = 14;

type Props = {
	engine: Engine;
	theme: Theme;
	work: Work;
	y: number;
	// Where the runner is, from 0 to 1.
	at: number;
	// Seconds since the start, which go on after the end; and how many of them
	// the runner takes.
	ran: number;
	took: number;
};

/** Seconds since the runner passed `x`; under 0 if it has not. */
const since = (x: number, {ran, took}: Props) => ran - ((x - START) / (FINISH - START)) * took;

const columns = (pitch: number) => {
	const count = Math.floor((TO - FROM) / pitch);
	const left = FROM + (TO - FROM - count * pitch) / 2;
	return Array.from({length: count}, (_, i) => left + i * pitch);
};

/** Orders of every status, mixed, that fall in their groups. */
const Groups: React.FC<Props> = (props) => {
	const {engine, theme, y, at} = props;
	return (
	<>
		{columns(PITCH).map((x, c) => {
			const order = STATUSES.map((_, i) => i).sort((a, b) => random(`${c}-${a}`) - random(`${c}-${b}`));
			const age = since(x + PITCH / 2, props);
			const k = during(age, [0, 0.22]);
			return order.map((status, r) => {
				const row = r + (status - r) * k;
				const strength = [1, 0.74, 0.5, 0.3][status];
				return (
					<rect
						key={`${c}-${status}`}
						x={x + 1}
						y={y - 2 * 16 + row * 16 + 2}
						width={PITCH - 2}
						height={12}
						rx={2}
						fill={age >= 0 ? mix(theme[engine], theme.ground, strength) : mix(theme.idle, theme.ground, 0.35 + strength * 0.65)}
					/>
				);
			});
		})}
		{STATUSES.map((name, i) => (
			<text
				key={name}
				x={FROM - 8}
				y={y - 2 * 16 + i * 16 + 12.5}
				textAnchor="end"
				fontFamily={SANS}
				fontSize={13}
				fill={theme.muted}
				opacity={during(at, [0.1, 0.2])}
			>
				{name}
			</text>
		))}
	</>
	);
};

/** Orders written one after the other, where there was nothing. */
const Load: React.FC<Props> = (props) => {
	const {engine, theme, y} = props;
	return (
	<>
		{columns(PITCH).map((x, c) =>
			STATUSES.map((_, r) => {
				const age = since(x + PITCH / 2, props) - r * 0.02;
				const k = during(age, [0, 0.16]);
				const size = 4 + 8 * k;
				return (
					<rect
						key={`${c}-${r}`}
						x={x + PITCH / 2 - (size + (k > 0 ? 0 : -1)) / 2}
						y={y - 2 * 16 + r * 16 + 8 - size / 2}
						width={size}
						height={size}
						rx={2}
						fill={age >= 0 ? theme[engine] : theme.line}
					/>
				);
			}),
		)}
	</>
	);
};

/** SQLite goes through the pages of an index; FerrousDB has one thing to read. */
const Count: React.FC<Props & {orders: string}> = (props) => {
	const {engine, theme, y, at, orders} = props;
	if (engine === 'ferrous') {
		const on = at >= 1;
		// The count, on a label as wide as it is.
		const wide = orders.length * 10 + 22;
		const label = TO - 8 - wide;
		return (
			<>
				<line x1={FROM} x2={label - 8} y1={y} y2={y} stroke={theme.line} strokeWidth={2} />
				<line
					x1={FROM}
					x2={Math.max(FROM, Math.min(label - 8, START + (FINISH - START) * at))}
					y1={y}
					y2={y}
					stroke={theme.ferrous}
					strokeWidth={2}
				/>
				<rect
					x={label}
					y={y - 18}
					width={wide}
					height={36}
					rx={6}
					fill={on ? theme.ferrous : theme.ground}
					stroke={on ? theme.ferrous : theme.idle}
					strokeWidth={1.5}
				/>
				<text
					x={label + wide / 2}
					y={y + 5.5}
					textAnchor="middle"
					fontFamily={MONO}
					fontWeight={600}
					fontSize={16}
					fill={on ? theme.ground : theme.muted}
				>
					{orders}
				</text>
			</>
		);
	}
	const pitch = 21;
	return (
		<>
			{columns(pitch).map((x, i) => {
				const age = since(x + pitch / 2, props);
				const on = age >= 0;
				const dip = on ? 4 * (1 - during(age, [0, 0.25])) : 0;
				const lines = on ? theme.ground : theme.idle;
				return (
					<g key={i} transform={`translate(${x + 2} ${y - 13 - dip})`}>
						<path
							d="M2 0H11.5L17 5.5V24A2 2 0 0 1 15 26H2A2 2 0 0 1 0 24V2A2 2 0 0 1 2 0Z"
							fill={on ? theme.sqlite : theme.ground}
							stroke={on ? theme.sqlite : theme.idle}
							strokeWidth={1.5}
						/>
						<path d="M4 11H13M4 15.5H13M4 20H10" stroke={lines} strokeWidth={1.5} strokeLinecap="round" />
					</g>
				);
			})}
		</>
	);
};

/** The stops at the disk, and the one that is being waited for. */
const Flush: React.FC<Props & {stops: string[]}> = ({engine, theme, y, at, stops}) => {
	const here = START + (FINISH - START) * at;
	return (
		<>
			<line x1={START + 38} x2={FINISH} y1={y} y2={y} stroke={theme.line} strokeWidth={2} />
			<line x1={START + 38} x2={Math.max(START + 38, here)} y1={y} y2={y} stroke={theme[engine]} strokeWidth={2} />
			{stops.map((name, i) => {
				const x = START + ((FINISH - START) * (i + 1)) / stops.length;
				const passed = at > (i + 1) / stops.length + 0.001 || at >= 1;
				const color = passed ? theme[engine] : theme.idle;
				return (
					<g key={i}>
						{/* The platter of a disk. */}
						<circle cx={x} cy={y} r={17} fill={passed ? color : theme.ground} stroke={color} strokeWidth={2} />
						<circle cx={x} cy={y} r={5} fill={theme.ground} stroke={passed ? theme.ground : color} strokeWidth={2} />
						<text x={x} y={y + 52} textAnchor="middle" fontFamily={SANS} fontSize={14} fill={theme.muted}>
							{name}
						</text>
					</g>
				);
			})}
		</>
	);
};

/** Around the tile that waits for the disk, how much of the wait is over. */
export const Wait: React.FC<{x: number; y: number; done: number; color: string; theme: Theme}> = ({
	x,
	y,
	done,
	color,
	theme,
}) => {
	const size = TILE + 10;
	const shape = {
		x: x - size / 2,
		y: y - size / 2,
		width: size,
		height: size,
		rx: TILE * CORNER + 5,
		fill: 'none',
		strokeWidth: 4,
	};
	return (
		<>
			<rect {...shape} stroke={theme.line} />
			<rect {...shape} stroke={color} pathLength={1} strokeDasharray={`${done} 2`} />
		</>
	);
};

export const Track: React.FC<Props & {orders: string}> = (props) => {
	const {work, engine} = props;
	switch (work.kind) {
		case 'group':
			return <Groups {...props} />;
		case 'load':
			return <Load {...props} />;
		case 'count':
			return <Count {...props} />;
		case 'flush':
			return <Flush {...props} stops={work.stops[engine]} />;
	}
};

/** Where the runner is expected, and the ring that goes out when it lands. */
export const Dock: React.FC<{theme: Theme; y: number; color: string; landed: number}> = ({theme, y, color, landed}) => {
	const k = during(landed, [0, 0.45], [0, 1], OUT);
	const square = (size: number) => ({
		x: FINISH - size / 2,
		y: y - size / 2,
		width: size,
		height: size,
		rx: size * CORNER,
		fill: 'none',
	});
	return (
		<>
			<rect {...square(TILE)} stroke={theme.idle} strokeWidth={1.5} />
			{landed >= 0 && k < 1 ? (
				<rect {...square(TILE + 34 * k)} stroke={mix(color, theme.ground, 1 - k)} strokeWidth={3} />
			) : null}
		</>
	);
};
