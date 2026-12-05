import React from 'react';
import {Composition} from 'remotion';
import {LENGTH, Promo} from './Promo';

export const Root: React.FC = () => (
	<Composition id="Promo" component={Promo} durationInFrames={LENGTH} fps={30} width={1920} height={1080} />
);
