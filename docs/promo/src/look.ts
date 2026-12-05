// The look of the video: the dark chrome of the app, its fonts, and the four
// pigments that mean state in it.

import {loadFont} from '@remotion/fonts';
import {staticFile} from 'remotion';

export const GROUND = '#14191d';
export const SURFACE = '#1b2126';
export const LINE = '#2c353c';
export const INK = '#e6edf1';
export const MUTED = '#93a3ad';

// Prussian blue for actions, ochre for an edit, hematite for a deletion or an
// error, green earth for something new.
export const BLUE = '#7cb7de';
export const OCHRE = '#e3b85b';
export const HEMATITE = '#f0998e';
export const GREEN = '#88c7a3';

export const SANS = 'Atkinson Hyperlegible Next';
export const MONO = 'Atkinson Hyperlegible Mono';

loadFont({family: SANS, url: staticFile('fonts/AtkinsonHyperlegibleNext.ttf'), weight: '200 800'});
loadFont({family: MONO, url: staticFile('fonts/AtkinsonHyperlegibleMono.ttf'), weight: '200 800'});
