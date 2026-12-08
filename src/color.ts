/**
 * CSS color string -> normalized [r, g, b, a] (0..1) parser with fast hex path
 * and Canvas 2D fallback for named colors, rgb()/rgba(), hsl(), and CSS Color 4.
 */

const colorCanvas = typeof document !== 'undefined' ? document.createElement('canvas') : null;
const colorCtx = colorCanvas ? colorCanvas.getContext('2d')! : null;
const colorCache = new Map<string, [number, number, number, number]>();

export function parseColor(str: string | null | undefined): [number, number, number, number] {
  if (!colorCtx) return [0, 0, 0, 1];
  if (!str) return [0, 0, 0, 0];
  const cached = colorCache.get(str);
  if (cached) return cached;
  let result: [number, number, number, number];
  // Fast path for #rrggbb / #rgb (avoids canvas round-trip).
  if (str.charCodeAt(0) === 35 /* '#' */) {
    const hex = str.slice(1);
    if (hex.length === 6) {
      result = [
        parseInt(hex.slice(0, 2), 16) / 255,
        parseInt(hex.slice(2, 4), 16) / 255,
        parseInt(hex.slice(4, 6), 16) / 255,
        1,
      ];
    } else if (hex.length === 3) {
      result = [
        parseInt(hex[0] + hex[0], 16) / 255,
        parseInt(hex[1] + hex[1], 16) / 255,
        parseInt(hex[2] + hex[2], 16) / 255,
        1,
      ];
    } else {
      result = parseColorViaCanvas(str);
    }
  } else {
    result = parseColorViaCanvas(str);
  }
  colorCache.set(str, result);
  return result;
}

function parseColorViaCanvas(str: string): [number, number, number, number] {
  colorCtx!.fillStyle = '#000';
  colorCtx!.fillStyle = str;
  const f = colorCtx!.fillStyle;
  if (typeof f === 'string' && f.startsWith('#')) {
    return [
      parseInt(f.slice(1, 3), 16) / 255,
      parseInt(f.slice(3, 5), 16) / 255,
      parseInt(f.slice(5, 7), 16) / 255,
      1,
    ];
  }
  const m = /rgba?\(([^)]+)\)/.exec(f);
  if (m) {
    const p = m[1].split(',').map((s) => parseFloat(s));
    return [p[0] / 255, p[1] / 255, p[2] / 255, p[3] === undefined ? 1 : p[3]];
  }
  // CSS Color 4 values such as oklch()/lab()/color(display-p3 ...)
  // may survive in canvas.fillStyle as-is instead of normalizing to rgb(...).
  // Sample a painted pixel to force the browser to resolve them.
  try {
    colorCtx!.clearRect(0, 0, 1, 1);
    colorCtx!.fillRect(0, 0, 1, 1);
    const data = colorCtx!.getImageData(0, 0, 1, 1).data;
    return [data[0] / 255, data[1] / 255, data[2] / 255, data[3] / 255];
  } catch {
    // ignore and fall through
  }
  return [0, 0, 0, 0];
}
