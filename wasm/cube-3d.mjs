// The cube in 3D, for replaying a solution on the demo page: an SVG picture
// that can be turned around by dragging and that animates a move, or several
// about one axis at a time. Sticker order and moves: cube-model.mjs.
//
// Drawing: every sticker is a black cell of the cube's surface with its
// colour inset (a square with rounded corners). Only the cells that face the viewer are drawn. During a turn
// the cube is three boxes, the slabs across the turn's axis, closed where they
// were cut apart by a black square each. They are convex and do not reach
// into each other, so drawing each after those behind it is always right.

import { FACES, LAYERS, STICKERS, add, cross, dot, scale } from './cube-model.mjs';

const SVG = 'http://www.w3.org/2000/svg';
const DISTANCE = 11; // of the eye from the cube's centre, in cubie widths
const INSET = 0.44; // half the width of a sticker's colour (a cell is 1 wide)
const RADIUS = 0.12; // of the colour's rounded corners

/** `v` rotated by `angle` (radians, right-handed) about the unit vector `axis`. */
export function rotate(v, axis, angle) {
  const [c, s] = [Math.cos(angle), Math.sin(angle)];
  return add(add(scale(v, c), scale(cross(axis, v), s)), scale(axis, dot(axis, v) * (1 - c)));
}

/** The outward normal of each face: x points to R, y to U, z to F. */
const NORMALS = FACES.map((_, face) => STICKERS[9 * face + 4].normal);

/**
 * What `moves`, all about one axis, do together: that axis, and the angles
 * by which the slabs at -1, 0 and 1 along it turn about it. (Seen from
 * outside, a clockwise quarter turn is -90 degrees about a face's normal.)
 */
export function slabTurns(moves) {
  const axis = NORMALS[LAYERS[moves[0].layer].face];
  const angles = [0, 0, 0];
  for (const { layer, turns } of moves) {
    const { face, takes } = LAYERS[layer];
    const side = dot(NORMALS[face], axis);
    for (const at of takes) angles[1 + side * at] += side * [0, -1, -2, 1][turns] * (Math.PI / 2);
  }
  return { axis, angles };
}

/** A square in space: its centre, two half-edges and the normal it faces. */
const square = (centre, normal, half) => {
  const [a, b] = [0, 1, 2].filter((axis) => !normal[axis]);
  const u = [0, 0, 0];
  const v = [0, 0, 0];
  u[a] = half;
  v[b] = half;
  return { centre, normal, corners: [[-1, -1], [1, -1], [1, 1], [-1, 1]].map(([s, t]) => add(centre, add(scale(u, s), scale(v, t)))) };
};

/** `square` with rounded corners (three points on each corner's arc). */
const rounded = (centre, normal, half, radius) => {
  const [a, b] = [0, 1, 2].filter((axis) => !normal[axis]);
  const corners = [];
  [[1, 1], [-1, 1], [-1, -1], [1, -1]].forEach(([s, t], quarter) => {
    for (const step of [0, 0.5, 1]) {
      const angle = (quarter + step) * (Math.PI / 2);
      const point = [...centre];
      point[a] += s * (half - radius) + radius * Math.cos(angle);
      point[b] += t * (half - radius) + radius * Math.sin(angle);
      corners.push(point);
    }
  });
  return { centre, normal, corners };
};

const CELLS = STICKERS.map(({ position, normal }) => {
  const centre = add(position, scale(normal, 0.5));
  return { position, cell: square(centre, normal, 0.5), colour: rounded(centre, normal, INSET, RADIUS) };
});

const el = (tag, attrs = {}) => {
  const e = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
  return e;
};

const STYLE = `
.c3 { display: block; width: 100%; max-width: 23rem; margin: 0 auto; overflow: visible; touch-action: pan-y; cursor: grab; user-select: none; -webkit-user-select: none; }
.c3:active { cursor: grabbing; }
.c3 .c3-body { fill: var(--sticker-gap, #222); stroke: var(--sticker-gap, #222); stroke-width: 0.02; stroke-linejoin: round; }
`;

export class Cube3D {
  /** A picture inside `root`; `colours`: the colour of each face letter; `label`: for screen readers. */
  constructor(root, colours, label) {
    this.colours = colours;
    this.yaw = -0.6;
    this.pitch = 0.48;
    this.stickers = null;
    this.turning = null; // { axis, angles } (as `slabTurns`) while slabs turn
    this.run = 0;
    if (!document.getElementById('c3-style')) {
      const style = document.createElement('style');
      style.id = 'c3-style';
      style.textContent = STYLE;
      document.head.append(style);
    }
    this.svg = el('svg', { class: 'c3', viewBox: '-2.9 -2.9 5.8 5.8', role: 'img', 'aria-label': label });
    // The slabs, each with its sides of the cuts towards -1 and 1 along the axis.
    this.slabs = [-1, 0, 1].map((at) => {
      const g = el('g');
      const cuts = [-1, 1].filter((side) => side !== at).map((side) => ({ side, polygon: el('polygon', { class: 'c3-body' }) }));
      g.append(...cuts.map(({ polygon }) => polygon));
      return { at, g, cuts };
    });
    this.svg.append(...this.slabs.map(({ g }) => g));
    this.cells = CELLS.map(() => {
      const g = el('g');
      const body = el('polygon', { class: 'c3-body' });
      const colour = el('polygon', { class: 'c3-colour' });
      g.append(body, colour);
      this.slabs[0].g.append(g);
      return { g, body, colour };
    });
    root.replaceChildren(this.svg);
    this.orbit();
  }

  /** Dragging turns the whole cube around. */
  orbit() {
    let last = null;
    this.svg.addEventListener('pointerdown', (e) => {
      last = [e.clientX, e.clientY];
      try {
        this.svg.setPointerCapture(e.pointerId);
      } catch {
        // (dragging still works while the pointer stays over the picture)
      }
    });
    this.svg.addEventListener('pointermove', (e) => {
      if (!last) return;
      this.yaw += (e.clientX - last[0]) * 0.01;
      this.pitch = Math.max(-1.4, Math.min(1.4, this.pitch + (e.clientY - last[1]) * 0.01));
      last = [e.clientX, e.clientY];
      this.draw();
    });
    const end = () => { last = null; };
    this.svg.addEventListener('pointerup', end);
    this.svg.addEventListener('pointercancel', end);
  }

  /** Show `stickers` (54 face letters) at rest; ends a turn in progress. */
  show(stickers) {
    this.run++;
    this.settle(stickers);
  }

  settle(stickers) {
    this.stickers = stickers;
    this.turning = null;
    this.cells.forEach(({ colour }, i) => {
      colour.setAttribute('fill', this.colours[stickers[i]] ?? 'none');
    });
    this.draw();
  }

  /**
   * Animate `moves`, all about one axis, at the same time from the cube `before` over `ms`
   * milliseconds, then show `after` (the cube they make). Resolves to true when the turn has
   * ended, or to false if `show` or another turn replaced it.
   */
  turn(before, moves, after, ms) {
    this.show(before);
    const run = this.run;
    const { axis, angles } = slabTurns(moves);
    CELLS.forEach(({ position }, i) => this.slabs[1 + dot(position, axis)].g.append(this.cells[i].g));
    const start = performance.now();
    return new Promise((resolve) => {
      const frame = (now) => {
        if (run !== this.run) {
          resolve(false);
          return;
        }
        const t = Math.min(1, (now - start) / ms);
        if (t >= 1) {
          this.settle(after);
          resolve(true);
          return;
        }
        // (ease in and out)
        this.turning = { axis, angles: angles.map((angle) => angle * (t * t * (3 - 2 * t))) };
        this.draw();
        requestAnimationFrame(frame);
      };
      requestAnimationFrame(frame);
    });
  }

  /** A point of the cube as the eye sees it: [x, y] of the picture, and its depth. */
  view(p) {
    const [cy, sy] = [Math.cos(this.yaw), Math.sin(this.yaw)];
    const [cp, sp] = [Math.cos(this.pitch), Math.sin(this.pitch)];
    const x = p[0] * cy + p[2] * sy;
    const z0 = -p[0] * sy + p[2] * cy;
    const y = p[1] * cp - z0 * sp;
    const z = p[1] * sp + z0 * cp;
    return [x, y, z];
  }

  draw() {
    const { axis, angles } = this.turning ?? {};
    const eye = [0, 0, DISTANCE];
    /** Set `polygon` to the square `sq`, of the slab `slab` along the axis; false if it faces away. */
    const place = (polygon, sq, slab) => {
      const at = (p) => this.view(axis ? rotate(p, axis, angles[1 + slab]) : p);
      const centre = at(sq.centre);
      const normal = at(add(sq.centre, sq.normal)).map((v, i) => v - centre[i]);
      const seen = dot(normal, [eye[0] - centre[0], eye[1] - centre[1], eye[2] - centre[2]]) > 0;
      if (!seen) {
        polygon.setAttribute('points', '');
        return false;
      }
      const points = sq.corners.map((corner) => {
        const [x, y, z] = at(corner);
        const s = DISTANCE / (DISTANCE - z);
        return `${(x * s).toFixed(3)},${(-y * s).toFixed(3)}`;
      });
      polygon.setAttribute('points', points.join(' '));
      return true;
    };
    CELLS.forEach(({ position, cell, colour }, i) => {
      const slab = axis ? dot(position, axis) : 0;
      const { body, colour: paint } = this.cells[i];
      if (place(body, cell, slab)) place(paint, colour, slab);
      else paint.setAttribute('points', '');
    });
    for (const { at, cuts } of this.slabs) {
      for (const { side, polygon } of cuts) {
        if (axis) place(polygon, square(scale(axis, at + side / 2), scale(axis, side), 1.5), at);
        else polygon.setAttribute('points', '');
      }
    }
    if (!axis) return;
    // The slab that is level with the eye is drawn last, and the ones furthest from it first.
    const level = Math.max(-1, Math.min(1, dot(this.view(axis), eye)));
    const order = [...this.slabs].sort((a, b) => Math.abs(b.at - level) - Math.abs(a.at - level)).map(({ g }) => g);
    if (order.some((g, i) => g !== this.svg.children[i])) this.svg.append(...order);
  }
}
