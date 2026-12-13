// The look of the benchmark GIF: the fonts and the neutrals of the app, on
// GitHub's own backgrounds, and one color for each database, the blue of the
// SQLite logo and the coral of the FerrousDB icon. Each pair was checked
// against its background, for contrast and for color blindness.

import {loadFont} from '@remotion/fonts';
import {Easing, interpolate, staticFile} from 'remotion';

export type Engine = 'sqlite' | 'ferrous';
export const ENGINES: Engine[] = ['sqlite', 'ferrous'];
export const NAMES: Record<Engine, string> = {sqlite: 'SQLite', ferrous: 'FerrousDB'};

export type Theme = {
	ground: string;
	ink: string;
	muted: string;
	line: string;
	// What the runners have not reached yet.
	idle: string;
	sqlite: string;
	ferrous: string;
};

export const THEMES: Record<'light' | 'dark', Theme> = {
	light: {
		ground: '#ffffff',
		ink: '#161c20',
		muted: '#505d66',
		line: '#d6dde2',
		idle: '#c3ccd2',
		sqlite: '#0f80cc',
		ferrous: '#e0452c',
	},
	dark: {
		ground: '#0d1117',
		ink: '#e6edf1',
		muted: '#a3b1ba',
		line: '#2d373f',
		idle: '#3a4650',
		sqlite: '#3d97db',
		ferrous: '#f2644e',
	},
};

export const SANS = 'Bench Sans';
export const MONO = 'Bench Mono';
// The same letters, with figures of one width, for what counts.
export const FIGURES = 'Bench Figures';

loadFont({family: SANS, url: staticFile('fonts/AtkinsonHyperlegibleNext.ttf'), weight: '200 800'});
loadFont({family: MONO, url: staticFile('fonts/AtkinsonHyperlegibleMono.ttf'), weight: '200 800'});
loadFont({family: FIGURES, url: staticFile('fonts/AtkinsonHyperlegibleNext-Tabular.ttf'), weight: '200 800'});

// The picture, in the pixels it has in the README.
export const WIDTH = 840;
export const HEIGHT = 540;
export const MARGIN = 32;

/** Comes in fast and settles. */
export const OUT = Easing.bezier(0.23, 1, 0.32, 1);
/** Goes from one place to another. */
export const IN_OUT = Easing.bezier(0.77, 0, 0.175, 1);

export const LINEAR = (x: number) => x;

/** From `a` to `b` while the time goes from `from` to `to`, and no further. */
export const during = (
	t: number,
	[from, to]: [number, number],
	[a, b]: [number, number] = [0, 1],
	easing: (x: number) => number = OUT,
) => interpolate(t, [from, to], [a, b], {easing, extrapolateLeft: 'clamp', extrapolateRight: 'clamp'});

const channels = (hex: string) => [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));

/** `share` of `color` on `ground`, as one opaque color: a GIF has no other. */
export const mix = (color: string, ground: string, share: number) => {
	const [a, b] = [channels(color), channels(ground)];
	return `rgb(${a.map((v, i) => Math.round(b[i] + (v - b[i]) * share)).join(',')})`;
};
