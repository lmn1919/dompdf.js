/** base64 string -> Uint8Array (length inferred from decoded content, or capped by `len`). */
export function base64ToBytes(b64: string, len?: number): Uint8Array {
  if (typeof atob === 'function') {
    const bin = atob(b64);
    const n = len ?? bin.length;
    const out = new Uint8Array(n);
    for (let i = 0; i < n; i++) out[i] = bin.charCodeAt(i) & 0xff;
    return out;
  }
  const g = globalThis as unknown as { Buffer?: { from(s: string, enc: string): Uint8Array } };
  const bytes = g.Buffer!.from(b64, 'base64');
  return len !== undefined ? bytes.subarray(0, len) : bytes;
}
