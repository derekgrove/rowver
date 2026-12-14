// Pure-JS RowVer Format 15 (.rvr) Reader for Browsers.
// Reads real .rvr files via HTTP 206 byte-range requests (or falls back cleanly to a
// cached full buffer), verifies opening & closing PNG-style magic, parses the trailing
// UTF-8 JSON header, and lazily decompresses byte-lane Zstandard chunks on demand.

import { decompress as zstdDecompress } from '../vendor/fzstd.mjs';

const MAGIC = new Uint8Array([0x89, 0x52, 0x56, 0x52, 0x0d, 0x0a, 0x1a, 0x0a]);

const KIND_INFO = {
  b1: { width: 1, ctor: Uint8Array },
  i1: { width: 1, ctor: Int8Array },
  u1: { width: 1, ctor: Uint8Array },
  i2: { width: 2, ctor: Int16Array },
  u2: { width: 2, ctor: Uint16Array },
  i4: { width: 4, ctor: Int32Array },
  u4: { width: 4, ctor: Uint32Array },
  f4: { width: 4, ctor: Float32Array },
  i8: { width: 8, ctor: BigInt64Array },
  u8: { width: 8, ctor: BigUint64Array },
  f8: { width: 8, ctor: Float64Array },
};

function checkMagic(bytes, offset = 0) {
  if (bytes.byteLength < offset + 8) return false;
  for (let i = 0; i < 8; i++) {
    if (bytes[offset + i] !== MAGIC[i]) return false;
  }
  return true;
}

function unshuffleInto(lanes, width, count, outBytes, outOffset) {
  if (width === 1) {
    outBytes.set(lanes[0].subarray(0, count), outOffset);
    return;
  }
  if (width === 4) {
    const l0 = lanes[0];
    const l1 = lanes[1];
    const l2 = lanes[2];
    const l3 = lanes[3];
    let p = outOffset;
    for (let i = 0; i < count; i++) {
      outBytes[p] = l0[i];
      outBytes[p + 1] = l1[i];
      outBytes[p + 2] = l2[i];
      outBytes[p + 3] = l3[i];
      p += 4;
    }
    return;
  }
  if (width === 8) {
    const l0 = lanes[0], l1 = lanes[1], l2 = lanes[2], l3 = lanes[3];
    const l4 = lanes[4], l5 = lanes[5], l6 = lanes[6], l7 = lanes[7];
    let p = outOffset;
    for (let i = 0; i < count; i++) {
      outBytes[p] = l0[i];
      outBytes[p + 1] = l1[i];
      outBytes[p + 2] = l2[i];
      outBytes[p + 3] = l3[i];
      outBytes[p + 4] = l4[i];
      outBytes[p + 5] = l5[i];
      outBytes[p + 6] = l6[i];
      outBytes[p + 7] = l7[i];
      p += 8;
    }
    return;
  }
  let p = outOffset;
  for (let i = 0; i < count; i++) {
    for (let b = 0; b < width; b++) {
      outBytes[p++] = lanes[b][i];
    }
  }
}

export class RvrFile {
  constructor(url, fileSize, header, headerLen, openMs, fullBuffer = null) {
    this.url = url;
    this.fileSize = fileSize;
    this.header = header;
    this.headerLen = headerLen;
    this.openMs = openMs;
    this._fullBuffer = fullBuffer;
    this._cache = new Map();
    this._inflight = new Map();

    this.wireBytes = fullBuffer ? fileSize : 20 + headerLen;
    this.rangeRequests = fullBuffer ? 1 : 3;
    this.usedRanges = !fullBuffer;

    // Precompute sample-aligned chunk row sizes (FORMAT.md §7)
    const R = header.data.chunk_rows;
    this.chunkRowCounts = [];
    for (const s of header.data.samples) {
      let rem = s.rows;
      while (rem > 0) {
        const take = Math.min(R, rem);
        this.chunkRowCounts.push(take);
        rem -= take;
      }
    }
    this.totalRows = header.data.rows;
  }

  static async open(url) {
    const t0 = performance.now();

    // Step 1: Read first 8 bytes via Range to discover total file size & verify opening magic
    const headRes = await fetch(url, { headers: { Range: 'bytes=0-7' } });
    if (!headRes.ok) throw new Error(`HTTP ${headRes.status} opening ${url}`);

    if (headRes.status === 200) {
      // Server ignored Range header; parse directly from the full ArrayBuffer
      const full = new Uint8Array(await headRes.arrayBuffer());
      if (full.byteLength < 20 || !checkMagic(full, 0) || !checkMagic(full, full.byteLength - 8)) {
        throw new Error('Not a valid .rvr file (magic mismatch)');
      }
      const dv = new DataView(full.buffer, full.byteOffset, full.byteLength);
      const headerLen = dv.getUint32(full.byteLength - 12, true);
      const hdrStart = full.byteLength - 12 - headerLen;
      const header = JSON.parse(new TextDecoder().decode(full.subarray(hdrStart, hdrStart + headerLen)));
      if (header.rowver !== 15) throw new Error(`Unsupported .rvr version ${header.rowver}`);
      return new RvrFile(url, full.byteLength, header, headerLen, performance.now() - t0, full);
    }

    const cr = headRes.headers.get('Content-Range') || '';
    const m = cr.match(/\/(\d+)$/);
    if (!m) throw new Error('Server did not report total size in Content-Range');
    const fileSize = Number(m[1]);
    const headBytes = new Uint8Array(await headRes.arrayBuffer());
    if (!checkMagic(headBytes, 0)) throw new Error('Invalid opening .rvr magic');

    // Step 2: Read last 12 bytes (u32 LE header length + closing magic)
    const tailRes = await fetch(url, { headers: { Range: `bytes=${fileSize - 12}-${fileSize - 1}` } });
    if (!tailRes.ok) throw new Error(`HTTP ${tailRes.status} reading .rvr tail`);
    const tailBytes = new Uint8Array(await tailRes.arrayBuffer());
    if (!checkMagic(tailBytes, 4)) throw new Error('Truncated .rvr file (closing magic mismatch)');
    const headerLen = new DataView(tailBytes.buffer, tailBytes.byteOffset, 4).getUint32(0, true);

    // Step 3: Read uncompressed UTF-8 JSON header at S - 12 - L
    const hdrStart = fileSize - 12 - headerLen;
    const hdrRes = await fetch(url, { headers: { Range: `bytes=${hdrStart}-${hdrStart + headerLen - 1}` } });
    if (!hdrRes.ok) throw new Error(`HTTP ${hdrRes.status} reading .rvr JSON header`);
    const header = JSON.parse(await hdrRes.text());
    if (header.rowver !== 15) throw new Error(`Unsupported .rvr version ${header.rowver}`);

    return new RvrFile(url, fileSize, header, headerLen, performance.now() - t0, null);
  }

  async _fetchSlice(byteStart, byteLen, onProgress = null) {
    if (this._fullBuffer) {
      if (onProgress) onProgress(byteLen, byteLen);
      return this._fullBuffer.subarray(byteStart, byteStart + byteLen);
    }
    const res = await fetch(this.url, {
      headers: { Range: `bytes=${byteStart}-${byteStart + byteLen - 1}` },
    });
    if (!res.ok) throw new Error(`HTTP ${res.status} fetching range ${byteStart}..${byteStart + byteLen - 1}`);
    this.rangeRequests += 1;
    this.wireBytes += byteLen;

    if (onProgress && res.body && typeof res.body.getReader === 'function') {
      const reader = res.body.getReader();
      const out = new Uint8Array(byteLen);
      let received = 0;
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        if (received + value.byteLength <= byteLen) {
          out.set(value, received);
        }
        received += value.byteLength;
        onProgress(Math.min(received, byteLen), byteLen);
      }
      return received === byteLen ? out : out.subarray(0, received);
    }

    const bytes = new Uint8Array(await res.arrayBuffer());
    if (onProgress) onProgress(bytes.byteLength, byteLen);
    return bytes;
  }

  columnRecord(name) {
    if (name === 'sample') return { name: 'sample', kind: 'i4', ...this.header.data.sample };
    if (name === 'entry') return { name: 'entry', kind: 'i8', ...this.header.data.entry };
    return this.header.data.cols.find((c) => c.name === name) || null;
  }

  isLoaded(name) {
    return this._cache.has(name);
  }

  loadedColumns() {
    return Array.from(this._cache.keys());
  }

  async column(name, { onProgress = null, onChunk = null } = {}) {
    if (this._cache.has(name)) {
      return { array: this._cache.get(name), fromCache: true, decodeMs: 0, bytes: 0 };
    }
    if (this._inflight.has(name)) {
      return this._inflight.get(name);
    }

    const promise = (async () => {
      const rec = this.columnRecord(name);
      if (!rec) throw new Error(`Column "${name}" not found in .rvr header`);
      if (rec.kind === 'jagged') throw new Error(`Jagged column "${name}" requires jagged reader`);
      const info = KIND_INFO[rec.kind];
      if (!info) throw new Error(`Unsupported column kind "${rec.kind}"`);

      const tFetch = performance.now();
      const raw = await this._fetchSlice(8 + rec.at, rec.size, onProgress);
      const fetchMs = performance.now() - tFetch;

      const tDec = performance.now();
      const width = info.width;
      const chunks = this.chunkRowCounts.length;
      const entryStride = 8 * width + 32;
      const tableSize = chunks * entryStride;
      const tableOffset = raw.byteLength - tableSize;
      const dv = new DataView(raw.buffer, raw.byteOffset + tableOffset, tableSize);

      const outBuf = new ArrayBuffer(this.totalRows * width);
      const outBytes = new Uint8Array(outBuf);

      let framePos = 0;
      let rowOffset = 0;
      const lanes = new Array(width);

      for (let c = 0; c < chunks; c++) {
        const count = this.chunkRowCounts[c];
        const rowEntryBase = c * entryStride;
        for (let l = 0; l < width; l++) {
          const laneSize = Number(dv.getBigUint64(rowEntryBase + l * 8, true));
          const frame = raw.subarray(framePos, framePos + laneSize);
          framePos += laneSize;
          lanes[l] = zstdDecompress(frame);
        }
        unshuffleInto(lanes, width, count, outBytes, rowOffset * width);
        rowOffset += count;
        if (onChunk) onChunk(c + 1, chunks);
      }

      const typed = new info.ctor(outBuf);
      const decodeMs = performance.now() - tDec;
      this._cache.set(name, typed);
      return { array: typed, fromCache: false, fetchMs, decodeMs, bytes: rec.size };
    })();

    this._inflight.set(name, promise);
    try {
      return await promise;
    } finally {
      this._inflight.delete(name);
    }
  }

  // Read only Chunk 0 of a column (e.g. first 65,536 rows of `entry`) without downloading the rest!
  async columnFirstChunk(name) {
    if (this._cache.has(name)) {
      return this._cache.get(name);
    }
    const rec = this.columnRecord(name);
    if (!rec || rec.kind === 'jagged') throw new Error(`Cannot read chunk 0 of ${name}`);
    const info = KIND_INFO[rec.kind];
    const width = info.width;
    const chunks = this.chunkRowCounts.length;
    const entryStride = 8 * width + 32;
    const tableSize = chunks * entryStride;

    // Fetch just chunk 0's table entry (8*w bytes)
    const tblSlice = await this._fetchSlice(8 + rec.at + rec.size - tableSize, width * 8);
    const dv = new DataView(tblSlice.buffer, tblSlice.byteOffset, width * 8);
    const laneSizes = [];
    let totalFrameBytes = 0;
    for (let l = 0; l < width; l++) {
      const sz = Number(dv.getBigUint64(l * 8, true));
      laneSizes.push(sz);
      totalFrameBytes += sz;
    }

    const chunkFrames = await this._fetchSlice(8 + rec.at, totalFrameBytes);
    const count = this.chunkRowCounts[0];
    const outBuf = new ArrayBuffer(count * width);
    const outBytes = new Uint8Array(outBuf);
    const lanes = new Array(width);
    let pos = 0;
    for (let l = 0; l < width; l++) {
      lanes[l] = zstdDecompress(chunkFrames.subarray(pos, pos + laneSizes[l]));
      pos += laneSizes[l];
    }
    unshuffleInto(lanes, width, count, outBytes, 0);
    return new info.ctor(outBuf);
  }

  // Build exact real byte map from the parsed .rvr header
  byteMap() {
    const d = this.header.data;
    const blocks = [
      {
        name: 'magic',
        kind: '8 B',
        at: 0,
        size: 8,
        sha256: null,
        loaded: true,
        note: 'Opening 8-byte signature (89 52 56 52 0D 0A 1A 0A). Verified on open.',
      },
      {
        name: 'sample',
        kind: 'i4',
        at: 8 + d.sample.at,
        size: d.sample.size,
        sha256: d.sample.sha256.slice(0, 12),
        loaded: this.isLoaded('sample'),
        note: `Contiguous sample index per row (${this.totalRows.toLocaleString()} rows compress to ${d.sample.size.toLocaleString()} B).`,
      },
      {
        name: 'entry',
        kind: 'i8',
        at: 8 + d.entry.at,
        size: d.entry.size,
        sha256: d.entry.sha256.slice(0, 12),
        loaded: this.isLoaded('entry'),
        note: 'Original TTree entry number in Run2012BC_DoubleMuParked_Muons.root.',
      },
    ];

    for (const c of d.cols) {
      if (c.kind === 'jagged') continue;
      blocks.push({
        name: c.name,
        kind: c.kind,
        at: 8 + c.at,
        size: c.size,
        sha256: c.sha256.slice(0, 12),
        lim: c.lim,
        loaded: this.isLoaded(c.name),
        note:
          c.name === 'opposite_sign'
            ? `Boolean mask (b1): separates opposite-sign μ⁺μ⁻ from same-sign μ±μ± (${c.size.toLocaleString()} B zstd).`
            : `Byte-shuffled Zstd ${c.kind} column (${c.size.toLocaleString()} B; ${this.chunkRowCounts.length} chunks).`,
      });
    }

    const hdrStart = this.fileSize - 12 - this.headerLen;
    blocks.push({
      name: 'JSON header',
      kind: 'UTF-8',
      at: hdrStart,
      size: this.headerLen,
      sha256: d.sha256.slice(0, 12),
      loaded: true,
      note: 'Uncompressed tail JSON carrying offsets, checksums, recipe.toml, samples.toml, and samples.lock.',
    });
    blocks.push({
      name: 'len + magic',
      kind: '12 B',
      at: this.fileSize - 12,
      size: 12,
      sha256: null,
      loaded: true,
      note: 'u32 LE header length + closing 8-byte magic read in a single 12-byte tail fetch.',
    });
    return blocks;
  }
}
