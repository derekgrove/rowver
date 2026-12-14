// Interactive components for the RowVer Ivory Gambit archival broadsheet:
// copy stamps, binary draftsman's ruler, chess scoresheet walkthrough,
// Tufte benchmark plate, and multi-environment installer.

import {
  BENCHMARK_SCENARIOS,
  FORMAT_PARTS,
  HEADER_KEYS,
  INSTALL_TABS,
  WORKFLOW_STEPS,
} from './content.js';

function escapeHtml(str) {
  return String(str)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');
}

function renderInlineCode(str) {
  return escapeHtml(str).replace(/`([^`]+)`/g, '<code>$1</code>');
}

function formatMs(ms) {
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)} s`;
  return `${ms.toFixed(ms < 100 ? 2 : 1)} ms`;
}

export function attachCopyHandlers(root = document) {
  root.addEventListener('click', async (event) => {
    const btn = event.target.closest('[data-copy]');
    if (!btn) return;
    const text = btn.getAttribute('data-copy');
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      const ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      document.execCommand('copy');
      ta.remove();
    }
    const labelEl = btn.querySelector('.copy-label') || btn;
    const prev = labelEl.textContent;
    btn.classList.add('is-copied');
    labelEl.textContent = 'Copied';
    window.setTimeout(() => {
      btn.classList.remove('is-copied');
      labelEl.textContent = prev;
    }, 1500);
  });
}

export function mountFormatExplorer(container) {
  if (!container) return;
  let activePartId = 'arrays';
  let activeKey = 'data';

  const stripHtml = FORMAT_PARTS.map(
    (p) => `
      <button type="button" class="rvr-seg ${p.id === activePartId ? 'is-active' : ''}"
        data-part="${p.id}" style="flex-grow:${p.widthPct}">
        <span class="rvr-seg-name">${escapeHtml(p.label)}</span>
        <span class="rvr-seg-meta">${escapeHtml(p.bytes)}</span>
      </button>
    `
  ).join('');

  const keyTabsHtml = HEADER_KEYS.map(
    (k) => `
      <button type="button" class="json-key-tab ${k.key === activeKey ? 'is-active' : ''}" data-jkey="${escapeHtml(k.key)}">
        "${escapeHtml(k.key)}"
      </button>
    `
  ).join('');

  container.innerHTML = `
    <div class="ruler-ticks" aria-hidden="true">
      <span>0x0000</span>
      <span>byte 8 (array origin)</span>
      <span>S − 12 − L</span>
      <span>S − 12</span>
      <span>S − 8 .. S</span>
    </div>
    <div class="format-strip" role="tablist" aria-label="Binary container segments">${stripHtml}</div>
    <div class="format-detail-grid">
      <div class="format-part-card" data-role="part-detail"></div>
      <div class="format-json-card">
        <div class="format-json-head">
          <span class="format-json-label">Trailing JSON Header Keys</span>
          <div class="json-key-tabs" role="tablist">${keyTabsHtml}</div>
        </div>
        <p class="json-key-desc" data-role="key-desc"></p>
        <pre class="code-block json-snippet"><code data-role="key-code"></code></pre>
      </div>
    </div>
  `;

  const partDetailEl = container.querySelector('[data-role="part-detail"]');
  const keyDescEl = container.querySelector('[data-role="key-desc"]');
  const keyCodeEl = container.querySelector('[data-role="key-code"]');

  function renderPart() {
    const part = FORMAT_PARTS.find((p) => p.id === activePartId) || FORMAT_PARTS[1];
    container.querySelectorAll('.rvr-seg').forEach((el) => {
      el.classList.toggle('is-active', el.getAttribute('data-part') === activePartId);
    });
    partDetailEl.innerHTML = `
      <div class="part-meta-row">
        <span>${escapeHtml(part.range)}</span>
        <span>${escapeHtml(part.bytes)}</span>
      </div>
      <h4>${renderInlineCode(part.title)}</h4>
      <p>${renderInlineCode(part.summary)}</p>
      <div class="hex-bar"><code>${escapeHtml(part.hex)}</code></div>
      <ul class="fact-list">
        ${part.facts.map((f) => `<li>${renderInlineCode(f)}</li>`).join('')}
      </ul>
    `;
  }

  function renderKey() {
    const entry = HEADER_KEYS.find((k) => k.key === activeKey) || HEADER_KEYS[0];
    container.querySelectorAll('.json-key-tab').forEach((el) => {
      el.classList.toggle('is-active', el.getAttribute('data-jkey') === activeKey);
    });
    keyDescEl.innerHTML = `<strong>${escapeHtml(entry.badge)} —</strong> ${renderInlineCode(entry.desc)}`;
    keyCodeEl.textContent = entry.snippet;
  }

  container.addEventListener('click', (e) => {
    const seg = e.target.closest('[data-part]');
    if (seg) {
      activePartId = seg.getAttribute('data-part');
      renderPart();
      return;
    }
    const tab = e.target.closest('[data-jkey]');
    if (tab) {
      activeKey = tab.getAttribute('data-jkey');
      renderKey();
    }
  });

  renderPart();
  renderKey();
}

export function mountWorkflowStepper(container) {
  if (!container) return;
  let idx = 0;

  const listHtml = WORKFLOW_STEPS.map(
    (s, i) => `
      <button type="button" class="wf-step-btn ${i === 0 ? 'is-active' : ''}" data-step="${i}">
        <span class="wf-step-num">${escapeHtml(s.num)}</span>
        <span class="wf-step-meta">
          <span class="wf-step-move">${escapeHtml(s.step)}</span>
          <span class="wf-step-cmd">${escapeHtml(s.cmd)}</span>
        </span>
      </button>
    `
  ).join('');

  container.innerHTML = `
    <div class="scoresheet" role="tablist" aria-label="Five-step RowVer tutorial">
      <div class="scoresheet-head">
        <span>Step · Command</span>
        <span>CMS Open Data</span>
      </div>
      ${listHtml}
    </div>
    <div class="wf-specimen">
      <div class="wf-specimen-head">
        <div>
          <span class="inst-badge" data-role="wf-badge"></span>
          <h3 data-role="wf-title"></h3>
        </div>
        <div class="wf-nav">
          <button type="button" class="nav-square" data-role="wf-prev" aria-label="Previous step">←</button>
          <button type="button" class="nav-square" data-role="wf-next" aria-label="Next step">→</button>
        </div>
      </div>
      <p class="wf-summary" data-role="wf-summary"></p>
      <div class="specimen-code-wrap">
        <div class="specimen-bar">
          <span data-role="wf-file"></span>
          <button type="button" class="stamp-copy" data-role="wf-copy" data-copy="">
            <span class="copy-label">Copy</span>
          </button>
        </div>
        <pre class="code-block"><code data-role="wf-code"></code></pre>
      </div>
    </div>
  `;

  const badgeEl = container.querySelector('[data-role="wf-badge"]');
  const titleEl = container.querySelector('[data-role="wf-title"]');
  const summaryEl = container.querySelector('[data-role="wf-summary"]');
  const fileEl = container.querySelector('[data-role="wf-file"]');
  const codeEl = container.querySelector('[data-role="wf-code"]');
  const copyEl = container.querySelector('[data-role="wf-copy"]');

  function render() {
    const step = WORKFLOW_STEPS[idx];
    container.querySelectorAll('.wf-step-btn').forEach((btn, i) => {
      btn.classList.toggle('is-active', i === idx);
    });
    badgeEl.textContent = `Step ${step.num} ${step.step}`;
    titleEl.textContent = step.title;
    summaryEl.innerHTML = renderInlineCode(step.summary);
    fileEl.textContent = step.fileLabel;
    codeEl.textContent = step.code;
    copyEl.setAttribute('data-copy', step.code);
  }

  container.addEventListener('click', (e) => {
    const btn = e.target.closest('[data-step]');
    if (btn) {
      idx = Number(btn.getAttribute('data-step'));
      render();
      return;
    }
    if (e.target.closest('[data-role="wf-prev"]')) {
      idx = (idx + WORKFLOW_STEPS.length - 1) % WORKFLOW_STEPS.length;
      render();
    } else if (e.target.closest('[data-role="wf-next"]')) {
      idx = (idx + 1) % WORKFLOW_STEPS.length;
      render();
    }
  });

  render();
}

export function mountInstallMatrix(container) {
  if (!container) return;
  let activeId = INSTALL_TABS[0].id;

  const tabsHtml = INSTALL_TABS.map(
    (t) => `
      <button type="button" class="inst-tab ${t.id === activeId ? 'is-active' : ''}" data-inst="${t.id}">
        ${escapeHtml(t.label)}
      </button>
    `
  ).join('');

  container.innerHTML = `
    <div class="inst-tabs" role="tablist" aria-label="Installation method">${tabsHtml}</div>
    <div class="inst-body">
      <div class="inst-meta">
        <span class="inst-badge" data-role="inst-badge"></span>
        <button type="button" class="stamp-copy" data-role="inst-copy" data-copy="">
          <span class="copy-label">Copy</span>
        </button>
      </div>
      <pre class="code-block inst-code"><code data-role="inst-cmd"></code></pre>
      <p class="inst-note" data-role="inst-note"></p>
    </div>
  `;

  const badgeEl = container.querySelector('[data-role="inst-badge"]');
  const cmdEl = container.querySelector('[data-role="inst-cmd"]');
  const noteEl = container.querySelector('[data-role="inst-note"]');
  const copyEl = container.querySelector('[data-role="inst-copy"]');

  function render() {
    const tab = INSTALL_TABS.find((t) => t.id === activeId) || INSTALL_TABS[0];
    container.querySelectorAll('.inst-tab').forEach((el) => {
      el.classList.toggle('is-active', el.getAttribute('data-inst') === activeId);
    });
    badgeEl.textContent = tab.badge;
    cmdEl.textContent = tab.command;
    noteEl.innerHTML = renderInlineCode(tab.note);
    copyEl.setAttribute('data-copy', tab.command);
  }

  container.addEventListener('click', (e) => {
    const tab = e.target.closest('[data-inst]');
    if (tab) {
      activeId = tab.getAttribute('data-inst');
      render();
    }
  });

  render();
}

export function mountBenchmarks(container) {
  if (!container) return;
  let activeId = BENCHMARK_SCENARIOS[0].id;

  const tabsHtml = BENCHMARK_SCENARIOS.map(
    (s) => `
      <button type="button" class="bench-tab ${s.id === activeId ? 'is-active' : ''}" data-bench="${s.id}">
        ${escapeHtml(s.label)}
      </button>
    `
  ).join('');

  container.innerHTML = `
    <div class="bench-tabs" role="tablist" aria-label="Benchmark workload">${tabsHtml}</div>
    <span class="bench-callout" data-role="bench-callout"></span>
    <p class="bench-sub" data-role="bench-sub"></p>
    <div class="bench-bars" data-role="bench-bars"></div>
    <p class="bench-footnote">
      Measured on RowVer 15 (commit <code>9f4d1dc</code>) with cross-format physics checksum parity (<code>sum</code>, counts, <code>&Sigma;w&sup2;</code>) verified on every run. Bars are log-scaled to span two orders of magnitude.
    </p>
  `;

  const calloutEl = container.querySelector('[data-role="bench-callout"]');
  const subEl = container.querySelector('[data-role="bench-sub"]');
  const barsEl = container.querySelector('[data-role="bench-bars"]');

  function render() {
    const sc = BENCHMARK_SCENARIOS.find((s) => s.id === activeId) || BENCHMARK_SCENARIOS[0];
    container.querySelectorAll('.bench-tab').forEach((el) => {
      el.classList.toggle('is-active', el.getAttribute('data-bench') === activeId);
    });
    calloutEl.textContent = sc.callout;
    subEl.textContent = sc.subtitle;

    const maxLog = Math.max(...sc.rows.map((r) => Math.log10(r.ms + 1)));
    barsEl.innerHTML = sc.rows
      .map((row) => {
        const pct = Math.max(8, Math.round((Math.log10(row.ms + 1) / maxLog) * 100));
        return `
          <div class="bench-row ${row.highlight ? 'is-rvr' : ''}">
            <div class="bench-row-top">
              <span class="bench-name">${escapeHtml(row.name)}</span>
              <span class="bench-val">${escapeHtml(formatMs(row.ms))}</span>
            </div>
            <div class="bench-track">
              <div class="bench-fill" style="width:${pct}%"></div>
            </div>
            <div class="bench-note">${escapeHtml(row.note)}</div>
          </div>
        `;
      })
      .join('');
  }

  container.addEventListener('click', (e) => {
    const tab = e.target.closest('[data-bench]');
    if (tab) {
      activeId = tab.getAttribute('data-bench');
      render();
    }
  });

  render();
}
