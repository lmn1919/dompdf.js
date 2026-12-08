/**
 * dompdf — pure-frontend DOM-to-PDF.
 *
 * Pipeline: collectSnapshot (main thread, DOM) -> Worker -> WASM render_pdf -> PDF bytes.
 *
 * Public API mirrors dompdf.js: default export `dompdf(root, options) -> Promise<Blob>`,
 * plus named `exportPDF/renderToBytes/downloadPDF/inspect` for ergonomics.
 */
import {
  collectSnapshot,
  collectSnapshotData,
  encodeSnapshot,
  pageConfigNeedsPerPageResolution,
  watermarkNeedsPerPageResolution,
  resolveRegion,
  resolvePerPageHF,
  resolvePerPageHFText,
  resolvePerPageWatermark,
  resolvePerPageWatermarkText,
  resolveStaticPageConfigHF,
  resolveStaticWatermarkPages,
  computePageBreaks,
  type ExportProgress,
  type ExportProgressStage,
  type ExportOptions,
  type PageConfigOptions,
  type ResolvedPageHF,
  type ResolvedPageWatermark,
} from './snapshot';
// `?worker&inline` is resolved by the rollup inlineWorker plugin — the worker
// module is bundled separately and wrapped in a Blob URL, no extra chunk file.
import Dom2pdfWorker from './worker?worker&inline';

export type {
  ExportOptions,
  ExportProgress,
  ExportProgressStage,
  FixedElementMode,
  FormInclude,
  FormMode,
  FormOptions,
  PaginationRulesOptions,
  PdfALevel,
  PdfMetadataOptions,
  RepeatTableHeadersOptions,
} from './snapshot';
export {
  collectSnapshot,
  collectSnapshotData,
  encodeSnapshot,
  computePageBreaks,
  pageConfigNeedsPerPageResolution,
  watermarkNeedsPerPageResolution,
  resolvePerPageHF,
  resolveStaticPageConfigHF,
  resolvePerPageWatermark,
  resolveStaticWatermarkPages,
} from './snapshot';
export type {
  FontConfig,
    HFCoordinatePosition,
  PageConfig,
  PageConfigOptions,
  PageRegionConfig,
    PageRegionSlot,
  WatermarkConfig,
  WatermarkOptions,
} from './snapshot';

type DompdfApi = ((
  root: HTMLElement,
  options?: ExportOptions,
) => Promise<Blob>) & {
  default: typeof exportPDF;
  exportPDF: typeof exportPDF;
  renderToBytes: typeof renderToBytes;
  downloadPDF: typeof downloadPDF;
  inspect: typeof inspect;
  collectSnapshot: typeof collectSnapshot;
  collectSnapshotData: typeof collectSnapshotData;
  encodeSnapshot: typeof encodeSnapshot;
  computePageBreaks: typeof computePageBreaks;
};

let worker: Worker | null = null;
let seq = 0;
const pending = new Map<number, PendingRequest>();

interface WorkerResultResponse {
  type: 'result';
  id: number;
  ok: boolean;
  result?: Uint8Array | string | number;
  error?: string;
}

interface WorkerProgressResponse {
  type: 'progress';
  id: number;
  progress: ExportProgress;
}

type WorkerMessage = WorkerResultResponse | WorkerProgressResponse;

interface PendingRequest {
  resolve: (res: WorkerResultResponse) => void;
  reject: (err: Error) => void;
  onProgress?: (progress: ExportProgress) => void;
}

interface BuildSnapshotResult {
  snapshot: Uint8Array;
  totalPages: number;
}

function emitProgress(
  onProgress: ExportOptions['onProgress'] | undefined,
  progress: ExportProgress,
): void {
  onProgress?.(progress);
}

function getWorker(): Worker {
  if (!worker) {
    worker = new Dom2pdfWorker();
    worker.onmessage = (e: MessageEvent<WorkerMessage>) => {
      const msg = e.data;
      const request = pending.get(msg.id);
      if (!request) return;
      if (msg.type === 'progress') {
        request.onProgress?.(msg.progress);
        return;
      }
      pending.delete(msg.id);
      request.resolve(msg);
    };
    worker.onerror = (e) => {
      console.error('dompdf worker error', e);
      // Reject all in-flight requests so their Promises and closures (snapshot
      // buffers, onProgress) can be released instead of hanging forever.
      const err = new Error('dompdf worker crashed');
      for (const req of pending.values()) req.reject(err);
      pending.clear();
      worker = null;
    };
  }
  return worker;
}

function callWorker(
  snapshot: Uint8Array,
  op: 'render' | 'inspect' | 'countPages',
  options?: {
    onProgress?: (progress: ExportProgress) => void;
    wasmUrl?: string;
  },
): Promise<WorkerResultResponse> {
  const id = ++seq;
  return new Promise<WorkerResultResponse>((resolve, reject) => {
    pending.set(id, { resolve, reject, onProgress: options?.onProgress });
    // Transfer the snapshot buffer (we don't need it on the main thread after).
    const transfer = snapshot.buffer.byteLength > 0 ? [snapshot.buffer] : [];
    getWorker().postMessage({ id, op, snapshot, wasmUrl: options?.wasmUrl }, transfer);
  });
}

/**
 * Build the final snapshot bytes, handling function-form pageConfig via a
 * two-phase count_pages -> resolve -> encode flow.
 */
async function buildSnapshot(
  root: HTMLElement,
  options: ExportOptions,
): Promise<BuildSnapshotResult> {
  emitProgress(options.onProgress, { stage: 'collecting' });
  const data = await collectSnapshotData(root, options);
  const pagination = options.pagination ?? false;
  const needsPerPageHF = pageConfigNeedsPerPageResolution(options.pageConfig);
  const needsPerPageWatermark = watermarkNeedsPerPageResolution(options.watermark);
  const needsTotalPages = pagination && (
    needsPerPageHF
    || needsPerPageWatermark
  );

  let totalPages = 1;
  if (needsTotalPages) {
    emitProgress(options.onProgress, { stage: 'countingPages' });
    // Phase 1: count pages with the sampled band heights.
    const prelim = encodeSnapshot(data, [], []);
    const countRes = await callWorker(prelim, 'countPages', { wasmUrl: options.wasmUrl });
    if (!countRes.ok || typeof countRes.result !== 'number' || countRes.result < 1) {
      throw new Error(countRes.error || 'count_pages failed');
    }
    totalPages = countRes.result as number;
    emitProgress(options.onProgress, { stage: 'countingPages', totalPages });
  }

  if (!needsPerPageHF && !needsPerPageWatermark) {
    return {
      snapshot: encodeSnapshot(data, []),
      totalPages: pagination ? totalPages : 1,
    };
  }

  // Phase 2: resolve per-page HF / watermark text (JS resolves placeholders).
  let perPageHF: ResolvedPageHF[] = [];
  if (needsPerPageHF) {
    if (typeof options.pageConfig === 'function') {
      perPageHF = resolvePerPageHF(options.pageConfig as (p: number, t: number) => PageConfigOptions | null, totalPages);
    } else if (options.pageConfig) {
      perPageHF = resolveStaticPageConfigHF(options.pageConfig, totalPages);
    }
    perPageHF = resolvePerPageHFText(perPageHF, totalPages);
  }

  let perPageWatermark: (import('./snapshot').ResolvedWatermark | null)[] = [];
  if (needsPerPageWatermark) {
    let resolved: ResolvedPageWatermark[] = [];
    const watermarkImageCache = new Map<string, { imageId: number; width: number; height: number }>();
    if (typeof options.watermark === 'function') {
      resolved = await resolvePerPageWatermark(options.watermark, totalPages, data.images, watermarkImageCache);
    } else if (options.watermark) {
      resolved = await resolveStaticWatermarkPages(options.watermark, totalPages, data.images, watermarkImageCache);
    }
    perPageWatermark = resolvePerPageWatermarkText(resolved, totalPages);
  }

  return {
    snapshot: encodeSnapshot(data, perPageHF, perPageWatermark),
    totalPages: pagination ? totalPages : 1,
  };
}

/** Collect a snapshot and render it to PDF bytes (off main thread). */
export async function renderToBytes(
  root: HTMLElement,
  options?: ExportOptions,
): Promise<Uint8Array> {
  const resolvedOptions = options ?? {};
  const renderStartedAt = performance.now();
  const buildStartedAt = performance.now();
  const { snapshot, totalPages } = await buildSnapshot(root, resolvedOptions);
  const buildMs = performance.now() - buildStartedAt;
  emitProgress(resolvedOptions.onProgress, {
    stage: 'rendering',
    totalPages,
  });
  const workerStartedAt = performance.now();
  const res = await callWorker(snapshot, 'render', {
    onProgress: (progress) => emitProgress(resolvedOptions.onProgress, {
      ...progress,
      totalPages: progress.totalPages ?? totalPages,
    }),
    wasmUrl: resolvedOptions.wasmUrl,
  });
  const workerMs = performance.now() - workerStartedAt;
  if (!res.ok || !res.result || typeof res.result === 'string') {
    throw new Error(res.error || 'render failed');
  }
  emitProgress(resolvedOptions.onProgress, {
    stage: 'done',
    totalPages,
    currentPage: totalPages,
  });
  return res.result as Uint8Array;
}

/** Render and return a Blob ready for download / preview. */
export async function exportPDF(
  root: HTMLElement,
  options?: ExportOptions,
): Promise<Blob> {
  const bytes = await renderToBytes(root, options);
  // renderPdf returns an independent, exact-length buffer that the worker transfers.
  return new Blob([bytes.buffer as ArrayBuffer], { type: 'application/pdf' });
}

/** Trigger a browser download of the exported PDF. */
export async function downloadPDF(
  root: HTMLElement,
  options?: ExportOptions,
  filename = 'export.pdf',
): Promise<void> {
  const blob = await exportPDF(root, options);
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 2000);
}

/** Debug: return a WASM-side summary string (node/image/font/page counts). */
export async function inspect(
  root: HTMLElement,
  options?: ExportOptions,
): Promise<string> {
  const { snapshot } = await buildSnapshot(root, options ?? {});
  const res = await callWorker(snapshot, 'inspect', { wasmUrl: options?.wasmUrl });
  if (!res.ok || typeof res.result !== 'string') throw new Error(res.error || 'inspect failed');
  return res.result as string;
}

/**
 * Default export - dompdf.js-compatible entry point.
 *
 *   dompdf(root, options) -> Promise<Blob>
 *
 * Legacy clone/html2canvas/jsPDF options are accepted for upgrade compatibility
 * and normalized inside `snapshot.ts`. Unsupported behaviors emit warnings
 * instead of failing hard. `onJspdfReady` / `onJspdfFinish` are still no-ops
 * because this engine has no jsPDF instance. `compress` enables real DEFLATE
 * compression of PDF streams (content streams, fonts, raw-RGB images).
 */
const dompdfFn = (root: HTMLElement, options?: ExportOptions) => exportPDF(root, options);

const dompdf: DompdfApi = Object.assign(dompdfFn, {
  default: exportPDF,
  exportPDF,
  renderToBytes,
  downloadPDF,
  inspect,
  collectSnapshot,
  collectSnapshotData,
  encodeSnapshot,
  computePageBreaks,
});

// Browser-friendly global for direct <script> usage.
if (typeof globalThis !== 'undefined') {
  (
    globalThis as typeof globalThis & {
      dompdf?: DompdfApi;
    }
  ).dompdf = dompdf;
}

export default dompdf;
