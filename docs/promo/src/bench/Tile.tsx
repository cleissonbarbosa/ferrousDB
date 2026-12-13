// The logos. Both are shown alike, on a tile of the same size and shape: the
// SQLite mark on white, as it is drawn, and the FerrousDB icon as it is.

import React from 'react';
import {Img, staticFile} from 'remotion';
import {Engine, Theme} from './look';

// The tile of the icon is 937 of the 1024 pixels of its picture, with rough
// edges: it is cut a little inside them.
const ICON = 1024 / 918;

export const CORNER = 0.23;

export const Tile: React.FC<{
	engine: Engine;
	theme: Theme;
	x: number;
	y: number;
	size: number;
	lift?: number;
	turn?: number;
	scale?: number;
	opacity?: number;
}> = ({engine, theme, x, y, size, lift = 0, turn = 0, scale = 1, opacity = 1}) => (
	<div
		style={{
			position: 'absolute',
			left: x - size / 2,
			top: y - size / 2,
			width: size,
			height: size,
			borderRadius: size * CORNER,
			overflow: 'hidden',
			background: engine === 'sqlite' ? '#ffffff' : '#faf1dc',
			boxShadow: `0 0 0 1px ${theme.line}`,
			transform: `translateY(${-lift}px) rotate(${turn}deg) scale(${scale})`,
			opacity,
		}}
	>
		{engine === 'sqlite' ? (
			<Img
				src={staticFile('logos/sqlite-mark.svg')}
				style={{position: 'absolute', height: size * 0.78, left: size * 0.155, top: size * 0.12}}
			/>
		) : (
			<Img
				src={staticFile('logos/ferrousdb-1024.png')}
				style={{
					position: 'absolute',
					width: size * ICON,
					height: size * ICON,
					left: (size * (1 - ICON)) / 2,
					top: (size * (1 - ICON)) / 2,
				}}
			/>
		)}
	</div>
);
