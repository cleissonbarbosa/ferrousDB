// How things move: curves that settle without bouncing, and camera shots.

import {Easing, interpolate, staticFile} from 'remotion';

/** Arrives fast and settles, as a spring with no bounce. */
export const OUT = Easing.bezier(0.16, 1, 0.3, 1);
/** Leaves and arrives gently. */
export const IN_OUT = Easing.bezier(0.65, 0, 0.35, 1);
export const LINEAR = (t: number) => t;

export const track = (frame: number, frames: number[], values: number[], easing = IN_OUT) =>
	interpolate(frame, frames, values, {easing, extrapolateLeft: 'clamp', extrapolateRight: 'clamp'});

/** Where the camera looks at a window: the point (fx, fy) of the window, in
 * its own points (1280 by 800), is at (x, y) of the canvas, `zoom` times as
 * big as when the window is 1360 pixels wide; and how it is turned. */
export type Shot = {
	zoom: number;
	fx: number;
	fy: number;
	x: number;
	y: number;
	rx: number;
	ry: number;
	rz: number;
	z: number;
	opacity: number;
};

export const REST: Shot = {zoom: 1, fx: 640, fy: 400, x: 1180, y: 590, rx: 5, ry: -10, rz: 0, z: 0, opacity: 1};

/** A key of a camera move: at `frame`, the shot; the move to the next key
 * eases as `easing` says. */
export type Key = [frame: number, shot: Partial<Shot>, easing?: (t: number) => number];

/** The shot at `frame`, along keys that each change what they name. */
export const shot = (frame: number, base: Shot, keys: Key[]): Shot => {
	// Each key keeps what the one before it had, except what it names.
	const full: [number, Shot, (t: number) => number][] = [];
	let last = base;
	for (const [at, change, easing] of keys) {
		last = {...last, ...change};
		full.push([at, last, easing ?? IN_OUT]);
	}
	if (frame <= full[0][0]) return full[0][1];
	for (let i = 0; i < full.length - 1; i++) {
		const [a, from, easing] = full[i];
		const [b, to] = full[i + 1];
		if (frame < b) {
			const t = easing((frame - a) / (b - a));
			const mixed = {} as Shot;
			for (const k of Object.keys(from) as (keyof Shot)[]) mixed[k] = from[k] + (to[k] - from[k]) * t;
			return mixed;
		}
	}
	return full[full.length - 1][1];
};

const pad = (n: number) => String(n).padStart(4, '0');

/** The picture of a filmed scene at `frame`, which starts at `start`. */
export const footage = (scene: string, count: number, frame: number, start = 0, speed = 1) =>
	staticFile(`footage/${scene}/${pad(Math.min(count, Math.max(1, Math.floor((frame - start) * speed) + 1)))}.png`);

export const still = (name: string) => staticFile(`footage/${name}.png`);

/** A frame of one of the icon's clips, rendered by Blender. */
export const icon = (clip: string, count: number, frame: number) =>
	staticFile(`icon/${clip}/${pad(Math.min(count, Math.max(1, Math.floor(frame) + 1)))}.png`);
