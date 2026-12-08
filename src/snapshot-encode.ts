/**
 * Binary Snapshot v17 encoder. Must match `wasm/src/snapshot.rs`.
 */
import { BinWriter } from './format';
import { parseColor } from './color';
import {
  CollectedFormField,
  EncodeArgs,
  EXT_BREAK,
  EXT_COLUMNS,
  EXT_ORPHANS,
  EXT_PAGE_NAME,
  EXT_POSITION,
  EXT_STRUCT,
  EXT_TABLE,
  F_BG,
  F_BORDER,
  F_DIVISION_DISABLE,
  F_EXT_META,
  F_FONT,
  F_IMAGE,
  F_LINK,
  F_OPACITY,
  F_OVERFLOW,
  F_PAGE_BREAK,
  F_RADIUS,
  F_RENDER_MODE,
  F_SHADOW,
  FORM_FLAG_CHECKED,
  FORM_FLAG_DISABLED,
  FORM_FLAG_MULTIPLE,
  FORM_FLAG_PASSWORD,
  FORM_FLAG_PLACEHOLDER_SHOWN,
  FORM_FLAG_READONLY,
  FORM_FLAG_REQUIRED,
  ResolvedHF,
  ResolvedPageHF,
  ResolvedWatermark,
} from './snapshot-protocol';

/** Encode collected data into the v17 snapshot binary, attaching per-page HF. */
export function encodeSnapshot(
  data: EncodeArgs,
  perPageHF: ResolvedPageHF[],
  perPageWatermark: (ResolvedWatermark | null)[] = [],
): Uint8Array {
  // Convert ResolvedPageHF[] to the [header, footer] pair shape encode() expects.
  const pairs: (ResolvedHF | null)[][] = perPageHF.map((hf) => [hf.header, hf.footer]);
  return encode({ ...data, perPageHF: pairs, perPageWatermark });
}

function writeHF(w: BinWriter, hf: ResolvedHF) {
  w.f32(hf.heightPx);
  w.f32(hf.padding[0]); w.f32(hf.padding[1]); w.f32(hf.padding[2]); w.f32(hf.padding[3]);
  w.u16(hf.slots.length);
  for (const slot of hf.slots) {
    const clen = BinWriter.utf8Len(slot.content);
    const flen = BinWriter.utf8Len(slot.fontFamily);
    w.u16(clen);
    w.utf8(slot.content);
    w.f32(slot.color[0]); w.f32(slot.color[1]); w.f32(slot.color[2]); w.f32(slot.color[3]);
    w.u16(flen);
    w.utf8(slot.fontFamily);
    w.f32(slot.fontSizePx);
    w.u16(slot.fontWeight);
    w.u8(slot.italic);
    w.u8(slot.position);
    if (slot.position === 9 && slot.custom) {
      w.f32(slot.custom[0]); w.f32(slot.custom[1]);
    } else if (slot.position === 10 && slot.customPosition) {
      w.f32(slot.customPosition.xPct);
      w.f32(slot.customPosition.xOffsetPx);
      w.f32(slot.customPosition.yPct);
      w.f32(slot.customPosition.yOffsetPx);
      w.u8(slot.customPosition.anchor);
    }
  }
}

function writeOptHF(w: BinWriter, hf: ResolvedHF | null) {
  if (hf) {
    w.u8(1);
    writeHF(w, hf);
  } else {
    w.u8(0);
  }
}

function writeWatermark(w: BinWriter, watermark: ResolvedWatermark) {
  w.u8(watermark.kind);
  w.f32(watermark.angleDeg);
  w.f32(watermark.spacing[0]); w.f32(watermark.spacing[1]);
  w.f32(watermark.offset[0]); w.f32(watermark.offset[1]);
  w.u8(watermark.layer);
  if (watermark.kind === 0) {
    const tlen = BinWriter.utf8Len(watermark.text);
    const famLen = BinWriter.utf8Len(watermark.fontFamily);
    w.u16(tlen);
    w.utf8(watermark.text);
    w.f32(watermark.color[0]); w.f32(watermark.color[1]); w.f32(watermark.color[2]); w.f32(watermark.color[3]);
    w.u16(famLen);
    w.utf8(watermark.fontFamily);
    w.f32(watermark.fontSizePx);
    w.u16(watermark.fontWeight);
    w.u8(watermark.italic);
  } else {
    w.u32(watermark.imageId);
    w.f32(watermark.imageWidthPx);
    w.f32(watermark.imageHeightPx);
    w.f32(watermark.opacity);
  }
}

function writeOptWatermark(w: BinWriter, watermark: ResolvedWatermark | null) {
  if (watermark) {
    w.u8(1);
    writeWatermark(w, watermark);
  } else {
    w.u8(0);
  }
}

function writeString32(w: BinWriter, value: string): void {
  const len = BinWriter.utf8Len(value);
  w.u32(len);
  w.utf8(value);
}

function writeFormField(w: BinWriter, field: CollectedFormField): void {
  let flags = 0;
  if (field.checked) flags |= FORM_FLAG_CHECKED;
  if (field.disabled) flags |= FORM_FLAG_DISABLED;
  if (field.readonly) flags |= FORM_FLAG_READONLY;
  if (field.required) flags |= FORM_FLAG_REQUIRED;
  if (field.multiple) flags |= FORM_FLAG_MULTIPLE;
  if (field.placeholderShown) flags |= FORM_FLAG_PLACEHOLDER_SHOWN;
  if (field.password) flags |= FORM_FLAG_PASSWORD;
  w.u32(field.id);
  w.u32(field.nodeId);
  w.u8(field.kind);
  w.u8(field.interactiveKind);
  w.u8(field.textAlign);
  w.u16(flags);
  w.f32(field.padding[0]);
  w.f32(field.padding[1]);
  w.f32(field.padding[2]);
  w.f32(field.padding[3]);
  writeString32(w, field.name);
  writeString32(w, field.value);
  writeString32(w, field.defaultValue);
  writeString32(w, field.placeholder);
  w.u32(field.options.length);
  for (const option of field.options) {
    writeString32(w, option.label);
    writeString32(w, option.value);
    w.u8(option.selected ? 1 : 0);
  }
}

function encode(a: EncodeArgs): Uint8Array {
  const w = new BinWriter();
  w.bytes(new Uint8Array([0x44, 0x32, 0x50, 0x31])); // "D2P1"
  w.u32(17); // version 17 (breaks/orphans/thead/@page/columns/positioning/tagged/PDF-A)
  w.f32(a.pageWidthPt);
  w.f32(a.pageHeightPt);
  w.f32(a.mTop);
  w.f32(a.mRight);
  w.f32(a.mBottom);
  w.f32(a.mLeft);

  // Config block
  w.u8(a.precision);
  w.u8(a.pagination ? 1 : 0);
  const bg = a.backgroundColor == null ? null : parseColor(a.backgroundColor);
  w.u8(bg && bg[3] > 0.001 ? 1 : 0);
  if (bg && bg[3] > 0.001) {
    w.f32(bg[0]); w.f32(bg[1]); w.f32(bg[2]); w.f32(bg[3]);
  }
  w.f32(a.headerHPx);
  w.f32(a.footerHPx);
  const hasStatic = a.staticHeader || a.staticFooter;
  w.u8(hasStatic ? 1 : 0);
  if (hasStatic) {
    writeOptHF(w, a.staticHeader);
    writeOptHF(w, a.staticFooter);
  }
  // bit 0: FlateDecode content/image streams; bit 1: PDF 1.5+ /ObjStm + /XRef stream
  const compressFlags = (a.compress ? 1 : 0) | (a.objectStreams ? 2 : 0);
  w.u8(compressFlags);
  writeOptWatermark(w, a.staticWatermark);

  // v16: metadata block
  w.u8(a.metadata ? 1 : 0);
  if (a.metadata) {
    writeString32(w, a.metadata.title);
    writeString32(w, a.metadata.author);
    writeString32(w, a.metadata.subject);
    writeString32(w, a.metadata.keywords);
    writeString32(w, a.metadata.creator);
    writeString32(w, a.metadata.producer);
    writeString32(w, a.metadata.creationDate);
    writeString32(w, a.metadata.modDate);
  }

  // v17: Tagged PDF, PDF/A, docLang, table repeat, fixed mode, @page rules
  w.u8(a.tagged ? 1 : 0);
  w.u8(a.pdfA ?? 0);
  const docLang = a.docLang ?? '';
  w.u16(BinWriter.utf8Len(docLang));
  w.utf8(docLang);
  w.u8(a.repeatTableFlags ?? 1);
  w.u8(a.fixedElementMode ?? 0);
  const pageRules = a.pageRules ?? [];
  w.u16(pageRules.length);
  for (const r of pageRules) {
    w.u8(r.selectorKind);
    w.u16(BinWriter.utf8Len(r.name));
    w.utf8(r.name);
    if (r.sizePt) {
      w.u8(1);
      w.f32(r.sizePt[0]);
      w.f32(r.sizePt[1]);
    } else {
      w.u8(0);
    }
    if (r.marginPt) {
      w.u8(1);
      w.f32(r.marginPt[0]);
      w.f32(r.marginPt[1]);
      w.f32(r.marginPt[2]);
      w.f32(r.marginPt[3]);
    } else {
      w.u8(0);
    }
    w.u8(r.marginBoxes.length);
    for (const mb of r.marginBoxes) {
      w.u8(mb.boxId);
      w.u16(BinWriter.utf8Len(mb.content));
      w.utf8(mb.content);
      w.f32(mb.color[0]); w.f32(mb.color[1]); w.f32(mb.color[2]); w.f32(mb.color[3]);
      if (mb.bg) {
        w.u8(1);
        w.f32(mb.bg[0]); w.f32(mb.bg[1]); w.f32(mb.bg[2]); w.f32(mb.bg[3]);
      } else {
        w.u8(0);
      }
      w.u16(BinWriter.utf8Len(mb.family));
      w.utf8(mb.family);
      w.f32(mb.fontSizePx);
      w.u16(mb.weight);
      w.u8(mb.italic);
      w.u8(mb.align);
      w.u8(mb.valign);
    }
  }

  // Fonts block
  w.u32(a.fonts.length);
  for (const f of a.fonts) {
    const famLen = BinWriter.utf8Len(f.family);
    w.u16(famLen);
    w.utf8(f.family);
    w.u8(f.style);
    w.u16(f.weight);
    w.u8(f.iconFont ? 1 : 0);
    w.u32(f.bytes.length);
    w.bytes(f.bytes);
  }

  // Per-page HF block
  w.u32(a.perPageHF.length);
  for (const pair of a.perPageHF) {
    writeOptHF(w, pair[0]);
    writeOptHF(w, pair[1]);
  }

  // Per-page watermark block
  w.u32(a.perPageWatermark.length);
  for (const watermark of a.perPageWatermark) {
    writeOptWatermark(w, watermark);
  }

  // Nodes
  w.u32(a.nodes.length);
  for (const n of a.nodes) {
    w.u32(n.id);
    w.i32(n.parent);
    w.u8(n.kind);
    w.f32(n.x); w.f32(n.y); w.f32(n.w); w.f32(n.h);
    let flags = n.flags;
    if (n.bg) flags |= F_BG;
    if (n.border) flags |= F_BORDER;
    if (n.shadow && n.shadow.length > 0) flags |= F_SHADOW;
    if (n.radius) flags |= F_RADIUS;
    if (n.overflowHidden) flags |= F_OVERFLOW;
    if (n.opacity !== undefined) flags |= F_OPACITY;
    if (n.font) flags |= F_FONT;
    if (n.imageId !== undefined) flags |= F_IMAGE;
    if (n.renderMode !== 0) flags |= F_RENDER_MODE;
    if (n.divisionDisable) flags |= F_DIVISION_DISABLE;
    if (n.pageBreak) flags |= F_PAGE_BREAK;
    if (n.href) flags |= F_LINK;
    if (n.ext) flags |= F_EXT_META;
    w.u16(flags);
    if (n.bg) {
      w.f32(n.bg[0]); w.f32(n.bg[1]); w.f32(n.bg[2]); w.f32(n.bg[3]);
    }
    if (n.border) {
      w.f32(n.border.w[0]); w.f32(n.border.w[1]); w.f32(n.border.w[2]); w.f32(n.border.w[3]);
      for (let i = 0; i < 4; i++) {
        w.f32(n.border.c[i][0]); w.f32(n.border.c[i][1]); w.f32(n.border.c[i][2]); w.f32(n.border.c[i][3]);
      }
      w.u8(n.border.s[0]); w.u8(n.border.s[1]); w.u8(n.border.s[2]); w.u8(n.border.s[3]);
    }
    if (n.shadow && n.shadow.length > 0) {
      w.u8(n.shadow.length);
      for (const s of n.shadow) {
        w.f32(s.x); w.f32(s.y); w.f32(s.blur); w.f32(s.spread);
        w.f32(s.color[0]); w.f32(s.color[1]); w.f32(s.color[2]); w.f32(s.color[3]);
      }
    }
    if (n.radius) {
      w.f32(n.radius[0]); w.f32(n.radius[1]); w.f32(n.radius[2]); w.f32(n.radius[3]);
    }
    if (n.opacity !== undefined) w.f32(n.opacity);
    if (n.font) {
      const famLen = BinWriter.utf8Len(n.font.family);
      w.u16(famLen);
      w.utf8(n.font.family);
      w.f32(n.font.sizePx);
      w.u16(n.font.weight);
      w.u8(n.font.italic);
      w.f32(n.font.color[0]); w.f32(n.font.color[1]); w.f32(n.font.color[2]); w.f32(n.font.color[3]);
      w.f32(n.font.lineHeightPx);
      w.u8(n.font.align);
      w.f32(n.font.letterSpacingPx);
      w.f32(n.font.wordSpacingPx);
      w.u8(n.font.preserveWhitespace);
      w.u8(n.font.decorationLineMask);
      w.f32(n.font.decorationThicknessPx);
    }
    if (n.imageId !== undefined) {
      w.u32(n.imageId);
      w.u8(n.objectFit ?? 0);
      w.f32(n.objectPositionXPct ?? 0.5);
      w.f32(n.objectPositionXOffsetPx ?? 0);
      w.f32(n.objectPositionYPct ?? 0.5);
      w.f32(n.objectPositionYOffsetPx ?? 0);
    }
    if (n.renderMode !== 0) w.u8(n.renderMode);
    if (n.href) {
      const hrefLen = BinWriter.utf8Len(n.href);
      w.u32(hrefLen);
      w.utf8(n.href);
    }
    if (n.kind === 1) {
      const text = n.text ?? '';
      const tlen = BinWriter.utf8Len(text);
      w.u32(tlen);
      w.utf8(text);
      const lines = n.lines ?? [];
      w.u32(lines.length);
      for (const l of lines) {
        w.f32(l.x); w.f32(l.y); w.f32(l.w); w.f32(l.h);
        w.u32(l.start); w.u32(l.end);
      }
    }
    if (n.ext) {
      const e = n.ext;
      let extMask = 0;
      if ((e.breakBefore ?? 0) !== 0 || (e.breakAfter ?? 0) !== 0) extMask |= EXT_BREAK;
      if ((e.orphans ?? 0) > 0 || (e.widows ?? 0) > 0) extMask |= EXT_ORPHANS;
      if ((e.tableRole ?? 0) !== 0 || (e.tableFlags ?? 0) !== 0) extMask |= EXT_TABLE;
      if ((e.positionKind ?? 0) !== 0) extMask |= EXT_POSITION;
      if ((e.pageNameIdx ?? -1) >= 0) extMask |= EXT_PAGE_NAME;
      if ((e.columnCount ?? 0) > 1) extMask |= EXT_COLUMNS;
      if ((e.structRole ?? 0) !== 0 || (e.altText && e.altText.length > 0)) extMask |= EXT_STRUCT;
      w.u16(extMask);
      if (extMask & EXT_BREAK) {
        w.u8(e.breakBefore ?? 0);
        w.u8(e.breakAfter ?? 0);
      }
      if (extMask & EXT_ORPHANS) {
        w.u16(e.orphans ?? 0);
        w.u16(e.widows ?? 0);
      }
      if (extMask & EXT_TABLE) {
        w.u8(e.tableRole ?? 0);
        w.u8(e.tableFlags ?? 0);
      }
      if (extMask & EXT_POSITION) {
        w.u8(e.positionKind ?? 0);
        w.i32(e.containingBlock ?? -1);
      }
      if (extMask & EXT_PAGE_NAME) {
        w.i16(e.pageNameIdx ?? -1);
      }
      if (extMask & EXT_COLUMNS) {
        w.u8(e.columnCount ?? 0);
        w.f32(e.columnGapPx ?? 0);
        w.f32(e.columnRuleWPx ?? 0);
        const rc = e.columnRuleColor ?? [0, 0, 0, 1];
        w.f32(rc[0]); w.f32(rc[1]); w.f32(rc[2]); w.f32(rc[3]);
        w.u8(e.columnRuleStyle ?? 0);
      }
      if (extMask & EXT_STRUCT) {
        w.u8(e.structRole ?? 0);
        const alt = e.altText ?? '';
        w.u16(BinWriter.utf8Len(alt));
        w.utf8(alt);
      }
    }
  }

  // Form fields
  w.u32(a.formFields.length);
  for (const field of a.formFields) {
    writeFormField(w, field);
  }

  // Images
  w.u32(a.images.length);
  for (const img of a.images) {
    w.u32(img.id);
    w.u32(img.width);
    w.u32(img.height);
    w.u8(img.format);
    w.u32(img.bytes.length);
    w.bytes(img.bytes);
  }

  return w.result();
}
