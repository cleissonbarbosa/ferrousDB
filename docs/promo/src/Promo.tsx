// The order of the scenes. Each pushes the one before it up and out of the
// picture (`Slide`), over the last frames of that one.

import React from 'react';
import {AbsoluteFill, Sequence} from 'remotion';
import {GROUND} from './look';
import {PUSH, Slide} from './parts';
import {Diagram, Edit, End, Looks, Mistake, Opening, Query} from './scenes';

// Each scene and how long it lasts, the push out of it included.
const SCENES: [React.FC, number][] = [
	[Opening, 44],
	[Edit, 166],
	[Query, 124],
	[Mistake, 66],
	[Diagram, 56],
	[Looks, 62],
	[End, 160],
];

const starts: number[] = [];
let at = 0;
for (const [, length] of SCENES) {
	starts.push(at);
	at += length - PUSH;
}
export const LENGTH = at + PUSH;

export const Promo: React.FC = () => (
	<AbsoluteFill style={{background: GROUND}}>
		{SCENES.map(([Scene, length], i) => (
			<Sequence key={i} from={starts[i]} durationInFrames={length} premountFor={30}>
				<Slide length={length} enter={i > 0} leave={i < SCENES.length - 1}>
					<Scene />
				</Slide>
			</Sequence>
		))}
	</AbsoluteFill>
);
