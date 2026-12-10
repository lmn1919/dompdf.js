/**
 * Shared binary snapshot protocol constants (D2P1 v17) and wire-level types.
 * Must stay strictly aligned with `wasm/src/snapshot.rs`.
 */
import type { CollectedPageRule } from './css-page';

export interface NormalizedPdfMetadata {
  title: string;
  author: string;
  subject: string;
  keywords: string;
  creator: string;
  producer: string;
  creationDate: string;
  modDate: string;
}

export interface CollectedImage {
  id: number;
  width: number;
  height: number;
  /** 0 = JPEG, 1 = raw RGB888, 2 = raw RGBA8888 */
  format: number;
  bytes: Uint8Array;
}

export interface CollectedFont {
  family: string;
  style: number; // 0 normal, 1 italic
  weight: number;
  iconFont: boolean;
  bytes: Uint8Array;
}

export interface CollectedFormFieldOption {
  label: string;
  value: string;
  selected: boolean;
}

export interface CollectedFormField {
  id: number;
  nodeId: number;
  kind: number;
  interactiveKind: number;
  textAlign: number;
  checked: boolean;
  disabled: boolean;
  readonly: boolean;
  required: boolean;
  multiple: boolean;
  placeholderShown: boolean;
  password: boolean;
  name: string;
  value: string;
  defaultValue: string;
  placeholder: string;
  padding: [number, number, number, number];
  options: CollectedFormFieldOption[];
}

export interface LineBox {
  x: number;
  y: number;
  w: number;
  h: number;
  start: number;
  end: number;
}

export interface NodeExtRec {
  breakBefore?: number;
  breakAfter?: number;
  orphans?: number;
  widows?: number;
  tableRole?: number;
  tableFlags?: number;
  positionKind?: number;
  containingBlock?: number;
  pageNameIdx?: number;
  columnCount?: number;
  columnGapPx?: number;
  columnRuleWPx?: number;
  columnRuleColor?: [number, number, number, number];
  columnRuleStyle?: number;
  structRole?: number;
  altText?: string;
}

export interface NodeRec {
  id: number;
  parent: number;
  kind: number; // 0 box, 1 text, 2 image
  x: number;
  y: number;
  w: number;
  h: number;
  flags: number;
  bg?: [number, number, number, number];
  border?: {
    w: [number, number, number, number];
    c: [[number, number, number, number], [number, number, number, number], [number, number, number, number], [number, number, number, number]];
    s: [number, number, number, number];
  };
  shadow?: {
    x: number;
    y: number;
    blur: number;
    spread: number;
    color: [number, number, number, number];
  }[];
  radius?: [number, number, number, number];
  overflowHidden: boolean;
  opacity?: number;
  font?: {
    family: string;
    sizePx: number;
    weight: number;
    italic: number;
    color: [number, number, number, number];
    lineHeightPx: number;
    align: number;
    letterSpacingPx: number;
    wordSpacingPx: number;
    preserveWhitespace: number;
    decorationLineMask: number;
    decorationThicknessPx: number;
  };
  imageId?: number;
  objectFit?: number; // 0 fill, 1 contain, 2 cover, 3 none, 4 scale-down
  objectPositionXPct?: number;
  objectPositionXOffsetPx?: number;
  objectPositionYPct?: number;
  objectPositionYOffsetPx?: number;
  renderMode: number;
  divisionDisable: boolean;
  pageBreak: boolean;
  href?: string;
  text?: string;
  lines?: LineBox[];
  ext?: NodeExtRec;
}

export interface ResolvedHFSlotCustomPosition {
  xPct: number;
  xOffsetPx: number;
  yPct: number;
  yOffsetPx: number;
  anchor: number;
}

export interface ResolvedHFSlot {
  content: string;
  color: [number, number, number, number];
  fontFamily: string;
  fontSizePx: number;
  fontWeight: number;
  italic: number;
  position: number;
  custom: [number, number] | null;
  customPosition: ResolvedHFSlotCustomPosition | null;
}

export interface ResolvedHF {
  heightPx: number;
  padding: [number, number, number, number];
  slots: ResolvedHFSlot[];
}

export interface ResolvedWatermarkBase {
  kind: 0 | 1;
  angleDeg: number;
  spacing: [number, number];
  offset: [number, number];
  layer: number;
}

export interface ResolvedTextWatermark extends ResolvedWatermarkBase {
  kind: 0;
  text: string;
  color: [number, number, number, number];
  fontFamily: string;
  fontSizePx: number;
  fontWeight: number;
  italic: number;
}

export interface ResolvedImageWatermark extends ResolvedWatermarkBase {
  kind: 1;
  imageId: number;
  imageWidthPx: number;
  imageHeightPx: number;
  opacity: number;
}

export type ResolvedWatermark = ResolvedTextWatermark | ResolvedImageWatermark;

export interface ResolvedPageHF {
  header: ResolvedHF | null;
  footer: ResolvedHF | null;
}

export interface ResolvedPageWatermark {
  watermark: ResolvedWatermark | null;
}

export interface EncodeArgs {
  pageWidthPt: number;
  pageHeightPt: number;
  mTop: number;
  mRight: number;
  mBottom: number;
  mLeft: number;
  precision: number;
  pagination: boolean;
  compress: boolean;
  objectStreams?: boolean;
  backgroundColor: string | null;
  headerHPx: number;
  footerHPx: number;
  staticHeader: ResolvedHF | null;
  staticFooter: ResolvedHF | null;
  staticWatermark: ResolvedWatermark | null;
  /** PDF Info-dictionary fields; null when no metadata was provided (v16). */
  metadata: NormalizedPdfMetadata | null;
  /** v17: Tagged PDF structure tree flag. */
  tagged?: boolean;
  /** v17: PDF/A compliance level (0 = none, 1 = 2b). */
  pdfA?: number;
  /** v17: Document language tag. */
  docLang?: string;
  /** v17: Table repeat flags (bit 0 = thead, bit 1 = tfoot). */
  repeatTableFlags?: number;
  /** v17: position: fixed handling (0 = repeat, 1 = first-page, 2 = ignore). */
  fixedElementMode?: number;
  /** v17: CSS @page rules. */
  pageRules?: CollectedPageRule[];
  perPageHF: (ResolvedHF | null)[][]; // each: [header|null, footer|null]
  perPageWatermark: (ResolvedWatermark | null)[];
  fonts: CollectedFont[];
  nodes: NodeRec[];
  formFields: CollectedFormField[];
  images: CollectedImage[];
}

// Node flag bits (must match Rust wasm/src/snapshot.rs)
export const F_BG = 0x01;
export const F_BORDER = 0x02;
export const F_RADIUS = 0x04;
export const F_OVERFLOW = 0x08;
export const F_OPACITY = 0x10;
export const F_FONT = 0x20;
export const F_IMAGE = 0x40;
export const F_RENDER_MODE = 0x80;
export const F_DIVISION_DISABLE = 0x100;
export const F_PAGE_BREAK = 0x200;
export const F_SHADOW = 0x400;
export const F_LINK = 0x800;
export const F_AVOID_IMAGE_SPLIT = 0x1000;
export const F_EXT_META = 0x2000;

export const EXT_BREAK = 0x0001;
export const EXT_ORPHANS = 0x0002;
export const EXT_TABLE = 0x0004;
export const EXT_POSITION = 0x0008;
export const EXT_PAGE_NAME = 0x0010;
export const EXT_COLUMNS = 0x0020;
export const EXT_STRUCT = 0x0040;

export const BREAK_AUTO = 0;
export const BREAK_PAGE = 1;
export const BREAK_AVOID = 2;
export const BREAK_LEFT = 3;
export const BREAK_RIGHT = 4;

export const TABLE_ROLE_TABLE = 1;
export const TABLE_ROLE_THEAD = 2;
export const TABLE_ROLE_TBODY = 3;
export const TABLE_ROLE_TFOOT = 4;
export const TABLE_ROLE_TR = 5;
/** `<td>`/`<th>` with rowspan > 1: spans several rows, may straddle page breaks. */
export const TABLE_ROLE_SPAN_CELL = 6;

export const TABLE_FLAG_DISABLE_THEAD = 0x01;
export const TABLE_FLAG_ENABLE_TFOOT = 0x02;

export const POS_FLOW = 0;
export const POS_RELATIVE = 1;
export const POS_ABSOLUTE = 2;
export const POS_FIXED = 3;

export const FORM_FIELD_KIND_TEXT = 1;
export const FORM_FIELD_KIND_TEXTAREA = 2;
export const FORM_FIELD_KIND_SELECT = 3;
export const FORM_FIELD_KIND_CHECKBOX = 4;
export const FORM_FIELD_KIND_RADIO = 5;
export const FORM_FIELD_KIND_DATE_TIME = 6;
export const FORM_FIELD_KIND_RANGE = 7;
export const FORM_FIELD_KIND_COLOR = 8;
export const FORM_FIELD_KIND_FILE = 9;
export const FORM_FIELD_KIND_PROGRESS = 10;
export const FORM_FIELD_KIND_METER = 11;

export const FORM_INTERACTIVE_NONE = 0;
export const FORM_INTERACTIVE_TEXT = 1;
export const FORM_INTERACTIVE_CHOICE = 2;
export const FORM_INTERACTIVE_CHECKBOX = 3;
export const FORM_INTERACTIVE_RADIO = 4;

export const FORM_FLAG_CHECKED = 0x01;
export const FORM_FLAG_DISABLED = 0x02;
export const FORM_FLAG_READONLY = 0x04;
export const FORM_FLAG_REQUIRED = 0x08;
export const FORM_FLAG_MULTIPLE = 0x10;
export const FORM_FLAG_PLACEHOLDER_SHOWN = 0x20;
export const FORM_FLAG_PASSWORD = 0x40;
