// Live in-browser .rvr analysis demo running directly on a real RowVer 15 file
// (./assets/dimuon.rvr: 1,006,998 real CMS 2012 dimuon events in 10.38 MB, pressed from 2.2 GB ROOT).
// Hidden until expanded (0 bytes fetched on page load). Once opened, columns stay cached in
// browser RAM and every chip/slider updates the canvas in place with zero flicker.

import { RvrFile } from './rvr-reader.js';

function escapeHtml(str) {
  return String(str)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');
}

function formatBytes(b) {
  if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(2)} MB`;
  if (b >= 1024) return `${(b / 1024).toFixed(1)} kB`;
  return `${b} B`;
}

function wait(ms) {
  return new Promise((resolve) => window.setTimeout(resolve, ms));
}

const RESONANCES = [
  { label: 'η', mass: 0.548, dx: -2, dy: -5 },
  { label: 'ρ/ω', mass: 0.782, dx: -8, dy: -7 },
  { label: 'φ', mass: 1.019, dx: 7, dy: -5 },
  { label: 'J/ψ', mass: 3.097, dx: -3, dy: -6 },
  { label: "ψ'", mass: 3.686, dx: 6, dy: -6, zoomOnly: true },
  { label: 'Υ', mass: 9.46, dx: 0, dy: -6 },
  { label: 'Z', mass: 91.19, dx: 0, dy: -6 },
];

const VIEWS = [
  {
    id: 'mass-log',
    label: 'mass (log)',
    xLabel: 'Dimuon invariant mass [GeV] (log scale)',
    col: 'mass',
    isLogX: true,
    isLogY: true,
    min: 0.25,
    max: 300,
    isDerived: false,
  },
  {
    id: 'z-peak',
    label: 'Z peak',
    xLabel: 'Dimuon mass [GeV] · Z → μμ resonance',
    col: 'mass',
    isLogX: false,
    isLogY: false,
    min: 60,
    max: 120,
    isDerived: false,
  },
  {
    id: 'jpsi',
    label: "J/ψ & ψ'",
    xLabel: 'Dimuon mass [GeV] · J/ψ (3.10) & ψ(2S) (3.69)',
    col: 'mass',
    isLogX: false,
    isLogY: false,
    min: 2.5,
    max: 4.2,
    isDerived: false,
  },
  {
    id: 'lead-pt',
    label: 'lead_pt',
    xLabel: 'Leading muon pT [GeV]',
    col: 'lead_pt',
    isLogX: false,
    isLogY: true,
    min: 0,
    max: 110,
    isDerived: false,
  },
  {
    id: 'max-eta',
    label: 'max |η|',
    xLabel: 'Max muon |η| (Barrel < 1.2 · Endcap ≥ 1.2)',
    col: 'max_abs_eta',
    isLogX: false,
    isLogY: false,
    min: 0,
    max: 2.5,
    isDerived: false,
  },
  {
    id: 'log-mass',
    label: 'log_mass*',
    xLabel: 'log(mass) · [derived] column (0 B in file)',
    col: 'mass',
    isLogX: false,
    isLogY: true,
    min: -1.4,
    max: 5.7,
    isDerived: true,
  },
];

export function mountRvrDemo(rootEl) {
  if (!rootEl) return;

  const RVR_URL = './assets/dimuon.rvr';
  const reducedMotion = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;

  rootEl.innerHTML = `
    <div class="plate-topbar">
      <div class="plate-title-group">
        <span class="plate-filename">dimuon.rvr</span>
        <span class="plate-filemeta" data-role="filemeta">10.38 MB · 1,006,998 rows (events)</span>
        <a class="plate-dl" href="${RVR_URL}" download="dimuon.rvr" title="Download this real RowVer 15 file to verify locally with rvr validate or rowver.open()">↓ .rvr</a>
      </div>
      <div class="plate-tabs" role="tablist" aria-label=".rvr live demo views">
        <button type="button" class="plate-tab is-active" data-demo-tab="plot">Plot</button>
        <button type="button" class="plate-tab" data-demo-tab="columns">Columns</button>
        <button type="button" class="plate-tab" data-demo-tab="map">File Map</button>
      </div>
    </div>

    <div class="plate-body" data-role="body"></div>

    <div class="plate-telemetry" data-role="telemetry" style="display:none;"></div>
  `;

  const bodyEl = rootEl.querySelector('[data-role="body"]');
  const telemetryEl = rootEl.querySelector('[data-role="telemetry"]');
  const filemetaEl = rootEl.querySelector('[data-role="filemeta"]');

  function setTelemetry(text) {
    if (!telemetryEl) return;
    if (!text) {
      telemetryEl.style.display = 'none';
      telemetryEl.textContent = '';
    } else {
      telemetryEl.style.display = '';
      telemetryEl.textContent = text;
    }
  }

  let rvr = null;
  let isLoading = false;
  let activeTab = 'plot';
  let activeViewId = 'mass-log';
  let keepOS = true;
  let keepSS = true;
  let logYOverride = null; // null = view default, or explicit boolean
  let etaMax = 2.5; // continuous max |η| upper bound
  let ptCut = 0; // continuous lead_pt lower bound
  let nBins = 110;
  let hoverBin = -1;
  let activeBlockIdx = 3;
  let selectedCol = 'mass';
  let lastDecodeNote = '';
  const chunk0Cache = new Map();
  let plotResizeHandler = null;

  // ── Minimal Pure-Visual .rvr Loading Animation ────────────────────────────
  async function startOpenSequence(targetTab = 'plot') {
    if (isLoading || rvr) return;
    isLoading = true;
    activeTab = targetTab;

    bodyEl.innerHTML = `
      <div class="demo-anim-loader" aria-live="polite">
        <div class="rvr-anim-glyph" aria-hidden="true">
          <div class="rvr-anim-file">
            <div class="rvr-anim-rows">
              <span class="ag-bar" style="--w:42%;--d:0ms"></span>
              <span class="ag-bar ag-brass" style="--w:68%;--d:60ms"></span>
              <span class="ag-bar" style="--w:84%;--d:120ms"></span>
              <span class="ag-bar ag-brass" style="--w:56%;--d:180ms"></span>
              <span class="ag-bar" style="--w:94%;--d:240ms"></span>
            </div>
            <div class="rvr-anim-split"></div>
            <div class="rvr-anim-tail">
              <span class="ag-json"></span>
              <span class="ag-json ag-json-short"></span>
            </div>
          </div>
          <div class="rvr-anim-chunks is-streaming" data-role="anim-chunks">
            ${Array.from({ length: 16 }, (_, i) => `<span class="ag-chunk" style="--i:${i}" data-chunk="${i + 1}"></span>`).join('')}
          </div>
          <div class="rvr-anim-track">
            <div class="rvr-anim-fill" data-role="anim-fill" style="width:8%"></div>
          </div>
        </div>
        <div class="rvr-anim-caption" data-role="anim-cap">Opening <code>dimuon.rvr</code>…</div>
      </div>
    `;
    setTelemetry('');

    const fillEl = bodyEl.querySelector('[data-role="anim-fill"]');
    const chunksEl = bodyEl.querySelector('[data-role="anim-chunks"]');
    const capEl = bodyEl.querySelector('[data-role="anim-cap"]');
    const lightChunks = (upTo) => {
      bodyEl.querySelectorAll('.ag-chunk').forEach((el) => {
        if (Number(el.getAttribute('data-chunk')) <= upTo) el.classList.add('is-lit');
      });
    };

    try {
      const tStart = performance.now();
      const opened = await RvrFile.open(RVR_URL);
      if (filemetaEl) {
        filemetaEl.textContent = `${formatBytes(opened.fileSize)} · ${opened.totalRows.toLocaleString()} rows (events)`;
      }
      if (fillEl) fillEl.style.width = '20%';

      const massRec = opened.columnRecord('mass');
      const osRec = opened.columnRecord('opposite_sign');
      const totalBytes = massRec.size + osRec.size;
      let gotMass = 0;
      let gotOs = 0;

      const onProg = () => {
        const got = gotMass + gotOs;
        const pct = Math.min(1, got / Math.max(1, totalBytes));
        if (fillEl) fillEl.style.width = `${(20 + pct * 66).toFixed(1)}%`;
        // Only show MB counter if connection is slow enough (> 300 ms) so fast loads stay pure visual
        if (capEl && performance.now() - tStart > 300) {
          capEl.innerHTML = `Opening <code>dimuon.rvr</code> · ${formatBytes(got)} / ${formatBytes(totalBytes)}`;
        }
      };

      await Promise.all([
        opened.column('mass', {
          onProgress(got) {
            gotMass = got;
            onProg();
          },
          onChunk(done) {
            if (chunksEl) chunksEl.classList.remove('is-streaming');
            lightChunks(done);
          },
        }),
        opened.column('opposite_sign', {
          onProgress(got) {
            gotOs = got;
            onProg();
          },
        }),
      ]);

      if (chunksEl) chunksEl.classList.remove('is-streaming');

      // Give the minimalist chunk animation a brief, smooth breath (~380 ms total floor)
      if (!reducedMotion) {
        const elapsed = performance.now() - tStart;
        if (elapsed < 340) {
          bodyEl.querySelectorAll('.ag-chunk').forEach((el) => el.classList.remove('is-lit'));
          for (let c = 1; c <= 16; c++) {
            lightChunks(c);
            if (fillEl) fillEl.style.width = `${(70 + (c / 16) * 30).toFixed(1)}%`;
            await wait(14);
          }
        } else {
          lightChunks(16);
          if (fillEl) fillEl.style.width = '100%';
          await wait(60);
        }
      }

      rvr = opened;
      isLoading = false;
      renderActiveTab();
    } catch (err) {
      isLoading = false;
      bodyEl.innerHTML = `<div class="demo-loading">Could not open ${escapeHtml(RVR_URL)}: ${escapeHtml(err.message)}</div>`;
      setTelemetry(`Error: ${err.message}`);
    }
  }

  // ── Column Lazy Loader (Cached in Browser RAM Once Decoded) ───────────────
  async function ensureColumn(name) {
    if (rvr.isLoaded(name)) return rvr._cache.get(name);
    const rec = rvr.columnRecord(name);
    setTelemetry(`Reading ${name} (${formatBytes(rec.size)}) from dimuon.rvr…`);
    const res = await rvr.column(name);
    lastDecodeNote = `loaded ${name} (${formatBytes(res.bytes)}) in ${res.decodeMs.toFixed(0)} ms`;
    return res.array;
  }

  function computeHistogram() {
    const t0 = performance.now();
    const spec = VIEWS.find((v) => v.id === activeViewId) || VIEWS[0];
    const counts = new Uint32Array(nBins);

    const n = rvr.totalRows;
    const vals = rvr._cache.get(spec.col);
    const osArr = rvr._cache.get('opposite_sign');
    const ptArr = ptCut > 0 ? rvr._cache.get('lead_pt') : null;
    const needEta = etaMax < 2.49;
    const etaArr = needEta ? rvr._cache.get('max_abs_eta') : null;

    if (!vals || !osArr) {
      return { spec, counts, maxCount: 1, keptEvents: 0, elapsedMs: 0, logMin: 0, logSpan: 1, linSpan: 1 };
    }

    const minV = spec.min;
    const maxV = spec.max;
    const logMin = spec.isLogX ? Math.log10(minV) : 0;
    const logSpan = spec.isLogX ? Math.log10(maxV) - logMin : 1;
    const invLogSpan = 1 / logSpan;
    const invLinSpan = 1 / (maxV - minV);
    const invLn10 = Math.LOG10E;

    const filterCharge = !(keepOS && keepSS);
    const bothOff = !keepOS && !keepSS;
    const wantOS = keepOS ? 1 : 0;
    const checkPt = ptCut > 0 && ptArr !== null;
    const checkEta = needEta && etaArr !== null;

    let keptEvents = 0;

    if (!bothOff) {
      for (let i = 0; i < n; i++) {
        if (filterCharge && osArr[i] !== wantOS) continue;
        if (checkPt && ptArr[i] < ptCut) continue;
        if (checkEta && etaArr[i] > etaMax) continue;

        keptEvents++;
        let v = vals[i];
        if (spec.isDerived) {
          if (v <= 0) continue;
          v = Math.log(v);
        }
        if (v >= minV && v < maxV) {
          const t = spec.isLogX ? (Math.log(v) * invLn10 - logMin) * invLogSpan : (v - minV) * invLinSpan;
          const b = (t * nBins) | 0;
          if (b >= 0 && b < nBins) counts[b]++;
        }
      }
    }

    const elapsedMs = Math.max(0.1, performance.now() - t0);
    let maxCount = 1;
    for (let b = 0; b < nBins; b++) {
      if (counts[b] > maxCount) maxCount = counts[b];
    }

    return { spec, counts, maxCount, keptEvents, elapsedMs, logMin, logSpan, linSpan: maxV - minV };
  }

  // Mount Plot DOM ONCE; all chip clicks and sliders redraw the live canvas in place (zero flicker!)
  function renderPlotTab() {
    if (plotResizeHandler) {
      window.removeEventListener('resize', plotResizeHandler);
      plotResizeHandler = null;
    }

    const pillsHtml = VIEWS.map(
      (v) => `
        <button type="button" class="demo-pill ${v.id === activeViewId ? 'is-active' : ''}" data-view="${v.id}">
          ${escapeHtml(v.label)}
        </button>
      `
    ).join('');

    bodyEl.innerHTML = `
      <div class="demo-plot-shell is-entering">
        <div class="demo-pills" role="tablist" aria-label="Column or zoom to plot">${pillsHtml}</div>
        <div class="demo-canvas-wrap">
          <canvas class="demo-canvas" data-role="hist-canvas"></canvas>
        </div>

        <div class="demo-cuts-row">
          <div class="cut-group" role="group" aria-label="Muon pair charge selection">
            <button type="button" class="cut-chip ${keepOS ? 'is-on' : ''}" data-toggle="os" title="Toggle opposite-sign pairs (μ⁺μ⁻)">
              <span class="chip-mark">${keepOS ? '✓' : '·'}</span> μ⁺μ⁻ (OS)
            </button>
            <button type="button" class="cut-chip ${keepSS ? 'is-on' : ''}" data-toggle="ss" title="Toggle same-sign pairs (μ±μ±)">
              <span class="chip-mark">${keepSS ? '✓' : '·'}</span> μ±μ± (SS)
            </button>
          </div>

          <div class="cut-group" role="group" aria-label="Y-axis scale">
            <button type="button" class="cut-seg" data-yscale="log">Log Y</button>
            <button type="button" class="cut-seg" data-yscale="lin">Linear Y</button>
          </div>

          <div class="demo-bins" role="group" aria-label="Histogram bin count">
            <span>Bins</span>
            ${[60, 110, 160]
              .map(
                (b) =>
                  `<button type="button" class="demo-bin-btn ${nBins === b ? 'is-active' : ''}" data-bins="${b}">${b}</button>`
              )
              .join('')}
          </div>
        </div>

        <div class="demo-sliders-row">
          <label class="demo-slider-wrap">
            <span><code>lead_pt</code> &ge; <strong class="slider-num" data-role="pt-val">${ptCut}</strong> GeV</span>
            <input type="range" min="0" max="60" step="1" value="${ptCut}" data-role="pt-slider" />
          </label>

          <label class="demo-slider-wrap">
            <span><code>max |η|</code> &le; <strong class="slider-num" data-role="eta-val">${etaMax.toFixed(1)}</strong></span>
            <input type="range" min="0.4" max="2.5" step="0.1" value="${etaMax.toFixed(1)}" data-role="eta-slider" />
          </label>
        </div>
      </div>
    `;

    const canvas = bodyEl.querySelector('[data-role="hist-canvas"]');
    const ptSlider = bodyEl.querySelector('[data-role="pt-slider"]');
    const ptValEl = bodyEl.querySelector('[data-role="pt-val"]');
    const etaSlider = bodyEl.querySelector('[data-role="eta-slider"]');
    const etaValEl = bodyEl.querySelector('[data-role="eta-val"]');

    function currentIsLogY() {
      const spec = VIEWS.find((v) => v.id === activeViewId) || VIEWS[0];
      return logYOverride === null ? spec.isLogY : logYOverride;
    }

    function syncControlStates() {
      bodyEl.querySelectorAll('[data-view]').forEach((btn) => {
        btn.classList.toggle('is-active', btn.getAttribute('data-view') === activeViewId);
      });
      const osBtn = bodyEl.querySelector('[data-toggle="os"]');
      const ssBtn = bodyEl.querySelector('[data-toggle="ss"]');
      if (osBtn) {
        osBtn.classList.toggle('is-on', keepOS);
        osBtn.querySelector('.chip-mark').textContent = keepOS ? '✓' : '·';
      }
      if (ssBtn) {
        ssBtn.classList.toggle('is-on', keepSS);
        ssBtn.querySelector('.chip-mark').textContent = keepSS ? '✓' : '·';
      }
      const isLog = currentIsLogY();
      bodyEl.querySelectorAll('[data-yscale]').forEach((btn) => {
        btn.classList.toggle('is-active', (btn.getAttribute('data-yscale') === 'log') === isLog);
      });
      bodyEl.querySelectorAll('[data-bins]').forEach((btn) => {
        btn.classList.toggle('is-active', Number(btn.getAttribute('data-bins')) === nBins);
      });
      if (ptSlider) ptSlider.value = String(ptCut);
      if (ptValEl) ptValEl.textContent = String(ptCut);
      if (etaSlider) etaSlider.value = etaMax.toFixed(1);
      if (etaValEl) etaValEl.textContent = etaMax.toFixed(1);
    }

    function draw() {
      if (!canvas || !canvas.parentElement) return;
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const cw = canvas.parentElement.clientWidth || 430;
      const ch = canvas.parentElement.clientHeight || 226;
      canvas.width = Math.floor(cw * dpr);
      canvas.height = Math.floor(ch * dpr);

      const ctx = canvas.getContext('2d');
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, cw, ch);

      const res = computeHistogram();
      const { spec, counts, maxCount, keptEvents, elapsedMs, logMin, logSpan, linSpan } = res;
      const isLogY = currentIsLogY();

      const pad = { top: 26, right: 14, bottom: 32, left: 44 };
      const pw = Math.max(80, cw - pad.left - pad.right);
      const ph = Math.max(60, ch - pad.top - pad.bottom);

      ctx.strokeStyle = 'rgba(217, 180, 111, 0.14)';
      ctx.lineWidth = 1;
      const yTicks = isLogY
        ? [1, 10, 100, 1000, 10000, 100000]
        : [0, 0.25, 0.5, 0.75, 1].map((f) => Math.round(maxCount * f));
      const logMaxY = Math.log10(Math.max(10, maxCount * 2.1));

      ctx.fillStyle = 'rgba(217, 180, 111, 0.68)';
      ctx.font = '500 9px "IBM Plex Mono", ui-monospace, monospace';
      ctx.textAlign = 'right';
      ctx.textBaseline = 'middle';

      for (const yt of yTicks) {
        if (isLogY && yt > maxCount * 1.6) continue;
        const frac = isLogY ? Math.log10(Math.max(1, yt)) / logMaxY : yt / Math.max(1, maxCount * 1.12);
        const y = pad.top + ph - frac * ph;
        ctx.beginPath();
        ctx.moveTo(pad.left, y);
        ctx.lineTo(pad.left + pw, y);
        ctx.stroke();
        const lbl = yt >= 1000 ? `${(yt / 1000).toFixed(yt % 1000 === 0 ? 0 : 1)}k` : String(yt);
        ctx.fillText(lbl, pad.left - 6, y);
      }

      const binW = pw / nBins;
      if (keptEvents > 0) {
        ctx.beginPath();
        ctx.moveTo(pad.left, pad.top + ph);
        for (let b = 0; b < nBins; b++) {
          const c = counts[b];
          const frac = c === 0 ? 0 : isLogY ? Math.log10(c + 0.6) / logMaxY : c / Math.max(1, maxCount * 1.12);
          const y = pad.top + ph - Math.max(0, Math.min(1, frac)) * ph;
          const x0 = pad.left + b * binW;
          ctx.lineTo(x0, y);
          ctx.lineTo(x0 + binW, y);
        }
        ctx.lineTo(pad.left + pw, pad.top + ph);
        ctx.closePath();

        const isSSOnly = !keepOS && keepSS;
        const grad = ctx.createLinearGradient(0, pad.top, 0, pad.top + ph);
        grad.addColorStop(0, isSSOnly ? 'rgba(224, 122, 95, 0.52)' : 'rgba(217, 180, 111, 0.58)');
        grad.addColorStop(1, isSSOnly ? 'rgba(224, 122, 95, 0.08)' : 'rgba(217, 180, 111, 0.08)');
        ctx.fillStyle = grad;
        ctx.fill();

        ctx.beginPath();
        for (let b = 0; b < nBins; b++) {
          const c = counts[b];
          const frac = c === 0 ? 0 : isLogY ? Math.log10(c + 0.6) / logMaxY : c / Math.max(1, maxCount * 1.12);
          const y = pad.top + ph - Math.max(0, Math.min(1, frac)) * ph;
          const x0 = pad.left + b * binW;
          if (b === 0) ctx.moveTo(x0, y);
          else ctx.lineTo(x0, y);
          ctx.lineTo(x0 + binW, y);
        }
        ctx.strokeStyle = isSSOnly ? '#F2B8A6' : '#F6F1E7';
        ctx.lineWidth = 1.35;
        ctx.stroke();

        if (hoverBin >= 0 && hoverBin < nBins) {
          const c = counts[hoverBin];
          const frac = c === 0 ? 0 : isLogY ? Math.log10(c + 0.6) / logMaxY : c / Math.max(1, maxCount * 1.12);
          const y = pad.top + ph - Math.max(0, Math.min(1, frac)) * ph;
          ctx.fillStyle = 'rgba(224, 122, 95, 0.78)';
          ctx.fillRect(pad.left + hoverBin * binW, y, Math.max(2, binW), pad.top + ph - y);
        }
      } else {
        ctx.fillStyle = 'rgba(217, 180, 111, 0.72)';
        ctx.font = '500 11px "IBM Plex Mono", ui-monospace, monospace';
        ctx.textAlign = 'center';
        ctx.textBaseline = 'middle';
        ctx.fillText('No events match the current cuts', pad.left + pw * 0.5, pad.top + ph * 0.5);
      }

      if (keepOS && keptEvents > 0 && (spec.id === 'mass-log' || spec.id === 'z-peak' || spec.id === 'jpsi')) {
        ctx.textAlign = 'center';
        ctx.textBaseline = 'bottom';
        ctx.font = '600 10px "Newsreader", Georgia, serif';
        for (const r of RESONANCES) {
          if (r.zoomOnly && spec.id === 'mass-log' && pw < 680) continue;
          if (r.mass < spec.min || r.mass > spec.max) continue;
          const t = spec.isLogX ? (Math.log10(r.mass) - logMin) / logSpan : (r.mass - spec.min) / linSpan;
          const bIdx = Math.min(nBins - 1, Math.max(0, Math.floor(t * nBins)));
          let localPeak = counts[bIdx];
          for (let d = -2; d <= 2; d++) {
            const k = bIdx + d;
            if (k >= 0 && k < nBins && counts[k] > localPeak) localPeak = counts[k];
          }
          if (localPeak < 12) continue;
          const frac = isLogY ? Math.log10(localPeak + 0.6) / logMaxY : localPeak / Math.max(1, maxCount * 1.12);
          const x = pad.left + t * pw;
          const peakY = pad.top + ph - frac * ph;
          const lx = x + (spec.id === 'mass-log' ? r.dx : 0);
          const ly = Math.max(pad.top + 11, peakY + (r.dy || -5));

          ctx.strokeStyle = 'rgba(217, 180, 111, 0.36)';
          ctx.lineWidth = 1;
          ctx.beginPath();
          ctx.moveTo(x, ly + 2);
          ctx.lineTo(x, peakY);
          ctx.stroke();

          ctx.fillStyle = r.label === 'Z' || r.label === 'J/ψ' ? '#F6F1E7' : '#D9B46F';
          ctx.fillText(r.label, lx, ly);
        }
      }

      ctx.strokeStyle = 'rgba(246, 241, 231, 0.42)';
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(pad.left, pad.top);
      ctx.lineTo(pad.left, pad.top + ph);
      ctx.lineTo(pad.left + pw, pad.top + ph);
      ctx.stroke();

      const xTicks =
        spec.id === 'mass-log'
          ? [0.5, 1, 3, 10, 30, 91, 200]
          : spec.id === 'z-peak'
            ? [60, 75, 91.2, 105, 120]
            : spec.id === 'jpsi'
              ? [2.6, 3.1, 3.69, 4.1]
              : spec.id === 'lead-pt'
                ? [0, 20, 40, 60, 80, 100]
                : spec.id === 'max-eta'
                  ? [0, 0.6, 1.2, 1.8, 2.4]
                  : [-1, 0, 1, 2, 3, 4, 5];

      ctx.fillStyle = 'rgba(217, 180, 111, 0.78)';
      ctx.font = '500 9px "IBM Plex Mono", ui-monospace, monospace';
      ctx.textAlign = 'center';
      ctx.textBaseline = 'top';
      for (const xt of xTicks) {
        const t = spec.isLogX ? (Math.log10(xt) - logMin) / logSpan : (xt - spec.min) / linSpan;
        const x = pad.left + t * pw;
        ctx.beginPath();
        ctx.moveTo(x, pad.top + ph);
        ctx.lineTo(x, pad.top + ph + 4);
        ctx.stroke();
        ctx.fillText(String(xt), x, pad.top + ph + 5);
      }

      ctx.fillStyle = 'rgba(246, 241, 231, 0.68)';
      ctx.font = '400 9.5px "IBM Plex Sans", sans-serif';
      ctx.textAlign = 'right';
      ctx.fillText(spec.xLabel, pad.left + pw, ch - 11);

      if (hoverBin >= 0 && hoverBin < nBins) {
        const lo = spec.isLogX
          ? Math.pow(10, logMin + (hoverBin / nBins) * logSpan)
          : spec.min + (hoverBin / nBins) * linSpan;
        const hi = spec.isLogX
          ? Math.pow(10, logMin + ((hoverBin + 1) / nBins) * logSpan)
          : spec.min + ((hoverBin + 1) / nBins) * linSpan;
        setTelemetry(`Bin [${lo.toFixed(2)}, ${hi.toFixed(2)}] · ${counts[hoverBin].toLocaleString()} events · local in browser`);
      } else {
        const loadedCount = rvr.loadedColumns().length;
        const totalCols = rvr.header.data.cols.length + 2;
        const wireStr = formatBytes(rvr.wireBytes);
        const keptStr =
          keptEvents === rvr.totalRows
            ? `${keptEvents.toLocaleString()} rows (events)`
            : `${keptEvents.toLocaleString()} / ${rvr.totalRows.toLocaleString()} events`;
        const extra = lastDecodeNote ? ` · ${lastDecodeNote}` : ` · ${elapsedMs.toFixed(1)} ms`;
        setTelemetry(`${loadedCount}/${totalCols} cols (${wireStr}) · ${keptStr}${extra}`);
      }
    }

    canvas.addEventListener('pointermove', (e) => {
      const rect = canvas.getBoundingClientRect();
      const mx = e.clientX - rect.left;
      const padLeft = 44;
      const pw = Math.max(80, rect.width - padLeft - 14);
      const idx = Math.floor(((mx - padLeft) / pw) * nBins);
      const next = idx >= 0 && idx < nBins ? idx : -1;
      if (next !== hoverBin) {
        hoverBin = next;
        draw();
      }
    });

    canvas.addEventListener('pointerleave', () => {
      if (hoverBin !== -1) {
        hoverBin = -1;
        draw();
      }
    });

    bodyEl.querySelectorAll('[data-view]').forEach((btn) => {
      btn.addEventListener('click', async () => {
        activeViewId = btn.getAttribute('data-view');
        logYOverride = null; // adopt each view's natural linear/log y scale
        hoverBin = -1;
        lastDecodeNote = '';
        syncControlStates();
        const spec = VIEWS.find((v) => v.id === activeViewId) || VIEWS[0];
        await ensureColumn(spec.col);
        draw();
      });
    });

    bodyEl.querySelectorAll('[data-toggle]').forEach((btn) => {
      btn.addEventListener('click', () => {
        lastDecodeNote = '';
        if (btn.getAttribute('data-toggle') === 'os') keepOS = !keepOS;
        else keepSS = !keepSS;
        syncControlStates();
        draw();
      });
    });

    bodyEl.querySelectorAll('[data-yscale]').forEach((btn) => {
      btn.addEventListener('click', () => {
        logYOverride = btn.getAttribute('data-yscale') === 'log';
        lastDecodeNote = '';
        syncControlStates();
        draw();
      });
    });

    bodyEl.querySelectorAll('[data-bins]').forEach((btn) => {
      btn.addEventListener('click', () => {
        nBins = Number(btn.getAttribute('data-bins'));
        hoverBin = -1;
        lastDecodeNote = '';
        syncControlStates();
        draw();
      });
    });

    let loadingPt = false;
    ptSlider.addEventListener('input', async () => {
      ptCut = Number(ptSlider.value);
      ptValEl.textContent = String(ptCut);
      lastDecodeNote = '';
      if (ptCut > 0 && !rvr.isLoaded('lead_pt')) {
        if (loadingPt) return;
        loadingPt = true;
        await ensureColumn('lead_pt');
        loadingPt = false;
      }
      draw();
    });

    let loadingEta = false;
    etaSlider.addEventListener('input', async () => {
      etaMax = Number(etaSlider.value);
      lastDecodeNote = '';
      syncControlStates();
      if (etaMax < 2.49 && !rvr.isLoaded('max_abs_eta')) {
        if (loadingEta) return;
        loadingEta = true;
        await ensureColumn('max_abs_eta');
        loadingEta = false;
      }
      draw();
    });

    syncControlStates();
    draw();
    plotResizeHandler = draw;
    window.addEventListener('resize', plotResizeHandler);
  }

  async function renderColumnsTab() {
    if (plotResizeHandler) {
      window.removeEventListener('resize', plotResizeHandler);
      plotResizeHandler = null;
    }
    bodyEl.innerHTML = `<div class="demo-loading">Reading chunk 0 from dimuon.rvr…</div>`;

    const needChunk0 = ['entry', 'mass', 'opposite_sign', 'lead_pt', 'max_abs_eta'];
    for (const name of needChunk0) {
      if (!chunk0Cache.has(name)) {
        chunk0Cache.set(name, rvr.isLoaded(name) ? rvr._cache.get(name) : await rvr.columnFirstChunk(name));
      }
    }

    const entry = chunk0Cache.get('entry');
    const mass = chunk0Cache.get('mass');
    const osArr = chunk0Cache.get('opposite_sign');
    const ptArr = chunk0Cache.get('lead_pt');
    const etaArr = chunk0Cache.get('max_abs_eta');

    const colStatus = (name) => (rvr.isLoaded(name) ? 'loaded in RAM' : 'chunk 0 peek');
    const recSize = (name) => {
      const r = rvr.columnRecord(name);
      return r ? formatBytes(r.size) : '0 B';
    };

    const colInfo = {
      entry: `entry (i8, ${recSize('entry')}, ${colStatus('entry')}) · source ROOT tree index`,
      opposite_sign: `opposite_sign (b1, ${recSize('opposite_sign')}, ${colStatus('opposite_sign')}) · μ⁺μ⁻ vs μ±μ±`,
      mass: `mass (f4, ${recSize('mass')}, ${colStatus('mass')}) · 16 zstd chunks`,
      lead_pt: `lead_pt (f4, ${recSize('lead_pt')}, ${colStatus('lead_pt')}) · leading muon pT`,
      max_abs_eta: `max_abs_eta (f4, ${recSize('max_abs_eta')}, ${colStatus('max_abs_eta')}) · max |η|`,
      log_mass: `log_mass (derived f4, 0 B on disk) · evaluated live from log(mass)`,
    };

    const rows = [];
    for (let i = 0; i < 10; i++) {
      const m = mass[i];
      const lm = m > 0 ? Math.log(m) : NaN;
      rows.push(`
        <tr>
          <td class="c-dim">${i}</td>
          <td data-td="entry">${String(entry[i])}</td>
          <td data-td="opposite_sign">${osArr[i] ? 'μ⁺μ⁻' : 'μ±μ±'}</td>
          <td data-td="mass">${m.toFixed(2)}</td>
          <td data-td="lead_pt">${ptArr[i].toFixed(1)}</td>
          <td data-td="max_abs_eta">${etaArr[i].toFixed(2)}</td>
          <td data-td="log_mass" class="c-derived">${Number.isFinite(lm) ? lm.toFixed(2) : 'NaN'}</td>
        </tr>
      `);
    }

    bodyEl.innerHTML = `
      <div class="demo-table-shell is-entering">
        <div class="demo-table-bar">
          <span>First 10 of ${rvr.totalRows.toLocaleString()} rows (events) decoded from dimuon.rvr</span>
        </div>
        <div class="demo-table-scroll">
          <table class="demo-table">
            <thead>
              <tr>
                <th>row</th>
                <th><button type="button" data-col="entry">entry <em>i8</em></button></th>
                <th><button type="button" data-col="opposite_sign">charge <em>b1</em></button></th>
                <th><button type="button" data-col="mass">mass <em>f4</em></button></th>
                <th><button type="button" data-col="lead_pt">lead_pt <em>f4</em></button></th>
                <th><button type="button" data-col="max_abs_eta">|η| <em>f4</em></button></th>
                <th><button type="button" data-col="log_mass">log_m <em>expr</em></button></th>
              </tr>
            </thead>
            <tbody>${rows.join('')}</tbody>
          </table>
        </div>
      </div>
    `;

    function highlightCol() {
      bodyEl.querySelectorAll('[data-col]').forEach((btn) => {
        btn.classList.toggle('is-active', btn.getAttribute('data-col') === selectedCol);
      });
      bodyEl.querySelectorAll('[data-td]').forEach((td) => {
        td.classList.toggle('c-hi', td.getAttribute('data-td') === selectedCol);
      });
      setTelemetry(colInfo[selectedCol] || colInfo.mass);
    }

    bodyEl.querySelectorAll('[data-col]').forEach((btn) => {
      btn.addEventListener('click', () => {
        selectedCol = btn.getAttribute('data-col');
        highlightCol();
      });
    });

    highlightCol();
  }

  function renderMapTab() {
    if (plotResizeHandler) {
      window.removeEventListener('resize', plotResizeHandler);
      plotResizeHandler = null;
    }

    const blocks = rvr.byteMap();
    const total = rvr.fileSize;
    const weights = blocks.map((b) => Math.max(4.5, (b.size / total) * 100));

    const barHtml = blocks
      .map(
        (b, i) => `
        <button type="button" class="bytemap-seg ${b.loaded ? 'is-loaded' : ''}"
          style="flex-grow:${weights[i].toFixed(2)}" data-blk="${i}" title="${escapeHtml(b.name)} (${formatBytes(b.size)})">
          <span>${escapeHtml(b.name.replace('opposite_sign', 'OS/SS').replace('max_abs_eta', '|η|').replace('JSON header', 'JSON').replace('len + magic', 'tail'))}</span>
        </button>
      `
      )
      .join('');

    const listHtml = blocks
      .map(
        (blk, i) => `
        <button type="button" class="bytemap-row" data-blk="${i}">
          <span class="bm-name">${escapeHtml(blk.name)}</span>
          <span class="bm-state ${blk.loaded ? 'is-loaded' : ''}">${blk.loaded ? 'loaded' : 'unread'}</span>
          <span class="bm-at">@ ${blk.at.toLocaleString()}</span>
          <span class="bm-size">${formatBytes(blk.size)}</span>
        </button>
      `
      )
      .join('');

    bodyEl.innerHTML = `
      <div class="demo-map-shell is-entering">
        <div class="bytemap-intro">
          <span>Real byte map of <code>dimuon.rvr</code> (${formatBytes(total)})</span>
          <span>Fetched ${formatBytes(rvr.wireBytes)} in ${rvr.rangeRequests} HTTP ranges</span>
        </div>
        <div class="bytemap-bar">${barHtml}</div>
        <div class="bytemap-detail" data-role="bm-detail"></div>
        <div class="bytemap-list">${listHtml}</div>
      </div>
    `;

    const detailEl = bodyEl.querySelector('[data-role="bm-detail"]');

    function syncBlock() {
      const b = blocks[activeBlockIdx] || blocks[0];
      const pct = ((b.size / total) * 100).toFixed(2);
      bodyEl.querySelectorAll('[data-blk]').forEach((el) => {
        el.classList.toggle('is-active', Number(el.getAttribute('data-blk')) === activeBlockIdx);
      });
      detailEl.innerHTML = `
        <div class="bytemap-detail-top">
          <strong>${escapeHtml(b.name)} · ${b.loaded ? 'LOADED IN BROWSER' : 'UNREAD ON SERVER'}</strong>
          <span>${formatBytes(b.size)} (${pct}%)${b.sha256 ? ` · ${escapeHtml(b.sha256)}…` : ''}</span>
        </div>
        <p>${escapeHtml(b.note)}</p>
      `;
      setTelemetry(`Byte ${b.at.toLocaleString()}..${(b.at + b.size).toLocaleString()} · ${b.name} (${b.loaded ? 'loaded locally' : 'not yet fetched'})`);
    }

    bodyEl.querySelectorAll('[data-blk]').forEach((btn) => {
      btn.addEventListener('click', () => {
        activeBlockIdx = Number(btn.getAttribute('data-blk'));
        syncBlock();
      });
    });

    syncBlock();
  }

  function renderActiveTab() {
    rootEl.querySelectorAll('[data-demo-tab]').forEach((btn) => {
      btn.classList.toggle('is-active', btn.getAttribute('data-demo-tab') === activeTab);
    });
    if (activeTab === 'plot') renderPlotTab();
    else if (activeTab === 'columns') renderColumnsTab();
    else renderMapTab();
  }

  rootEl.querySelectorAll('[data-demo-tab]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const next = btn.getAttribute('data-demo-tab');
      activeTab = next;
      rootEl.querySelectorAll('[data-demo-tab]').forEach((b) => {
        b.classList.toggle('is-active', b.getAttribute('data-demo-tab') === activeTab);
      });
      if (!rvr) {
        if (!isLoading) startOpenSequence(next);
        return;
      }
      renderActiveTab();
    });
  });

  return {
    openIfNeeded() {
      if (!rvr && !isLoading) {
        startOpenSequence(activeTab);
      } else if (rvr) {
        renderActiveTab();
      }
    },
    isOpen: () => Boolean(rvr),
  };
}
