// What the scenes are made of: the window, a part of it, the captions, and
// the one way of passing from a scene to the next.

import React from 'react';
import {AbsoluteFill, Img, spring, useCurrentFrame, useVideoConfig} from 'remotion';
import {GROUND, INK, MONO, MUTED, SANS} from './look';
import {IN_OUT, Shot, track} from './motion';

/** Canvas pixels for a point of the window, at zoom 1. */
export const BASE = 1360 / 1280;

const SHADOW = (s: number) => `0 ${26 * s}px ${80 * s}px rgba(0, 0, 0, 0.55), 0 0 0 1px rgba(255, 255, 255, 0.08)`;

/** The app's window, as the camera sees it. `over` draws on it, in its points
 * times the scale it is given. */
export const Window: React.FC<{
	shot: Shot;
	src: string;
	over?: (scale: number) => React.ReactNode;
}> = ({shot, src, over}) => {
	const s = BASE * shot.zoom;
	return (
		<AbsoluteFill style={{perspective: 2400, perspectiveOrigin: `${shot.x}px ${shot.y}px`}}>
			<div
				style={{
					position: 'absolute',
					left: shot.x - shot.fx * s,
					top: shot.y - shot.fy * s,
					width: 1280 * s,
					height: 800 * s,
					transformOrigin: `${shot.fx * s}px ${shot.fy * s}px`,
					transform: `translateZ(${shot.z}px) rotateX(${shot.rx}deg) rotateY(${shot.ry}deg) rotateZ(${shot.rz}deg)`,
					borderRadius: 9 * s,
					overflow: 'hidden',
					opacity: shot.opacity,
					boxShadow: SHADOW(s),
				}}
			>
				<Img src={src} style={{width: '100%', height: '100%', display: 'block'}} />
				{over ? over(s) : null}
			</div>
		</AbsoluteFill>
	);
};

/** A part of the window, from point (`from.x`, `from.y`), `from.w` points
 * wide, shown in a frame of `w` by `h` canvas pixels. */
export const Crop: React.FC<{
	src: string;
	from: {x: number; y: number; w: number};
	w: number;
	h: number;
	style?: React.CSSProperties;
}> = ({src, from, w, h, style}) => {
	const s = w / from.w;
	return (
		<div
			style={{
				position: 'absolute',
				width: w,
				height: h,
				overflow: 'hidden',
				borderRadius: 14,
				boxShadow: SHADOW(1),
				...style,
			}}
		>
			<Img
				src={src}
				style={{position: 'absolute', left: -from.x * s, top: -from.y * s, width: 1280 * s, height: 800 * s}}
			/>
		</div>
	);
};

/** From 0 to 1 over 22 frames from `at`, as a spring that does not bounce;
 * exactly 1 from then on, so that a still is the same at any later frame. */
export const rise = (frame: number, fps: number, at: number) =>
	frame >= at + 22 ? 1 : spring({frame: frame - at, fps, config: {damping: 200}, durationInFrames: 22});

/** The words of a title; those between stars are in the scene's color. */
const words = (title: string) => {
	const out: {text: string; on: boolean}[] = [];
	let on = false;
	for (const raw of title.split(' ')) {
		let text = '';
		let lit = on;
		for (const ch of raw) {
			if (ch === '*') {
				on = !on;
				if (on) lit = true;
				continue;
			}
			text += ch;
		}
		out.push({text, on: lit});
	}
	return out;
};

/** What a scene is about, in one line: a label, and a title that comes in word
 * by word. On a plate of the ground, so that it reads over the window. */
export const Caption: React.FC<{
	kicker: string;
	color: string;
	title: string;
	at: number;
	/** Where the plate is: a distance from two edges of the picture. */
	place: {left?: number; right?: number; top?: number; bottom?: number};
	align?: 'left' | 'center';
	width?: number;
}> = ({kicker, color, title, at, place, align = 'left', width}) => {
	const frame = useCurrentFrame();
	const {fps} = useVideoConfig();
	const label = rise(frame, fps, at);
	return (
		<div
			style={{
				position: 'absolute',
				...place,
				width,
				padding: '24px 32px 28px',
				background: GROUND,
				borderRadius: 18,
				textAlign: align,
				opacity: rise(frame, fps, at - 6),
			}}
		>
			<div
				style={{
					display: 'flex',
					alignItems: 'center',
					justifyContent: align === 'center' ? 'center' : 'flex-start',
					gap: 14,
					fontFamily: MONO,
					fontSize: 24,
					fontWeight: 600,
					letterSpacing: '0.16em',
					textTransform: 'uppercase',
					color,
				}}
			>
				<div style={{width: 36 * label, height: 3, background: color}} />
				<span style={{opacity: label}}>{kicker}</span>
			</div>
			<div
				style={{
					marginTop: 14,
					fontFamily: SANS,
					fontWeight: 700,
					fontSize: 60,
					lineHeight: 1.08,
					letterSpacing: '-0.015em',
					color: INK,
					whiteSpace: 'nowrap',
				}}
			>
				{words(title).map((word, i) => {
					const p = rise(frame, fps, at + 4 + i * 2);
					return (
						<span
							key={i}
							style={{
								display: 'inline-block',
								marginRight: '0.24em',
								opacity: p,
								transform: `translateY(${(1 - p) * 0.6}em)`,
								color: word.on ? color : INK,
							}}
						>
							{word.text}
						</span>
					);
				})}
			</div>
		</div>
	);
};

/** Frames a scene takes to push the one before it up and out of the picture. */
export const PUSH = 14;
const TRAVEL = 1080 + 120;

/** A scene that rises from below as the one before it leaves upwards, and
 * leaves the same way: the only passage from one scene to the next. */
export const Slide: React.FC<{length: number; enter: boolean; leave: boolean; children: React.ReactNode}> = ({
	length,
	enter,
	leave,
	children,
}) => {
	const frame = useCurrentFrame();
	const coming = enter ? track(frame, [0, PUSH], [1, 0], IN_OUT) : 0;
	const going = leave ? track(frame, [length - PUSH, length], [0, 1], IN_OUT) : 0;
	const moving = Math.max(coming, going);
	return (
		<AbsoluteFill
			style={{
				background: GROUND,
				transform: `translateY(${(coming - going) * TRAVEL}px) scale(${1 - 0.05 * Math.sin(Math.PI * moving)})`,
			}}
		>
			{children}
		</AbsoluteFill>
	);
};

/** Small print, in the mono face. */
export const Note: React.FC<{children: React.ReactNode; color?: string; size?: number}> = ({
	children,
	color = MUTED,
	size = 28,
}) => <span style={{fontFamily: MONO, fontSize: size, color}}>{children}</span>;
