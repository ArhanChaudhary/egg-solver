// The cube as its 54 stickers, for the demo page: moves, scrambles, the
// check of a painted cube, and the steps of a solution. The solver itself
// (the WebAssembly module) never depends on this file; the page uses it to
// draw cubes, explain mistakes and verify solutions independently.
//
// Sticker order (a "facelet string"): faces U R F D L B, nine stickers each,
// read row by row as the face is seen from outside, the order of
// egg-solver's facelet strings and of Kociemba's solvers. U is seen with B at
// the top, D with F at the top, and R, F, L, B with U at the top. Laid out
// as the usual net (U above F; L, F, R, B in a row; D below F), neighbouring
// stickers of the net touch on the cube.
//
// Moves: U R F D L B turn that face a quarter turn clockwise as seen from
// outside, X' anticlockwise, X2 half; X3 and X1 are accepted as X' and X,
// as in egg-solver's parser. So are wide moves (r or Rw: a face with the
// slice next to it) and slices (M E S, which turn as L D F do); these take
// the centres along.

export const FACES = ['U', 'R', 'F', 'D', 'L', 'B'];
export const SOLVED = FACES.map((f) => f.repeat(9)).join('');

// For each face: its outward normal, then the directions in which the
// picture's columns (left to right) and rows (top to bottom) run, with x
// pointing to R, y to U and z to F.
const FRAMES = [
  [[0, 1, 0], [1, 0, 0], [0, 0, 1]], // U: B at the top
  [[1, 0, 0], [0, 0, -1], [0, -1, 0]], // R
  [[0, 0, 1], [1, 0, 0], [0, -1, 0]], // F
  [[0, -1, 0], [1, 0, 0], [0, 0, -1]], // D: F at the top
  [[-1, 0, 0], [0, 0, 1], [0, -1, 0]], // L
  [[0, 0, -1], [-1, 0, 0], [0, -1, 0]], // B
];

// Vectors in space.
export const add = (a, b) => [a[0] + b[0], a[1] + b[1], a[2] + b[2]];
export const scale = (a, s) => [a[0] * s, a[1] * s, a[2] * s];
export const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
export const cross = (a, b) => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];

/** Each sticker's cubie position (coordinates -1, 0, 1) and outward normal. */
export const STICKERS = [];
for (let face = 0; face < 6; face++) {
  const [normal, col, row] = FRAMES[face];
  for (let i = 0; i < 9; i++) {
    const r = Math.floor(i / 3) - 1;
    const c = (i % 3) - 1;
    STICKERS.push({ position: add(normal, add(scale(col, c), scale(row, r))), normal });
  }
}
const where = new Map(STICKERS.map((s, i) => [`${s.position}|${s.normal}`, i]));

/** A quarter turn clockwise about the outward `axis` (seen from outside). */
const turn = (axis, v) => add(scale(axis, dot(axis, v)), scale(cross(axis, v), -1));

// The layers: the six faces, then those of the wide moves and the slices.
// Each has a face that it turns with, and which cubies (by how far out they
// are towards that face) it takes along.
export const LAYERS = [
  ...FACES.map((name, face) => ({ name, face, takes: [1] })),
  ...FACES.map((name, face) => ({ name: name.toLowerCase(), face, takes: [0, 1] })),
  ...[['M', 'L'], ['E', 'D'], ['S', 'F']].map(([name, face]) => ({ name, face: FACES.indexOf(face), takes: [0] })),
];

/**
 * `QUARTER[layer][i]`: where a clockwise quarter turn of `layer` takes
 * sticker i (stickers off the layer stay).
 */
const QUARTER = LAYERS.map(({ face, takes }) => STICKERS.map((s, i) => {
  const [axis] = FRAMES[face];
  if (!takes.includes(dot(s.position, axis))) return i;
  return where.get(`${turn(axis, s.position)}|${turn(axis, s.normal)}`);
}));

/** A move: { layer (0..5: that face), turns (1, 2 or 3 quarter turns clockwise) }. */
export function moveName({ layer, turns }) {
  return LAYERS[layer].name + ['', '', '2', "'"][turns];
}

/**
 * Parse moves as egg-solver does: names of layers with an optional suffix
 * (2, ', 3 or 1), spaces optional. Returns null if the text has anything
 * else.
 */
export function parseMoves(text) {
  const moves = [];
  const chars = [...text];
  for (let i = 0; i < chars.length; i++) {
    const ch = chars[i];
    if (/\s/.test(ch)) continue;
    let layer = LAYERS.findIndex(({ name }) => name === ch);
    if (layer < 0) return null;
    if (layer < 6 && chars[i + 1] === 'w') {
      layer += 6;
      i++;
    }
    const suffix = chars[i + 1];
    let turns = 1;
    if (suffix === '2') turns = 2;
    else if (suffix === "'" || suffix === '3') turns = 3;
    if ('123\''.includes(suffix ?? 'x')) i++;
    moves.push({ layer, turns });
  }
  return moves;
}

/** `moves` as axial turns: those in a row that turn about one axis are together. */
export function axialTurns(moves) {
  const axis = ({ layer }) => LAYERS[layer].face % 3; // (opposite faces are three apart)
  const together = [];
  for (const move of moves) {
    const last = together.at(-1);
    if (last && axis(last[0]) === axis(move)) last.push(move);
    else together.push([move]);
  }
  return together;
}

export const formatMoves = (moves) => moves.map(moveName).join(' ');

/** The moves that undo `moves`: reversed, each turned the other way. */
export function invertMoves(moves) {
  return moves.slice().reverse().map(({ layer, turns }) => ({ layer, turns: 4 - turns }));
}

/** The stickers (a 54-character string) after `move`. */
export function applyMove(stickers, { layer, turns }) {
  let s = [...stickers];
  for (let t = 0; t < turns; t++) {
    const out = s.slice();
    QUARTER[layer].forEach((to, from) => { out[to] = s[from]; });
    s = out;
  }
  return s.join('');
}

export const applyMoves = (stickers, moves) => moves.reduce(applyMove, stickers);

/** True if every face shows one colour (the cube is solved, held any way). */
export function isSolved(stickers) {
  for (let f = 0; f < 6; f++) {
    for (let i = 0; i < 9; i++) if (stickers[9 * f + i] !== stickers[9 * f + 4]) return false;
  }
  return true;
}

// --- The pieces, for checking a painted cube ---

/** Stickers of each corner and edge position, clockwise for corners (seen from outside). */
const CORNERS = [];
const EDGES = [];
{
  const seen = new Set();
  STICKERS.forEach(({ position }) => {
    const key = `${position}`;
    if (seen.has(key)) return;
    seen.add(key);
    const at = STICKERS.map((s, i) => i).filter((i) => `${STICKERS[i].position}` === key);
    if (at.length === 3) {
      // Order: the U or D sticker first, then clockwise around the corner.
      const first = at.find((i) => STICKERS[i].normal[1] !== 0);
      const others = at.filter((i) => i !== first);
      const [a, b] = others;
      // (U, R, F is clockwise at URF: n_U x n_R points into the cube there; rotations keep this)
      const clockwise = dot(cross(STICKERS[first].normal, STICKERS[a].normal), position) < 0;
      CORNERS.push(clockwise ? [first, a, b] : [first, b, a]);
    } else if (at.length === 2) {
      // The U/D sticker first, else the F/B one.
      const rank = (i) => (STICKERS[i].normal[1] !== 0 ? 0 : STICKERS[i].normal[2] !== 0 ? 1 : 2);
      EDGES.push(at.sort((x, y) => rank(x) - rank(y)));
    }
  });
}
export { CORNERS, EDGES };

const parity = (perm) => {
  let p = 0;
  const seen = perm.map(() => false);
  for (let i = 0; i < perm.length; i++) {
    if (seen[i]) continue;
    let len = 0;
    for (let j = i; !seen[j]; j = perm[j]) { seen[j] = true; len++; }
    p ^= (len - 1) & 1;
  }
  return p;
};

/** The faces of each piece's stickers when it is at home. */
const homes = (pieces) => pieces.map((stickers) => stickers.map((i) => Math.floor(i / 9)));
const HOME_CORNERS = homes(CORNERS);
const HOME_EDGES = homes(EDGES);

/** Which piece (an index of `pieces`) has the colours of `faces`, and by how many stickers it is turned; else undefined. */
const identify = (pieces, faces) => {
  const n = faces.length;
  for (const [piece, home] of pieces.entries()) {
    for (let turned = 0; turned < n; turned++) {
      if (home.every((f, k) => f === faces[(k + turned) % n])) return { piece, turned };
    }
  }
  return undefined;
};

/**
 * Check painted stickers (a 54-entry array of colour letters, or null for a
 * blank). Returns null if they make a cube that can be solved, else
 * { kind, message, stickers } with the sticker indices concerned:
 * kind 'blank', 'counts' (with counts: [[colour, n], ...]), 'centres',
 * 'piece', 'twist', 'flip' or 'parity'. The last four also have `reason`,
 * 0 to 7 in the order of this function's messages (a page with wording of
 * its own picks by it): a corner in mirror order, a corner or an edge with
 * colours that none has, the same corner or edge twice, a twisted corner, a
 * flipped edge, two swapped pieces.
 */
export function checkStickers(cells) {
  const blanks = cells.map((c, i) => (c ? -1 : i)).filter((i) => i >= 0);
  if (blanks.length) {
    return { kind: 'blank', message: `${blanks.length} sticker${blanks.length === 1 ? ' is' : 's are'} still blank`, stickers: blanks };
  }
  const counts = new Map();
  for (const c of cells) counts.set(c, (counts.get(c) ?? 0) + 1);
  const wrong = [...counts].filter(([, n]) => n !== 9);
  if (wrong.length || counts.size !== 6) {
    return {
      kind: 'counts',
      counts: [...counts].sort((a, b) => b[1] - a[1]),
      message: 'each colour should be on exactly 9 stickers',
      stickers: [],
    };
  }
  const centres = FACES.map((_, f) => cells[9 * f + 4]);
  if (new Set(centres).size !== 6) {
    return { kind: 'centres', message: 'two centres have the same colour', stickers: FACES.map((_, f) => 9 * f + 4) };
  }
  const faceOf = (i) => centres.indexOf(cells[i]);
  // Which piece (by its home position) is at each position, and how far all are turned.
  const cornerPerm = [];
  let twist = 0;
  for (const stickers of CORNERS) {
    const faces = stickers.map(faceOf);
    const found = identify(HOME_CORNERS, faces);
    if (!found) {
      const mirrored = HOME_CORNERS.some((home) => [...home].sort().join() === [...faces].sort().join());
      return {
        kind: 'piece',
        reason: mirrored ? 0 : 1,
        message: mirrored
          ? 'a corner has its colours in the wrong order around it (a mirror image of a real corner)'
          : 'a corner has colours that no corner has',
        stickers,
      };
    }
    cornerPerm.push(found.piece);
    twist += found.turned;
  }
  const edgePerm = [];
  let flip = 0;
  for (const stickers of EDGES) {
    const found = identify(HOME_EDGES, stickers.map(faceOf));
    if (!found) return { kind: 'piece', reason: 2, message: 'an edge has colours that no edge has', stickers };
    edgePerm.push(found.piece);
    flip += found.turned;
  }
  const twice = (perm, list) => {
    const at = new Map();
    for (const [pos, piece] of perm.entries()) {
      if (at.has(piece)) return [...list[at.get(piece)], ...list[pos]];
      at.set(piece, pos);
    }
    return null;
  };
  const dupCorner = twice(cornerPerm, CORNERS);
  if (dupCorner) return { kind: 'piece', reason: 3, message: 'the same corner appears twice', stickers: dupCorner };
  const dupEdge = twice(edgePerm, EDGES);
  if (dupEdge) return { kind: 'piece', reason: 4, message: 'the same edge appears twice', stickers: dupEdge };
  if (twist % 3) return { kind: 'twist', reason: 5, message: 'one corner is twisted (turned in place)', stickers: CORNERS.flat() };
  if (flip % 2) return { kind: 'flip', reason: 6, message: 'one edge is flipped', stickers: EDGES.flat() };
  if (parity(cornerPerm) !== parity(edgePerm)) {
    return { kind: 'parity', reason: 7, message: 'two pieces are swapped (as if taken out and put back the wrong way)', stickers: [] };
  }
  return null;
}
