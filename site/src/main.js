// RowVer Official Website entry script:
// Hydrates verified v15.1.3 content, mounts the live dimuon_spectrum.rvr specimen demo,
// wires interactive format/tutorial/benchmark/install widgets, and tracks the left rank rail.

import {
  CAPABILITIES,
  CLI_COMMANDS,
  LEDGER_METRICS,
  RELEASE,
} from './content.js';
import {
  attachCopyHandlers,
  mountBenchmarks,
  mountFormatExplorer,
  mountInstallMatrix,
  mountWorkflowStepper,
} from './interactive.js';
import { mountRvrDemo } from './rvr-demo.js';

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

function hydrateEditorialContent() {
  const ledgerBody = document.getElementById('ledger-body');
  if (ledgerBody) {
    ledgerBody.innerHTML = LEDGER_METRICS.map(
      (row) => `
        <tr>
          <td class="ledger-fig">${escapeHtml(row.figure)}</td>
          <td class="ledger-metric">${escapeHtml(row.metric)}<sup class="fn-ref">[${escapeHtml(row.ref)}]</sup></td>
          <td class="ledger-detail">${renderInlineCode(row.detail)}</td>
        </tr>
      `
    ).join('');
  }

  const indexEl = document.getElementById('roman-index');
  if (indexEl) {
    indexEl.innerHTML = CAPABILITIES.map(
      (item) => `
        <article class="roman-entry ${item.highlight ? 'has-stamp' : ''}">
          <span class="roman-num">${escapeHtml(item.num)}</span>
          <div>
            <div class="roman-entry-head">
              <h3>${renderInlineCode(item.title)}</h3>
              <span class="roman-coord">${escapeHtml(item.tag)}</span>
            </div>
            <p>${renderInlineCode(item.body)}</p>
          </div>
        </article>
      `
    ).join('');
  }

  const cliEl = document.getElementById('cli-list');
  if (cliEl) {
    cliEl.innerHTML = CLI_COMMANDS.map(
      (c) => `
        <div class="cli-item">
          <code>${escapeHtml(c.cmd)}</code>
          <span>${escapeHtml(c.desc)}</span>
        </div>
      `
    ).join('');
  }

  const cratesEl = document.getElementById('hep-crates-list');
  if (cratesEl) {
    cratesEl.innerHTML = RELEASE.hepCrates
      .map(
        (c) => `<li><a href="${escapeHtml(c.url)}" target="_blank" rel="noopener">${escapeHtml(c.name)}</a></li>`
      )
      .join('');
  }
}

function wireRankRail() {
  const links = Array.from(document.querySelectorAll('.rank-rail a'));
  if (!links.length || !('IntersectionObserver' in window)) return;

  const sections = links
    .map((a) => ({ a, target: document.querySelector(a.getAttribute('href')) }))
    .filter((pair) => pair.target);

  const io = new IntersectionObserver(
    (entries) => {
      const visible = entries
        .filter((e) => e.isIntersecting)
        .sort((a, b) => b.intersectionRatio - a.intersectionRatio)[0];
      if (!visible) return;
      for (const { a, target } of sections) {
        a.classList.toggle('is-active', target === visible.target);
      }
    },
    { rootMargin: '-18% 0px -55% 0px', threshold: [0.05, 0.25, 0.5] }
  );

  sections.forEach(({ target }) => io.observe(target));
}

function init() {
  hydrateEditorialContent();
  attachCopyHandlers(document);

  const demoToggle = document.getElementById('demo-toggle-bar');
  const demoPanel = document.getElementById('demo-drawer-panel');
  const demoFrame = document.getElementById('plate-frame');
  const demoCtrl = mountRvrDemo(demoFrame);

  if (demoToggle && demoPanel && demoCtrl) {
    const labelEl = demoToggle.querySelector('[data-role="toggle-label"]');
    demoToggle.addEventListener('click', () => {
      const opening = demoPanel.hidden;
      demoPanel.hidden = !opening;
      demoToggle.setAttribute('aria-expanded', String(opening));
      if (opening) {
        if (labelEl) labelEl.textContent = 'Hide demo ×';
        demoCtrl.openIfNeeded();
      } else {
        if (labelEl) labelEl.textContent = demoCtrl.isOpen() ? 'Show demo →' : 'Open live demo →';
      }
    });
  }
  mountFormatExplorer(document.getElementById('format-explorer'));
  mountWorkflowStepper(document.getElementById('workflow-stepper'));
  mountBenchmarks(document.getElementById('benchmarks-widget'));
  mountInstallMatrix(document.getElementById('install-matrix'));
  wireRankRail();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', init);
} else {
  init();
}
