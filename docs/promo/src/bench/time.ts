// When things happen, in seconds, so that the frame rate can change alone.

// The first picture is the last one, held: it is what shows while the GIF
// loads and where motion is turned off, and the loop has no seam.
export const POSTER = 1.3;

// A race: the runners come to the start, go, and the result is read.
export const READY = 0.65;
export const RUN = 1.9;
export const READ = 1.45;
export const RACE = READY + RUN + READ;

export const BOARD = 5.2;

export const raceAt = (index: number) => POSTER + index * RACE;
export const boardAt = (races: number) => raceAt(races);
export const length = (races: number) => boardAt(races) + BOARD;
