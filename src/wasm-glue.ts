/**
 * Hand-written JS glue for the dependency-free WASM module (no wasm-bindgen).
 *
 * WASM 二进制已内联为 base64（见 wasm-base64.ts），运行时通过 base64 解码 +
 * WebAssembly.instantiate 加载，无需 fetch 外部 .wasm 文件。
 * 这样打包后的 JS 库是单文件，可直接通过 CDN/UMD 引入。
 */
import { base64ToBytes } from './base64';
import { WASM_BASE64, WASM_BYTE_LENGTH } from './wasm-base64';
import type { ExportProgress } from './snapshot';

export { base64ToBytes } from './base64';

export interface WasmExports {
  memory: WebAssembly.Memory;
  alloc(n: number): number;
  dealloc(ptr: number, n: number): void;
  render_pdf(ptr: number, len: number): number;
  render_pdf_encrypted(ptr: number, len: number, encPtr: number, encLen: number): number;
  render_pdf_len(): number;
  free_pdf(ptr: number, len: number): void;
  count_pages(ptr: number, len: number): number;
  inspect(ptr: number, len: number): number;
  inspect_len(): number;
  free_inspect(ptr: number, len: number): void;
}

let instance: WebAssembly.Instance | null = null;
let initPromise: Promise<WebAssembly.Instance> | null = null;
let loadedWasmUrl: string | undefined;
let activeProgressReporter: ((progress: ExportProgress) => void) | null = null;

function exports(): WasmExports {
  if (!instance) throw new Error('wasm not initialized');
  return instance.exports as unknown as WasmExports;
}

function makeImportObject(): WebAssembly.Imports {
  return {
    env: {
      report_progress(currentPage: number, totalPages: number): void {
        if (!activeProgressReporter) return;
        activeProgressReporter({
          stage: 'rendering',
          currentPage: Math.max(1, Math.trunc(currentPage)),
          totalPages: Math.max(1, Math.trunc(totalPages)),
        });
      },
    },
  };
}

/**
 * Initialize the WASM engine.
 * - When `wasmUrl` is provided, uses `fetch()` + `WebAssembly.instantiateStreaming()`
 *   (falling back to `arrayBuffer()` when the server omits `application/wasm`),
 *   skipping inline base64 decoding.
 * - Otherwise compiles from the inlined `WASM_BASE64` payload (zero-config default).
 */
export function initWasm(wasmUrl?: string): Promise<WebAssembly.Instance> {
  if (instance && (!wasmUrl || wasmUrl === loadedWasmUrl)) {
    return Promise.resolve(instance);
  }
  if (!initPromise || (wasmUrl && wasmUrl !== loadedWasmUrl)) {
    loadedWasmUrl = wasmUrl;
    initPromise = (async () => {
      const importObj = makeImportObject();
      if (wasmUrl && typeof fetch === 'function') {
        const resp = await fetch(wasmUrl);
        if (!resp.ok) {
          throw new Error(`Failed to fetch WASM from ${wasmUrl}: HTTP ${resp.status}`);
        }
        if (typeof WebAssembly.instantiateStreaming === 'function') {
          try {
            const res = await WebAssembly.instantiateStreaming(resp.clone(), importObj);
            instance = res.instance;
            return instance;
          } catch {
            // Fall through to arrayBuffer() when MIME type is not application/wasm.
          }
        }
        const buf = await resp.arrayBuffer();
        const module = await WebAssembly.compile(buf);
        instance = await WebAssembly.instantiate(module, importObj);
        return instance;
      }

      const bytes = base64ToBytes(WASM_BASE64, WASM_BYTE_LENGTH);
      const module = await WebAssembly.compile(bytes as unknown as BufferSource);
      instance = await WebAssembly.instantiate(module, importObj);
      return instance;
    })();
  }
  return initPromise;
}

function copyIn(wasm: WasmExports, data: Uint8Array): number {
  const ptr = wasm.alloc(data.length);
  new Uint8Array(wasm.memory.buffer, ptr, data.length).set(data);
  return ptr;
}

export async function renderPdf(
  snapshot: Uint8Array,
  encryption?: Uint8Array,
  onProgress?: (progress: ExportProgress) => void,
  wasmUrl?: string,
): Promise<Uint8Array> {
  await initWasm(wasmUrl);
  const wasm = exports();
  const inPtr = copyIn(wasm, snapshot);
  const encPtr = encryption ? copyIn(wasm, encryption) : 0;
  const encLen = encryption?.length ?? 0;
  activeProgressReporter = onProgress ?? null;
  try {
    const outPtr = encryption
      ? wasm.render_pdf_encrypted(inPtr, snapshot.length, encPtr, encLen)
      : wasm.render_pdf(inPtr, snapshot.length);
    const outLen = wasm.render_pdf_len();
    if (outPtr === 0 || outLen === 0) {
      if (outPtr !== 0) wasm.free_pdf(outPtr, outLen);
      throw new Error('render_pdf failed: invalid snapshot or internal error');
    }
    // Copy out before freeing (memory may have grown during render; read fresh buffer).
    const out = new Uint8Array(outLen);
    out.set(new Uint8Array(wasm.memory.buffer, outPtr, outLen));
    wasm.free_pdf(outPtr, outLen);
    return out;
  } finally {
    activeProgressReporter = null;
    wasm.dealloc(inPtr, snapshot.length);
    if (encPtr !== 0) wasm.dealloc(encPtr, encLen);
  }
}

export async function inspectSnapshot(snapshot: Uint8Array, wasmUrl?: string): Promise<string> {
  await initWasm(wasmUrl);
  const wasm = exports();
  const inPtr = copyIn(wasm, snapshot);
  try {
    const ptr = wasm.inspect(inPtr, snapshot.length);
    const len = wasm.inspect_len();
    try {
      const bytes = new Uint8Array(wasm.memory.buffer, ptr, len);
      return new TextDecoder().decode(bytes);
    } finally {
      wasm.free_inspect(ptr, len);
    }
  } finally {
    wasm.dealloc(inPtr, snapshot.length);
  }
}

/** Count pages for a snapshot (function-form pageConfig needs totalPages). */
export async function countPages(snapshot: Uint8Array, wasmUrl?: string): Promise<number> {
  await initWasm(wasmUrl);
  const wasm = exports();
  const inPtr = copyIn(wasm, snapshot);
  const total = wasm.count_pages(inPtr, snapshot.length);
  wasm.dealloc(inPtr, snapshot.length);
  return total;
}
