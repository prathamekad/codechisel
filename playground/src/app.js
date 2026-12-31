import { loadEngine } from './engine.js';
import { SAMPLES } from './samples.js';
import { setupTabs } from './setup.js';
import {
  formatParseErrorStatus,
  formatStats,
  renderBackdrop,
  renderCode,
  renderDiff,
  renderFindingList,
  renderGutter,
} from './view.js';

const THEME_KEY = 'codechisel-theme';
const VIEWS = ['split', 'cleaned', 'diff'];
const $ = (id) => document.getElementById(id);

const el = {
  sample: $('sample'),
  file: $('file'),
  language: $('language'),
  safeClean: $('safe-clean'),
  workspace: $('workspace'),
  source: $('source'),
  backdrop: $('backdrop'),
  gutter: $('gutter'),
  output: $('output'),
  outputTitle: $('output-title'),
  diff: $('diff'),
  findings: $('findings'),
  stats: $('stats'),
  status: $('status'),
  setupTabs: $('setup-tabs'),
  setupPath: $('setup-path'),
  setupCode: $('setup-code'),
  copy: $('copy'),
  theme: $('theme-toggle'),
};

let engine = null;
let pendingFrame = 0;

function applyTheme(theme) {
  if (theme) {
    document.documentElement.dataset.theme = theme;
  }
}

function currentTheme() {
  return document.documentElement.dataset.theme
    ?? (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light');
}

function toggleTheme() {
  const next = currentTheme() === 'dark' ? 'light' : 'dark';
  applyTheme(next);
  localStorage.setItem(THEME_KEY, next);
}

function setView(view) {
  el.workspace.dataset.view = view;
  for (const tab of document.querySelectorAll('button[data-view]')) {
    tab.setAttribute('aria-selected', String(tab.dataset.view === view));
  }
}

function loadSample(id) {
  const sample = SAMPLES.find((s) => s.id === id) ?? SAMPLES[0];
  el.sample.value = sample.id;
  el.file.value = sample.file;
  el.source.value = sample.source;
  el.source.scrollTop = 0;
  analyze();
}

function setStatus(message, kind = '', action = null) {
  if (!message) {
    el.status.replaceChildren();
    el.status.dataset.kind = kind;
    el.status.hidden = true;
    return;
  }
  const nodes = [document.createTextNode(message)];
  if (action) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'status-action';
    button.textContent = action.label;
    button.addEventListener('click', action.onClick);
    nodes.push(document.createTextNode(' '), button);
  }
  el.status.replaceChildren(...nodes);
  el.status.dataset.kind = kind;
  el.status.hidden = false;
}

function analyze() {
  if (!engine) {
    return;
  }
  const source = el.source.value;
  const safeClean = el.safeClean.checked;
  const started = performance.now();
  let result;
  try {
    result = engine.clean(el.file.value, source);
  } catch (err) {
    el.language.textContent = 'unsupported';
    el.backdrop.innerHTML = renderBackdrop(source, []);
    el.gutter.innerHTML = renderGutter(source, []);
    el.findings.innerHTML = '';
    el.stats.innerHTML = '';
    setStatus(`${err.message}. Use a file name ending in .ts, .tsx, .mts, .cts, .js, .jsx, .mjs, .cjs, .py, .pyi, .go, .rs, .java, .kt, .kts, .c, .h, .cpp, .cc, .cxx, .hpp, .hh, .hxx, or .cs.`, 'error');
    return;
  }
  const elapsed = performance.now() - started;

  el.language.textContent = result.language;
  el.backdrop.innerHTML = renderBackdrop(source, result.findings);
  el.gutter.innerHTML = renderGutter(source, result.findings);
  el.findings.innerHTML = renderFindingList(result.findings);
  el.stats.innerHTML = formatStats(result, elapsed, safeClean)
    .map(([label, value]) => `<div><dt>${label}</dt><dd>${value}</dd></div>`)
    .join('');

  el.outputTitle.textContent = safeClean ? 'After' : 'After (safe clean off)';
  el.output.innerHTML = renderCode(safeClean ? result.cleaned : source);
  if (!safeClean) {
    el.diff.textContent = 'Safe clean is off. Turn it on to preview Tier 1 edits.';
  } else if (result.diff) {
    el.diff.innerHTML = renderDiff(result.diff);
  } else {
    el.diff.textContent = 'No Tier 1 edits apply to this code.';
  }

  const parseError = formatParseErrorStatus(result);
  if (parseError) {
    const action = parseError.jumpLine !== null
      ? { label: parseError.jumpLabel, onClick: () => jumpToLine(parseError.jumpLine) }
      : null;
    setStatus(parseError.text, 'warn', action);
  } else if (result.skipped_reason) {
    setStatus(`Rewrite rejected: ${result.skipped_reason}`, 'warn');
  } else {
    setStatus('');
  }
  syncScroll();
}

function scheduleAnalyze() {
  cancelAnimationFrame(pendingFrame);
  pendingFrame = requestAnimationFrame(analyze);
}

function syncScroll() {
  el.backdrop.scrollTop = el.source.scrollTop;
  el.backdrop.scrollLeft = el.source.scrollLeft;
  el.gutter.scrollTop = el.source.scrollTop;
}

function jumpToLine(line) {
  const lines = el.source.value.split('\n');
  const start = lines.slice(0, line - 1).reduce((sum, text) => sum + text.length + 1, 0);
  const lineHeight = parseFloat(getComputedStyle(el.source).lineHeight) || 20;
  if (el.workspace.dataset.view !== 'split') {
    setView('split');
  }
  el.source.focus();
  el.source.setSelectionRange(start, start + (lines[line - 1] ?? '').length);
  el.source.scrollTop = Math.max(0, (line - 4) * lineHeight);
  syncScroll();
}

function insertIndent(event) {
  const { selectionStart: start, selectionEnd: end, value } = el.source;
  event.preventDefault();
  el.source.value = `${value.slice(0, start)}  ${value.slice(end)}`;
  el.source.setSelectionRange(start + 2, start + 2);
  scheduleAnalyze();
}

function renderSetup(tabs, activeId) {
  const active = tabs.find((t) => t.id === activeId) ?? tabs[0];
  el.setupTabs.replaceChildren(
    ...tabs.map((tab) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.setAttribute('role', 'tab');
      button.textContent = tab.label;
      button.setAttribute('aria-selected', String(tab === active));
      button.addEventListener('click', () => renderSetup(tabs, tab.id));
      return button;
    }),
  );
  el.setupPath.textContent = active.path ?? '';
  el.setupPath.hidden = !active.path;
  el.setupCode.textContent = active.code;
  el.copy.textContent = 'Copy';
}

async function copySetup() {
  try {
    await navigator.clipboard.writeText(el.setupCode.textContent);
    el.copy.textContent = 'Copied';
  } catch {
    getSelection().selectAllChildren(el.setupCode);
    el.copy.textContent = 'Press Ctrl+C';
  }
}

function onShortcut(event) {
  if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
    event.preventDefault();
    analyze();
    return;
  }
  if (!event.altKey || event.ctrlKey || event.metaKey) {
    return;
  }
  const digit = /^Digit([1-3])$/.exec(event.code);
  if (digit) {
    setView(VIEWS[Number(digit[1]) - 1]);
  } else if (event.code === 'KeyS') {
    el.safeClean.checked = !el.safeClean.checked;
    analyze();
  } else if (event.code === 'KeyT') {
    toggleTheme();
  } else if (event.code === 'KeyN') {
    const index = SAMPLES.findIndex((s) => s.id === el.sample.value);
    loadSample(SAMPLES[(index + 1) % SAMPLES.length].id);
  } else {
    return;
  }
  event.preventDefault();
}

function wireEvents() {
  el.sample.addEventListener('change', () => loadSample(el.sample.value));
  el.file.addEventListener('input', scheduleAnalyze);
  el.safeClean.addEventListener('change', analyze);
  el.source.addEventListener('input', scheduleAnalyze);
  el.source.addEventListener('scroll', syncScroll);
  // Tab indents; Escape then Tab moves focus out, so keyboard users are never trapped.
  let escaped = false;
  el.source.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') {
      escaped = true;
    } else if (event.key === 'Tab' && !event.shiftKey && !escaped) {
      insertIndent(event);
    } else {
      escaped = false;
    }
  });
  for (const tab of document.querySelectorAll('button[data-view]')) {
    tab.addEventListener('click', () => setView(tab.dataset.view));
  }
  for (const container of [el.gutter, el.findings]) {
    container.addEventListener('click', (event) => {
      const target = event.target.closest('[data-line]');
      if (target) {
        jumpToLine(Number(target.dataset.line));
      }
    });
  }
  el.theme.addEventListener('click', toggleTheme);
  el.copy.addEventListener('click', copySetup);
  document.addEventListener('keydown', onShortcut);
}

async function start() {
  applyTheme(localStorage.getItem(THEME_KEY));
  el.sample.replaceChildren(...SAMPLES.map((s) => new Option(s.label, s.id)));
  wireEvents();
  try {
    engine = await loadEngine();
  } catch (err) {
    setStatus(`Could not load the WebAssembly engine: ${err.message}`, 'error');
    return;
  }
  renderSetup(setupTabs(engine.version), 'npx');
  loadSample(SAMPLES[0].id);
  if ('serviceWorker' in navigator && (location.protocol === 'https:' || ['localhost', '127.0.0.1'].includes(location.hostname))) {
    navigator.serviceWorker.register('./sw.js').catch(() => {});
  }
}

start();
