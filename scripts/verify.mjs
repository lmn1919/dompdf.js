// End-to-end smoke test for the WASM PDF writer (no browser needed).
// Builds a Snapshot v3, calls render_pdf + count_pages, and validates the PDF.
import { readFileSync, existsSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import assert from 'node:assert/strict';
import { rollup } from 'rollup';
import ts from 'typescript';

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(scriptDir, '..');
const wasmPath = path.join(root, 'wasm/pkg/dom2pdf_wasm.wasm');
const wasmBytes = readFileSync(wasmPath);

// Bundle the production TS modules for verification. For WASM glue, use the
// binary built by npm test; the checked-in base64 is refreshed by npm run build.
async function loadSourceModule(entry) {
  const wasmId = '\0verify-wasm';
  const bundle = await rollup({
    input: path.join(root, 'src', entry),
    plugins: [
      {
        name: 'verify-source',
        resolveId(source, importer) {
          if (source === './wasm-base64') return wasmId;
          if (importer && source.startsWith('.')) {
            const candidate = path.resolve(path.dirname(importer), `${source}.ts`);
            if (existsSync(candidate)) return candidate;
          }
        },
        load(id) {
          if (id === wasmId) {
            return `export const WASM_BASE64 = ${JSON.stringify(wasmBytes.toString('base64'))};
export const WASM_BYTE_LENGTH = ${wasmBytes.length};`;
          }
        },
        transform(code, id) {
          if (!id.endsWith('.ts')) return null;
          return ts.transpileModule(code, {
            compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ESNext },
          }).outputText;
        },
      },
    ],
  });
  try {
    const { output } = await bundle.generate({ format: 'es' });
    return await import(`data:text/javascript;base64,${Buffer.from(output[0].code).toString('base64')}`);
  } finally {
    await bundle.close();
  }
}

// Use the production writer so snapshot fixtures exercise its length prefixes.
const { BinWriter } = await loadSourceModule('format.ts');

// flag bits (match Rust snapshot.rs)
const F_BG = 0x01, F_BORDER = 0x02, F_RADIUS = 0x04, F_OVERFLOW = 0x08,
  F_OPACITY = 0x10, F_FONT = 0x20, F_IMAGE = 0x40, F_RENDER_MODE = 0x80;

function writeHF(w, hf) {
  const clen = BinWriter.utf8Len(hf.content);
  w.u16(clen); w.utf8(hf.content);
  w.f32(hf.heightPx);
  w.f32(hf.color[0]); w.f32(hf.color[1]); w.f32(hf.color[2]); w.f32(hf.color[3]);
  w.f32(hf.fontSizePx);
  w.u8(hf.position);
  if (hf.position === 9) { w.f32(hf.custom[0]); w.f32(hf.custom[1]); }
  w.f32(hf.padding[0]); w.f32(hf.padding[1]); w.f32(hf.padding[2]); w.f32(hf.padding[3]);
}
function writeOptHF(w, hf) {
  if (hf) { w.u8(1); writeHF(w, hf); } else { w.u8(0); }
}

/**
 * Build a snapshot (v10 by default; v15 for text-decoration coverage).
 * opts: { version?, pagination, header, footer, fontBytes?, fontFamily?, chinese?, text?,
 *         decorationLineMask?, decorationThicknessPx? }
 */
function buildSnapshot(opts = {}) {
  const w = new BinWriter();
  const version = opts.version ?? 10;
  // header
  w.bytes(Buffer.from('D2P1'));
  w.u32(version);
  w.f32(595.28); // pageWidthPt
  w.f32(841.89); // pageHeightPt
  w.f32(36); w.f32(36); w.f32(36); w.f32(36); // margins

  // config block
  w.u8(2); // precision
  w.u8(opts.pagination ? 1 : 0);
  const bg = [1, 1, 1, 1];
  w.u8(opts.background ? 1 : 0);
  if (opts.background) { w.f32(bg[0]); w.f32(bg[1]); w.f32(bg[2]); w.f32(bg[3]); }
  const headerH = opts.header ? opts.header.heightPx : 0;
  const footerH = opts.footer ? opts.footer.heightPx : 0;
  w.f32(headerH); w.f32(footerH);
  const hasStatic = opts.header || opts.footer;
  w.u8(hasStatic ? 1 : 0);
  if (hasStatic) { writeOptHF(w, opts.header || null); writeOptHF(w, opts.footer || null); }
  w.u8(0); // compress disabled
  w.u8(0); // no static watermark
  // v16: metadata block (PDF Info dictionary)
  if (version >= 16) {
    const md = opts.metadata;
    if (md) {
      w.u8(1);
      const fields = [
        md.title ?? '', md.author ?? '', md.subject ?? '', md.keywords ?? '',
        md.creator ?? '', md.producer ?? '', md.creationDate ?? '', md.modDate ?? '',
      ];
      for (const v of fields) {
        w.u32(BinWriter.utf8Len(v));
        w.utf8(v);
      }
    } else {
      w.u8(0);
    }
  }

  // fonts block
  const fonts = opts.fontBytes ? [{
    family: opts.fontFamily, style: 0, weight: 400, iconFont: false, bytes: opts.fontBytes,
  }] : [];
  w.u32(fonts.length);
  for (const f of fonts) {
    w.u16(BinWriter.utf8Len(f.family)); w.utf8(f.family);
    w.u8(f.style); w.u16(f.weight); w.u8(f.iconFont ? 1 : 0);
    w.u32(f.bytes.length); w.bytes(f.bytes);
  }

  // per-page HF block (empty for object form)
  w.u32(0);
  // per-page watermark block (empty for object form)
  w.u32(0);

  // nodes
  const text = opts.text ?? (opts.chinese ? '你好，PDF！中文测试。' : 'Hello, PDF!');
  const tlen = BinWriter.utf8Len(text);
  w.u32(3); // nodeCount

  // node 0: box with bg
  w.u32(0); w.i32(-1); w.u8(0);
  w.f32(0); w.f32(0); w.f32(500); w.f32(60);
  let boxFlags = F_BG;
  if (opts.boxOpacity != null) boxFlags |= F_OPACITY;
  w.u16(boxFlags);
  w.f32(0.1); w.f32(0.2); w.f32(0.8); w.f32(1);
  if (opts.boxOpacity != null) w.f32(opts.boxOpacity);

  // node 1: text
  w.u32(1); w.i32(0); w.u8(1);
  w.f32(10); w.f32(10); w.f32(480); w.f32(20);
  w.u16(F_FONT);
  const fam = opts.fontBytes ? opts.fontFamily : 'Helvetica';
  w.u16(BinWriter.utf8Len(fam)); w.utf8(fam);
  w.f32(16); w.u16(400); w.u8(0);
  w.f32(0); w.f32(0); w.f32(0); w.f32(1);
  w.f32(20); w.u8(0); w.f32(0); w.f32(0); w.u8(0);
  if (version >= 15) {
    w.u8(opts.decorationLineMask ?? 0);
    w.f32(opts.decorationThicknessPx ?? 0);
  }
  w.u32(tlen); w.utf8(text);
  w.u32(1);
  w.f32(10); w.f32(10); w.f32(200); w.f32(20);
  w.u32(0); w.u32(tlen);

  // node 2: image
  w.u32(2); w.i32(0); w.u8(2);
  w.f32(10); w.f32(80); w.f32(100); w.f32(50);
  w.u16(F_IMAGE);
  w.u32(1); w.u8(0);
  if (version >= 13) {
    w.f32(0.5); w.f32(0);
    w.f32(0.5); w.f32(0);
  }

  if (version >= 11) {
    w.u32(0); // formFieldCount
  }

  // image 1
  w.u32(1); // imageCount
  const jpeg = Buffer.from('FAKEJPEGBYTES', 'latin1');
  w.u32(1); w.u32(100); w.u32(50); w.u8(0); w.u32(jpeg.length); w.bytes(jpeg);

  return w.result();
}

const { instance } = await WebAssembly.instantiate(wasmBytes, {
  env: {
    report_progress() {},
  },
});
const ex = instance.exports;

function render(snap) {
  const inPtr = ex.alloc(snap.length);
  new Uint8Array(ex.memory.buffer, inPtr, snap.length).set(snap);
  const outPtr = ex.render_pdf(inPtr, snap.length);
  const outLen = ex.render_pdf_len();
  ex.dealloc(inPtr, snap.length);
  if (!outPtr || !outLen) {
    const ip2 = ex.alloc(snap.length);
    new Uint8Array(ex.memory.buffer, ip2, snap.length).set(snap);
    try {
      const p2 = ex.inspect(ip2, snap.length);
      const l2 = ex.inspect_len();
      try {
        const msg = new TextDecoder().decode(new Uint8Array(ex.memory.buffer, p2, l2));
        throw new Error('render_pdf returned empty. inspect says:\n' + msg);
      } finally {
        ex.free_inspect(p2, l2);
      }
    } finally {
      ex.dealloc(ip2, snap.length);
    }
  }
  const pdf = new Uint8Array(ex.memory.buffer, outPtr, outLen).slice();
  ex.free_pdf(outPtr, outLen);
  return pdf;
}

function countPages(snap) {
  const inPtr = ex.alloc(snap.length);
  new Uint8Array(ex.memory.buffer, inPtr, snap.length).set(snap);
  const n = ex.count_pages(inPtr, snap.length);
  ex.dealloc(inPtr, snap.length);
  return n;
}

let failures = 0;
function check(name, cond, extra = '') {
  if (cond) {
    console.log(`  PASS: ${name}`);
  } else {
    console.error(`  FAIL: ${name} ${extra}`);
    failures++;
  }
}

// ---- Test 1: paginated Latin doc with header/footer ----
console.log('Test 1: paginated Latin doc with static header/footer');
const header = {
  content: 'dompdf report', heightPx: 50,
  color: [0.2, 0.2, 0.2, 1], fontSizePx: 12, position: 0, custom: null, padding: [0, 24, 0, 24],
};
const footer = {
  content: 'Page ${currentPage}/${totalPages}', heightPx: 50,
  color: [0.2, 0.2, 0.2, 1], fontSizePx: 12, position: 0, custom: null, padding: [0, 24, 0, 24],
};
const snap1 = buildSnapshot({ pagination: true, background: true, header, footer });
const total1 = countPages(snap1);
check('count_pages returns >= 1', total1 >= 1, `(got ${total1})`);
const pdf1 = render(snap1);
const latin1 = Buffer.from(pdf1).toString('latin1');
check('PDF header %PDF-1.4', latin1.startsWith('%PDF-1.4'));
check('has %%EOF', latin1.includes('%%EOF'));
check('has Catalog', latin1.includes('/Type /Catalog'));
check('has Pages', latin1.includes('/Type /Pages'));
check('has Page', latin1.includes('/Type /Page'));
check('has Helvetica font', latin1.includes('/Helvetica'));
check('has startxref', latin1.includes('startxref'));
check('has Image XObject', latin1.includes('/Subtype /Image'));
check('has DCTDecode', latin1.includes('/Filter /DCTDecode'));
check('image referenced via Do', latin1.includes('/Im1 ') && latin1.includes(' Do'));
// footer placeholder resolved on page 1: "Page 1/<total>"
const footerHex = Buffer.from('Page 1/', 'latin1').toString('hex').toUpperCase();
check('footer placeholder resolved (Page 1/)', latin1.includes(footerHex), `(looked for ${footerHex})`);
// header text "dompdf" hex
const headerHex = Buffer.from('dompdf', 'latin1').toString('hex').toUpperCase();
check('header text present', latin1.includes(headerHex));

// ---- Test 2: single-page mode (pagination false) ----
console.log('Test 2: single-page mode');
const snap2 = buildSnapshot({ pagination: false });
const total2 = countPages(snap2);
check('single-page count == 1', total2 === 1, `(got ${total2})`);
const pdf2 = render(snap2);
const latin2 = Buffer.from(pdf2).toString('latin1');
// MediaBox height should be content-driven, not the full 841.89
const mbMatch = latin2.match(/\/MediaBox \[0 0 595[\.\d]* ([\d.]+)\]/);
check('single-page MediaBox height present', !!mbMatch, `(MediaBox: ${mbMatch ? mbMatch[0] : 'not found'})`);
if (mbMatch) {
  const h = parseFloat(mbMatch[1]);
  check('single-page height < full page height (content-driven)', h < 841.89, `(h=${h})`);
}

// ---- Test 3: CID font embedding (Chinese) ----
console.log('Test 3: CID font embedding with Source Han Sans');
const fontPath = path.join(root, 'examples/SourceHanSansSC-Regular.ttf');
if (existsSync(fontPath)) {
  const fontBytes = readFileSync(fontPath);
  const fam = 'SourceHanSansSC-Regular';
  const snap3 = buildSnapshot({
    pagination: true, background: true,
    fontBytes, fontFamily: fam, chinese: true,
  });
  const total3 = countPages(snap3);
  check('chinese doc count_pages >= 1', total3 >= 1, `(got ${total3})`);
  const pdf3 = render(snap3);
  const latin3 = Buffer.from(pdf3).toString('latin1');
  check('has Type0 font', latin3.includes('/Subtype /Type0'));
  check('has CIDFontType2', latin3.includes('/Subtype /CIDFontType2'));
  check('has Identity-H encoding', latin3.includes('/Identity-H'));
  check('has CIDToGIDMap /Identity', latin3.includes('/CIDToGIDMap /Identity'));
  check('has FontFile2 (embedded TTF)', latin3.includes('/FontFile2'));
  check('has ToUnicode CMap', latin3.includes('beginbfchar'));
  check('has ToUnicode codespacerange', latin3.includes('begincodespacerange'));
  check('PDF size still grows vs Latin baseline', pdf3.length > pdf1.length + 1000,
    `(pdf3=${pdf3.length} pdf1=${pdf1.length})`);
  check('subset font is far smaller than raw TTF', pdf3.length < fontBytes.length / 20,
    `(pdf3=${pdf3.length} font=${fontBytes.length})`);
  console.log(`  info: chinese PDF = ${pdf3.length} bytes (subset from ${fontBytes.length} bytes TTF)`);
} else {
  console.log('  SKIP: Source Han font not found at', fontPath);
}

// ---- Test 4: node opacity via ExtGState ----
console.log('Test 4: opacity uses ExtGState resources');
const snap4 = buildSnapshot({ pagination: true, background: true, boxOpacity: 0.5 });
const pdf4 = render(snap4);
const latin4 = Buffer.from(pdf4).toString('latin1');
check('has ExtGState resource dictionary', latin4.includes('/ExtGState <<'));
check('has opacity object', latin4.includes('/Type /ExtGState /ca 0.5 /CA 0.5'));
check('content stream applies gs operator', latin4.includes('/GS500 gs'));

// ---- Test 5: composite glyph dependencies keep Identity CIDs aligned ----
console.log('Test 5: composite glyph dependencies keep Identity CIDs aligned');
const compositeFontPath = path.join(root, 'assets/symbol-fallback.ttf');
if (existsSync(compositeFontPath)) {
  const compositeFontBytes = readFileSync(compositeFontPath);
  const snap5 = buildSnapshot({
    pagination: true,
    fontBytes: compositeFontBytes,
    fontFamily: 'SymbolFallback',
    text: '\u00E1', // aacute is a composite glyph in the fixture font
  });
  const pdf5 = render(snap5);
  const latin5 = Buffer.from(pdf5).toString('latin1');
  // .notdef, "a", and "acute" precede aacute in this subset, so the
  // Identity-mapped content CID and ToUnicode source must both be GID 3.
  check('content CID includes composite component slots', latin5.includes('<0003> Tj'));
  check(
    'ToUnicode uses the same composite CID',
    latin5.includes('<0003> <00E1>'),
  );
} else {
  console.log('  SKIP: symbol fallback font not found at', compositeFontPath);
}

// ---- Test 6: underline/strikethrough draw vector decoration lines ----
console.log('Test 6: text decorations draw vector lines');
const snap6 = buildSnapshot({
  version: 15,
  pagination: true,
  text: 'Decorated text',
  decorationLineMask: 0x01 | 0x02,
});
const pdf6 = render(snap6);
const latin6 = Buffer.from(pdf6).toString('latin1');
const decorationStrokeCount = (latin6.match(/ l S\r?\n/g) || []).length;
check('decoration stroke color emitted', latin6.includes(' RG '));
check('underline and strikethrough strokes emitted', decorationStrokeCount >= 2, `(count=${decorationStrokeCount})`);

// ---- Test 7: v16 metadata (PDF Info dictionary) ----
console.log('Test 7: PDF metadata (Info dictionary)');
// UTF-16BE + BOM hex, as the writer emits Info strings.
const mdHex = (s) => 'FEFF' + Buffer.from(s, 'utf16le').swap16().toString('hex').toUpperCase();
const md = {
  title: 'My Report',
  author: '张三',
  subject: 'Metadata test',
  keywords: 'pdf, metadata',
  creator: 'verify.mjs',
  producer: 'dompdf.js',
  creationDate: "D:20260102123456+08'00'",
  modDate: "D:20260102123456+08'00'",
};
const snap7 = buildSnapshot({ version: 16, pagination: true, background: true, metadata: md });
const total7 = countPages(snap7);
check('metadata doc count_pages >= 1', total7 >= 1, `(got ${total7})`);
const pdf7 = render(snap7);
const latin7 = Buffer.from(pdf7).toString('latin1');
check('trailer references /Info', /\/Info \d+ 0 R/.test(latin7));
for (const key of ['Title', 'Author', 'Subject', 'Keywords', 'Creator', 'Producer', 'CreationDate', 'ModDate']) {
  check(`Info has /${key}`, latin7.includes(`/${key} <FEFF`));
}
check('ASCII title as UTF-16BE hex', latin7.includes(`/Title <${mdHex('My Report')}>`));
check('Chinese author as UTF-16BE hex', latin7.includes(`/Author <${mdHex('张三')}>`));
check('producer value', latin7.includes(`/Producer <${mdHex('dompdf.js')}>`));
check('creation date value', latin7.includes(`/CreationDate <${mdHex("D:20260102123456+08'00'")}>`));
// v16 snapshot without metadata: no Info dict, byte-compatible with v15 output.
const snap7b = buildSnapshot({ version: 16, pagination: true, background: true });
const pdf7b = render(snap7b);
const latin7b = Buffer.from(pdf7b).toString('latin1');
check('no /Info without metadata', !/\/Info \d+ 0 R/.test(latin7b));
check('no /Author without metadata', !latin7b.includes('/Author'));

// ---- Test 8: inspect releases its input and result buffers ----
console.log('Test 8: inspect buffer ownership through the JS glue');
const glue = await loadSourceModule('wasm-glue.ts');
const inspectMemory = (await glue.initWasm()).exports.memory;
const inspectSnap = buildSnapshot({ pagination: true, text: 'Inspect regression. '.repeat(500) });
const summary = await glue.inspectSnapshot(inspectSnap);
check('inspect returns the snapshot summary', summary.startsWith('nodes=3 images=1 fonts=0'));
check('inspect reports invalid snapshots', (await glue.inspectSnapshot(new Uint8Array([0]))).startsWith('error:'));

async function checkInspectMemory(name, run) {
  // Wasm memory cannot shrink. Warm the allocator, then check that repeated
  // calls reuse its buffers instead of continually growing linear memory.
  for (let i = 0; i < 20; i++) await run();
  const before = inspectMemory.buffer.byteLength;
  for (let i = 0; i < 200; i++) await run();
  const after = inspectMemory.buffer.byteLength;
  check(name, after === before, `(before=${before}, after=${after})`);
}

await checkInspectMemory('repeated inspect calls reuse memory', async () => {
  assert.equal(await glue.inspectSnapshot(inspectSnap), summary);
});

const OriginalTextDecoder = globalThis.TextDecoder;
try {
  globalThis.TextDecoder = class extends OriginalTextDecoder {
    decode() { throw new Error('forced decode failure'); }
  };
  await checkInspectMemory('failed decodes release inspect buffers', async () => {
    await assert.rejects(glue.inspectSnapshot(inspectSnap), /forced decode failure/);
  });
} finally {
  globalThis.TextDecoder = OriginalTextDecoder;
}
check('inspect still works after a decode failure', (await glue.inspectSnapshot(inspectSnap)) === summary);

// ---- Test 9: UTF-8 length prefixes match TextEncoder ----
console.log('Test 9: UTF-8 lengths and unpaired surrogates');
const utf8Cases = [
  ['empty', ''],
  ['ASCII', 'Hello, PDF!'],
  ['two-byte characters', '\u0080\u07ff'],
  ['three-byte characters', '\u0800中文\uffff'],
  ['emoji', '😀🚀'],
  ['surrogate pair boundaries', '\ud800\udc00\udbff\udfff'],
  ['lone high surrogate', '\ud800'],
  ['last high surrogate', '\udbff'],
  ['lone low surrogate', '\udc00'],
  ['last low surrogate', '\udfff'],
  ['high surrogate before ASCII', '\ud800A'],
  ['high surrogate before Chinese', '\ud800中'],
  ['consecutive high surrogates', '\ud800\ud800'],
  ['reversed surrogate pair', '\udc00\ud800'],
  ['high surrogate before emoji', '\ud800😀'],
  ['mixed text', 'A\ud800中😀\udfffZ\udbff'],
];
const textEncoder = new TextEncoder();
for (const [name, text] of utf8Cases) {
  const expected = textEncoder.encode(text).length;
  const actual = BinWriter.utf8Len(text);
  check(`UTF-8 length: ${name}`, actual === expected, `(expected=${expected}, got=${actual})`);
}

for (const title of ['\ud800', '\udfff', 'A\ud800中😀\udfffZ\udbff']) {
  const label = JSON.stringify(title);
  try {
    const snapshot = buildSnapshot({
      version: 16,
      pagination: true,
      metadata: { title, author: 'After title' },
    });
    const pdf = Buffer.from(render(snapshot)).toString('latin1');
    const normalizedTitle = new TextDecoder().decode(textEncoder.encode(title));
    check(`metadata title ${label} uses replacement characters`, pdf.includes(`/Title <${mdHex(normalizedTitle)}>`));
    check(`metadata after ${label} stays aligned`, pdf.includes(`/Author <${mdHex('After title')}>`));
  } catch (error) {
    check(`metadata title ${label} renders`, false, error.message);
  }
}

// Test 10: Snapshot v17 end-to-end (TS encodeSnapshot -> WASM render_pdf)
console.log('Test 10: Snapshot v17 end-to-end (breaks, thead, @page, tagged, PDF/A-2b)');
{
  const { encodeSnapshot } = await loadSourceModule('snapshot.ts');
  const baseFont = {
    family: 'Helvetica',
    sizePx: 12,
    weight: 400,
    italic: 0,
    color: [0, 0, 0, 1],
    lineHeightPx: 16,
    align: 0,
    letterSpacingPx: 0,
    wordSpacingPx: 0,
    preserveWhitespace: 0,
    decorationLineMask: 0,
    decorationThicknessPx: 0,
  };
  const v17Snap = encodeSnapshot({
    pageWidthPt: 595.28,
    pageHeightPt: 150, // 200px content height
    mTop: 0, mRight: 0, mBottom: 0, mLeft: 0,
    precision: 2,
    pagination: true,
    compress: false,
    backgroundColor: null,
    headerHPx: 0,
    footerHPx: 0,
    staticHeader: null,
    staticFooter: null,
    staticWatermark: null,
    metadata: {
      title: 'v17 Compliance',
      author: 'dompdf.js',
      subject: '',
      keywords: '',
      creator: 'dompdf.js',
      producer: 'dompdf.js',
      creationDate: 'D:20261208150000Z',
      modDate: 'D:20261208150000Z',
    },
    tagged: true,
    pdfA: 1,
    docLang: 'zh-CN',
    repeatTableFlags: 1,
    fixedElementMode: 0,
    pageRules: [
      {
        selectorKind: 0,
        name: '',
        sizePt: null,
        marginPt: [20, 20, 20, 20],
        marginBoxes: [
          {
            boxId: 2,
            content: 'Page {{page}}',
            color: [0, 0, 0, 1],
            bg: null,
            family: 'Helvetica',
            fontSizePx: 10,
            weight: 400,
            italic: 0,
            align: 1,
            valign: 1,
          },
        ],
      },
    ],
    perPageHF: [],
    perPageWatermark: [],
    fonts: [],
    nodes: [
      {
        id: 0, parent: -1, kind: 0, x: 0, y: 0, w: 400, h: 260, flags: 0,
        overflowHidden: false, renderMode: 0, divisionDisable: false, pageBreak: false,
        ext: { tableRole: 1, structRole: 13 },
      },
      {
        id: 1, parent: 0, kind: 0, x: 0, y: 0, w: 400, h: 20, flags: 0,
        overflowHidden: false, renderMode: 0, divisionDisable: false, pageBreak: false,
        ext: { tableRole: 2, structRole: 14 },
      },
      {
        id: 2, parent: 1, kind: 1, x: 0, y: 2, w: 100, h: 16, flags: 0,
        overflowHidden: false, renderMode: 0, divisionDisable: false, pageBreak: false,
        font: baseFont, text: 'THDR',
        lines: [{ x: 0, y: 2, w: 100, h: 16, start: 0, end: 4 }],
      },
      {
        id: 3, parent: 0, kind: 0, x: 0, y: 20, w: 400, h: 240, flags: 0,
        overflowHidden: false, renderMode: 0, divisionDisable: false, pageBreak: false,
        ext: { tableRole: 3, structRole: 15 },
      },
      {
        id: 4, parent: 3, kind: 0, x: 0, y: 20, w: 400, h: 100, flags: 0,
        overflowHidden: false, renderMode: 0, divisionDisable: true, pageBreak: false,
        ext: { tableRole: 5, structRole: 17 },
      },
      {
        id: 5, parent: 3, kind: 0, x: 0, y: 120, w: 400, h: 100, flags: 0,
        overflowHidden: false, renderMode: 0, divisionDisable: true, pageBreak: false,
        ext: { tableRole: 5, structRole: 17 },
      },
    ],
    formFields: [],
    images: [],
  }, []);

  const v17Pages = countPages(v17Snap);
  check('v17 paginated table spans 2 pages', v17Pages === 2, `(got ${v17Pages})`);
  const v17Pdf = Buffer.from(render(v17Snap)).toString('latin1');
  check('v17 PDF/A-2b header %PDF-1.7', v17Pdf.startsWith('%PDF-1.7\n'));
  check('v17 has /StructTreeRoot', v17Pdf.includes('/StructTreeRoot '));
  check('v17 has /MarkInfo << /Marked true >>', v17Pdf.includes('/MarkInfo << /Marked true >>'));
  check('v17 has /OutputIntents', v17Pdf.includes('/OutputIntents ['));
  check('v17 has XMP pdfaid:part 2', v17Pdf.includes('<pdfaid:part>2</pdfaid:part>'));
  check('v17 has trailer /ID', v17Pdf.includes('/ID [<'));
  // "THDR" = 54484452 in hex — should appear twice (page 0 + repeated on page 1)
  const thdrMatches = v17Pdf.match(/<54484452> Tj/g) ?? [];
  check('v17 repeating thead rendered on both pages', thdrMatches.length === 2, `(got ${thdrMatches.length})`);
}

console.log('');
if (failures === 0) {
  console.log('ALL PASS');
} else {
  console.error(`${failures} FAILURE(S)`);
  process.exit(1);
}
