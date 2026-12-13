import React from 'react';
import {Composition} from 'remotion';
import {LENGTH, Promo} from './Promo';
import {Bench, entriesOf} from './bench/Bench';
import type {BenchProps} from './bench/data';
import {HEIGHT, WIDTH} from './bench/look';
import {length} from './bench/time';

// Four hundredths of a second for each picture: GIFs count in those.
const BENCH_FPS = 25;

export const Root: React.FC = () => (
	<>
		<Composition id="Promo" component={Promo} durationInFrames={LENGTH} fps={30} width={1920} height={1080} />
		<Composition
			id="Bench"
			component={Bench}
			// `compat/tools/bench_gif.py` gives what was measured.
			defaultProps={{theme: 'dark', orders: '', rows: [], notes: []} as BenchProps}
			calculateMetadata={({props}) => ({
				durationInFrames: Math.round(length(entriesOf(props).length) * BENCH_FPS),
			})}
			fps={BENCH_FPS}
			width={WIDTH}
			height={HEIGHT}
		/>
	</>
);
