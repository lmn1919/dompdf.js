/**
 * CSS Paged Media (@page, named pages, and 16 margin boxes) parser.
 * Parses both live CSSOM `CSSPageRule`s and raw `<style>` text so browsers that
 * drop nested `@top-center` / `@bottom-right` margin-box at-rules are still supported.
 */

export interface CollectedMarginBox {
  boxId: number; // 0..15
  content: string;
  color: [number, number, number, number];
  bg: [number, number, number, number] | null;
  family: string;
  fontSizePx: number;
  weight: number;
  italic: number;
  align: number; // 0 left, 1 center, 2 right
  valign: number; // 0 top, 1 middle, 2 bottom
}

export interface CollectedPageRule {
  selectorKind: number; // 0=default, 1=:first, 2=:left, 3=:right, 4=named
  name: string;
  sizePt: [number, number] | null;
  marginPt: [number, number, number, number] | null; // top, right, bottom, left
  marginBoxes: CollectedMarginBox[];
}

export interface ParsedCssPages {
  rules: CollectedPageRule[];
  nameToIndex: Map<string, number>;
}

const MARGIN_BOX_NAMES: Record<string, number> = {
  'top-left-corner': 0,
  'top-left': 1,
  'top-center': 2,
  'top-right': 3,
  'top-right-corner': 4,
  'bottom-left-corner': 5,
  'bottom-left': 6,
  'bottom-center': 7,
  'bottom-right': 8,
  'bottom-right-corner': 9,
  'left-top': 10,
  'left-middle': 11,
  'left-bottom': 12,
  'right-top': 13,
  'right-middle': 14,
  'right-bottom': 15,
};

const NAMED_PAGE_SIZES_PT: Record<string, [number, number]> = {
  a3: [841.89, 1190.55],
  a4: [595.28, 841.89],
  a5: [419.53, 595.28],
  b4: [708.66, 1000.63],
  b5: [498.9, 708.66],
  letter: [612, 792],
  legal: [612, 1008],
  ledger: [1224, 792],
};

function lengthToPt(raw: string): number | null {
  const m = raw.trim().match(/^(-?\d+(?:\.\d+)?)(pt|px|mm|cm|in)?$/i);
  if (!m) return null;
  const val = parseFloat(m[1]);
  const unit = (m[2] || 'px').toLowerCase();
  switch (unit) {
    case 'pt': return val;
    case 'px': return val * 0.75;
    case 'mm': return (val * 72) / 25.4;
    case 'cm': return (val * 72) / 2.54;
    case 'in': return val * 72;
    default: return val * 0.75;
  }
}

function lengthToPx(raw: string, fallback: number): number {
  const pt = lengthToPt(raw);
  return pt !== null ? pt / 0.75 : fallback;
}

function parseCssSize(value: string): [number, number] | null {
  const tokens = value.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (tokens.length === 0) return null;
  let base: [number, number] | null = null;
  let orient: 'portrait' | 'landscape' | null = null;
  const nums: number[] = [];
  for (const t of tokens) {
    if (t === 'landscape' || t === 'portrait') {
      orient = t;
    } else if (NAMED_PAGE_SIZES_PT[t]) {
      base = [...NAMED_PAGE_SIZES_PT[t]];
    } else {
      const pt = lengthToPt(t);
      if (pt !== null && pt > 0) nums.push(pt);
    }
  }
  if (!base && nums.length >= 1) {
    base = [nums[0], nums[1] ?? nums[0]];
  }
  if (!base && orient) {
    base = [...NAMED_PAGE_SIZES_PT.a4];
  }
  if (!base) return null;
  if (orient === 'landscape' && base[0] < base[1]) {
    return [base[1], base[0]];
  }
  if (orient === 'portrait' && base[0] > base[1]) {
    return [base[1], base[0]];
  }
  return base;
}

function parseMarginShorthand(value: string): [number, number, number, number] | null {
  const parts = value
    .trim()
    .split(/\s+/)
    .map(lengthToPt)
    .filter((v): v is number => v !== null);
  if (parts.length === 0) return null;
  if (parts.length === 1) return [parts[0], parts[0], parts[0], parts[0]];
  if (parts.length === 2) return [parts[0], parts[1], parts[0], parts[1]];
  if (parts.length === 3) return [parts[0], parts[1], parts[2], parts[1]];
  return [parts[0], parts[1], parts[2], parts[3]];
}

function parseSimpleColor(raw: string | undefined): [number, number, number, number] | null {
  if (!raw) return null;
  const s = raw.trim().toLowerCase();
  if (!s || s === 'transparent' || s === 'none') return null;
  const hex = s.match(/^#([0-9a-f]{3}|[0-9a-f]{6})$/i);
  if (hex) {
    const h = hex[1];
    if (h.length === 3) {
      return [
        parseInt(h[0] + h[0], 16) / 255,
        parseInt(h[1] + h[1], 16) / 255,
        parseInt(h[2] + h[2], 16) / 255,
        1,
      ];
    }
    return [
      parseInt(h.slice(0, 2), 16) / 255,
      parseInt(h.slice(2, 4), 16) / 255,
      parseInt(h.slice(4, 6), 16) / 255,
      1,
    ];
  }
  const rgb = s.match(/^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)$/);
  if (rgb) {
    return [
      Math.min(255, parseFloat(rgb[1])) / 255,
      Math.min(255, parseFloat(rgb[2])) / 255,
      Math.min(255, parseFloat(rgb[3])) / 255,
      rgb[4] !== undefined ? parseFloat(rgb[4]) : 1,
    ];
  }
  const named: Record<string, [number, number, number, number]> = {
    black: [0, 0, 0, 1],
    white: [1, 1, 1, 1],
    gray: [0.5, 0.5, 0.5, 1],
    grey: [0.5, 0.5, 0.5, 1],
    red: [1, 0, 0, 1],
    blue: [0, 0, 1, 1],
    green: [0, 0.5, 0, 1],
  };
  return named[s] ?? null;
}

/**
 * Convert CSS margin-box `content:` value into a template string with `{{page}}` / `{{pages}}`.
 * Example: `"Page " counter(page) " / " counter(pages)` -> `Page {{page}} / {{pages}}`.
 */
function parseContentExpression(raw: string): string {
  const s = raw.trim();
  if (!s || s === 'none' || s === 'normal') return '';
  let out = '';
  const re = /"((?:\\.|[^"\\])*)"|'((?:\\.|[^'\\])*)'|counter\(\s*([a-zA-Z0-9_-]+)(?:\s*,[^)]*)?\)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(s)) !== null) {
    if (m[1] !== undefined) {
      out += m[1].replace(/\\(["'\\])/g, '$1');
    } else if (m[2] !== undefined) {
      out += m[2].replace(/\\(["'\\])/g, '$1');
    } else if (m[3]) {
      const cname = m[3].toLowerCase();
      if (cname === 'page') out += '{{page}}';
      else if (cname === 'pages') out += '{{pages}}';
    }
  }
  return out;
}

function parseDeclarations(block: string): Record<string, string> {
  const decls: Record<string, string> = {};
  for (const part of block.split(';')) {
    const idx = part.indexOf(':');
    if (idx <= 0) continue;
    const prop = part.slice(0, idx).trim().toLowerCase();
    const val = part.slice(idx + 1).replace(/!important\s*$/i, '').trim();
    if (prop && val) decls[prop] = val;
  }
  return decls;
}

function defaultAlignForBox(boxId: number): number {
  if (boxId === 1 || boxId === 6 || boxId === 0 || boxId === 5) return 0; // left
  if (boxId === 2 || boxId === 7 || boxId === 10 || boxId === 11 || boxId === 12) return 1; // center
  return 2; // right
}

function parsePageBlocksFromCssText(cssText: string, out: CollectedPageRule[]): void {
  // Strip comments
  const cleaned = cssText.replace(/\/\*[\s\S]*?\*\//g, '');
  let pos = 0;
  while (pos < cleaned.length) {
    const idx = cleaned.indexOf('@page', pos);
    if (idx < 0) break;
    // Ensure @page is not part of a longer identifier
    const after = cleaned[idx + 5] || '';
    if (/[a-zA-Z0-9_-]/.test(after)) {
      pos = idx + 5;
      continue;
    }
    const braceStart = cleaned.indexOf('{', idx + 5);
    if (braceStart < 0) break;
    // Find matching closing brace (handling nested @top-center { ... } blocks)
    let depth = 0;
    let braceEnd = -1;
    for (let i = braceStart; i < cleaned.length; i++) {
      if (cleaned[i] === '{') depth++;
      else if (cleaned[i] === '}') {
        depth--;
        if (depth === 0) {
          braceEnd = i;
          break;
        }
      }
    }
    if (braceEnd < 0) break;

    const selector = cleaned.slice(idx + 5, braceStart).trim();
    const body = cleaned.slice(braceStart + 1, braceEnd);
    pos = braceEnd + 1;

    let selectorKind = 0;
    let name = '';
    if (selector === '' || selector === '*') {
      selectorKind = 0;
    } else if (selector === ':first') {
      selectorKind = 1;
    } else if (selector === ':left') {
      selectorKind = 2;
    } else if (selector === ':right') {
      selectorKind = 3;
    } else {
      selectorKind = 4;
      name = selector.replace(/:(first|left|right)\b/g, '').trim();
    }

    // Extract nested @margin-box { ... } blocks and leave top-level declarations
    const marginBoxes: CollectedMarginBox[] = [];
    const topLevelBody = body.replace(/@([a-z-]+)\s*\{([^}]*)\}/gi, (_m, boxName: string, inner: string) => {
      const boxId = MARGIN_BOX_NAMES[boxName.toLowerCase()];
      if (boxId !== undefined) {
        const d = parseDeclarations(inner);
        const content = d.content ? parseContentExpression(d.content) : '';
        const color = parseSimpleColor(d.color) ?? [0, 0, 0, 1];
        const bg = parseSimpleColor(d['background-color'] ?? d.background);
        const family = (d['font-family'] || 'Helvetica').replace(/["']/g, '').split(',')[0].trim() || 'Helvetica';
        const fontSizePx = d['font-size'] ? lengthToPx(d['font-size'], 10) : 10;
        const weightRaw = (d['font-weight'] || '400').toLowerCase();
        const weight = weightRaw === 'bold' ? 700 : (parseInt(weightRaw, 10) || 400);
        const italic = (d['font-style'] || '').toLowerCase() === 'italic' ? 1 : 0;
        const alignRaw = (d['text-align'] || '').toLowerCase();
        const align = alignRaw === 'left' ? 0 : alignRaw === 'center' ? 1 : alignRaw === 'right' ? 2 : defaultAlignForBox(boxId);
        const valignRaw = (d['vertical-align'] || '').toLowerCase();
        const valign = valignRaw === 'top' ? 0 : valignRaw === 'bottom' ? 2 : 1;
        marginBoxes.push({
          boxId,
          content,
          color,
          bg,
          family,
          fontSizePx,
          weight,
          italic,
          align,
          valign,
        });
      }
      return '';
    });

    const decls = parseDeclarations(topLevelBody);
    const sizePt = decls.size ? parseCssSize(decls.size) : null;
    let marginPt = decls.margin ? parseMarginShorthand(decls.margin) : null;
    if (decls['margin-top'] || decls['margin-right'] || decls['margin-bottom'] || decls['margin-left']) {
      const base: [number, number, number, number] = marginPt ? [...marginPt] : [0, 0, 0, 0];
      const mt = decls['margin-top'] ? lengthToPt(decls['margin-top']) : null;
      const mr = decls['margin-right'] ? lengthToPt(decls['margin-right']) : null;
      const mb = decls['margin-bottom'] ? lengthToPt(decls['margin-bottom']) : null;
      const ml = decls['margin-left'] ? lengthToPt(decls['margin-left']) : null;
      if (mt !== null) base[0] = mt;
      if (mr !== null) base[1] = mr;
      if (mb !== null) base[2] = mb;
      if (ml !== null) base[3] = ml;
      marginPt = base;
    }

    if (sizePt || marginPt || marginBoxes.length > 0) {
      out.push({
        selectorKind,
        name,
        sizePt,
        marginPt,
        marginBoxes,
      });
    }
  }
}

/** Collect all `@page` rules from the document's `<style>` elements and readable stylesheets. */
export function collectCssPageRules(doc: Document): ParsedCssPages {
  const rules: CollectedPageRule[] = [];
  const seenSources = new Set<string>();

  // 1. Raw <style> tags (preserves nested @top-center / @bottom-right blocks browsers may drop in CSSOM)
  const styleEls = doc.querySelectorAll('style');
  for (let i = 0; i < styleEls.length; i++) {
    const txt = styleEls[i].textContent || '';
    if (txt.includes('@page') && !seenSources.has(txt)) {
      seenSources.add(txt);
      parsePageBlocksFromCssText(txt, rules);
    }
  }

  // 2. Linked CSSStyleSheets (same-origin)
  try {
    const sheets = doc.styleSheets;
    for (let i = 0; i < sheets.length; i++) {
      const sheet = sheets[i];
      if (sheet.ownerNode && (sheet.ownerNode as Element).tagName === 'STYLE') {
        continue; // already parsed raw text above
      }
      let cssRules: CSSRuleList;
      try {
        cssRules = sheet.cssRules;
      } catch {
        continue; // cross-origin stylesheet
      }
      for (let j = 0; j < cssRules.length; j++) {
        const r = cssRules[j];
        if (r.cssText && r.cssText.includes('@page')) {
          parsePageBlocksFromCssText(r.cssText, rules);
        }
      }
    }
  } catch {
    // Ignore restricted document.styleSheets environments
  }

  const nameToIndex = new Map<string, number>();
  for (let i = 0; i < rules.length; i++) {
    if (rules[i].selectorKind === 4 && rules[i].name) {
      nameToIndex.set(rules[i].name, i);
    }
  }
  return { rules, nameToIndex };
}
