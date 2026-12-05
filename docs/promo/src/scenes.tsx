// The scenes of the video, each counted from its own first frame. Every
// picture of the app is a frame of the real window (gui/examples/promo.rs).
// Where a scene frames the window, the comments give the points of the window
// (1280 by 800) that the shot is about.

import React from 'react';
import {AbsoluteFill, Img, useCurrentFrame, useVideoConfig} from 'remotion';
import {BLUE, GREEN, HEMATITE, INK, MONO, MUTED, OCHRE, SANS} from './look';
import {footage, icon, LINEAR, OUT, REST, shot, still, track} from './motion';
import {Caption, Crop, rise, Window} from './parts';

const TOP_LEFT = {left: 56, top: 48};

/** The icon, the name, what it is and where to get it. `t` counts from when
 * the icon starts to assemble; from frame 82 on, nothing moves, and the video
 * opens on that picture, so that the GIF goes round without a seam. */
export const Title: React.FC<{t: number}> = ({t}) => {
	const {fps} = useVideoConfig();
	const word = (text: string, at: number, color: string) => {
		const p = rise(t, fps, at);
		return (
			<span style={{display: 'inline-block', opacity: p, transform: `translateY(${(1 - p) * 0.5}em)`, color}}>
				{text}&nbsp;
			</span>
		);
	};
	const where = rise(t, fps, 58);
	return (
		<AbsoluteFill>
			<Img src={icon('assemble', 60, t)} style={{position: 'absolute', width: 640, height: 640, left: 250, top: 220}} />
			<div
				style={{
					position: 'absolute',
					left: 920,
					top: 282,
					fontFamily: SANS,
					fontWeight: 700,
					fontSize: 156,
					letterSpacing: '-0.025em',
					color: INK,
					whiteSpace: 'nowrap',
				}}
			>
				{'FerrousDB'.split('').map((letter, i) => {
					const p = rise(t, fps, 30 + i * 2);
					return (
						<span key={i} style={{display: 'inline-block', opacity: p, transform: `translateY(${(1 - p) * 0.4}em)`}}>
							{letter}
						</span>
					);
				})}
			</div>
			<div style={{position: 'absolute', left: 928, top: 490, fontFamily: SANS, fontSize: 50, lineHeight: 1.3}}>
				{'An embedded SQL database,'.split(' ').map((text, i) => word(text, 42 + i * 2, MUTED))}
				<br />
				{word('and', 52, MUTED)}
				{['a', 'window', 'onto', 'it.'].map((text, i) => word(text, 54 + i * 2, BLUE))}
			</div>
			<div
				style={{
					position: 'absolute',
					left: 928,
					top: 680,
					opacity: where,
					transform: `translateY(${(1 - where) * 24}px)`,
				}}
			>
				<div style={{fontFamily: MONO, fontSize: 24, letterSpacing: '0.14em', textTransform: 'uppercase', color: MUTED}}>
					Desktop app for Linux, macOS and Windows
				</div>
				<div style={{marginTop: 12, fontFamily: MONO, fontSize: 30, color: INK}}>
					github.com/cleissonbarbosa/ferrousDB/releases
				</div>
			</div>
		</AbsoluteFill>
	);
};

/** The first picture: the last of the video, held. */
export const Opening: React.FC = () => <Title t={200} />;

/** The last scene: the icon assembles in 3D, and the words come. */
export const End: React.FC = () => {
	const frame = useCurrentFrame();
	return <Title t={frame - 6} />;
};

/** A cell edited, a row deleted, a row added: each waits as the SQL it stands
 * for, and the three are saved together. */
export const Edit: React.FC = () => {
	const frame = useCurrentFrame();
	// The footage starts 7 frames in: the city of row 2 at 19, row 4 deleted at
	// 39, the new row at 58, saved at 115.
	const camera = shot(frame, {...REST, rx: 2, ry: -5}, [
		// Rows 1 to 6, from the names to the end (417..1030, 170..280).
		[0, {zoom: 1.6, fx: 720, fy: 240, x: 1000, y: 700}, OUT],
		[22, {zoom: 1.9, fy: 225, y: 640}],
		[56, {}],
		// The new row and the review under it (230..1250, 595..760).
		[70, {zoom: 1.65, fx: 745, fy: 650, x: 960, y: 600}],
		[116, {}],
		// What the window says once they are saved (28..140, 56).
		[128, {zoom: 1.9, fx: 420, fy: 160, x: 900, y: 560}],
	]);
	return (
		<AbsoluteFill>
			<Window shot={camera} src={footage('edit', 145, frame, 7)} />
			<Caption place={TOP_LEFT} at={10} kicker="Edit" color={OCHRE} title="Edits wait as *SQL you can read.*" />
		</AbsoluteFill>
	);
};

/** A query typed, a name taken from what the editor offers, and its result. */
export const Query: React.FC = () => {
	const frame = useCurrentFrame();
	// The footage starts 2 frames in: typing from 10; what the editor offers
	// is on screen from 31 to 44; run at 75.
	const camera = shot(frame, {...REST, rx: 2, ry: -5}, [
		// The four lines, and what is offered under the second (280..700, 120..260).
		[0, {zoom: 1.9, fx: 470, fy: 210, x: 1000, y: 640}, OUT],
		[18, {zoom: 2.2, fy: 200, y: 620}],
		[74, {}],
		// How long it took, and the rows (240..560, 490..750); the lines go up
		// out of the picture, so that the caption is over the empty editor.
		[88, {zoom: 1.75, fx: 420, fy: 600, x: 900, y: 620}],
	]);
	return (
		<AbsoluteFill>
			<Window shot={camera} src={footage('sql', 110, frame, 2)} />
			<Caption place={{right: 56, top: 48}} at={10} kicker="Query" color={BLUE} title="Write SQL, *with completion.*" />
		</AbsoluteFill>
	);
};

/** Close on an error, under the word it is about. */
export const Mistake: React.FC = () => {
	const frame = useCurrentFrame();
	// The footage starts at its 10th frame: run at 14, the error from then on.
	const camera = shot(frame, {...REST, rx: 2, ry: -4}, [
		// The word (428, 145), the message (339, 505) and its button (303, 538).
		[0, {zoom: 1.7, fx: 470, fy: 345, x: 900, y: 545}, OUT],
		[20, {zoom: 1.9}],
	]);
	const ring = track(frame, [18, 30], [0, 1], OUT);
	return (
		<AbsoluteFill>
			<Window
				shot={camera}
				src={footage('error', 64, frame, -9)}
				over={(s) => {
					const [x, y, w, h, pad] = [412, 134, 32, 22, 4];
					const perimeter = 2 * (w + h + 4 * pad) * s;
					return (
						<svg width={1280 * s} height={800 * s} style={{position: 'absolute', left: 0, top: 0}}>
							<rect
								x={(x - pad) * s}
								y={(y - pad) * s}
								width={(w + 2 * pad) * s}
								height={(h + 2 * pad) * s}
								rx={5 * s}
								fill="none"
								stroke={HEMATITE}
								strokeWidth={2 * s}
								strokeDasharray={perimeter}
								strokeDashoffset={perimeter * (1 - ring)}
							/>
						</svg>
					);
				}}
			/>
			<Caption place={{right: 56, bottom: 48}} at={12} kicker="Errors" color={HEMATITE} title="Errors point at *the word.*" />
		</AbsoluteFill>
	);
};

/** The diagram of the tables, close enough to read. */
export const Diagram: React.FC = () => {
	const frame = useCurrentFrame();
	const camera = shot(frame, {...REST, rx: 2, ry: -4}, [
		// The four tables (399..1116, 158..424).
		[0, {zoom: 1.6, fx: 757, fy: 300, x: 960, y: 620}, OUT],
		[24, {zoom: 1.83, y: 600}],
	]);
	return (
		<AbsoluteFill>
			<Window shot={camera} src={footage('diagram', 20, frame)} />
			<Caption place={TOP_LEFT} at={8} kicker="Schema" color={GREEN} title="See how *your tables connect.*" />
		</AbsoluteFill>
	);
};

/** The same window, light and in English, dark and in Portuguese. */
export const Looks: React.FC = () => {
	const frame = useCurrentFrame();
	const {fps} = useVideoConfig();
	const card = (at: number, side: 1 | -1) => {
		const p = rise(frame, fps, at);
		return {
			top: 272,
			transform: `perspective(1800px) translateX(${side * (1 - p) * 260}px) rotateY(${side * -(1 - p) * 24}deg)`,
			opacity: track(frame, [at, at + 6], [0, 1], LINEAR),
		};
	};
	// The menus, the tables at the side, the tab and the query (0..480, 0..384).
	const from = {x: 0, y: 0, w: 480};
	return (
		<AbsoluteFill>
			<Crop src={still('result-en')} from={from} w={900} h={720} style={{left: 48, ...card(4, -1)}} />
			<Crop src={still('result-dark-pt')} from={from} w={900} h={720} style={{left: 972, ...card(8, 1)}} />
			<Caption
				place={{left: 260, top: 40}}
				width={1400}
				align="center"
				at={8}
				kicker="Your way"
				color={BLUE}
				title="Light or dark. *English or Português.*"
			/>
		</AbsoluteFill>
	);
};

