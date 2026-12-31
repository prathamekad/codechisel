import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readdirSync, readFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { buildPlayground } from '../scripts/build.mjs';
import { assertBrowserOnlyImports } from '../scripts/wasm-imports.mjs';
import { SAMPLES } from '../src/samples.js';
import { setupTabs } from '../src/setup.js';
import { escapeHtml, formatParseErrorStatus, formatStats, groupFindings, lineTiers, renderDiff, renderFindingList, renderGutter } from '../src/view.js';

const playground = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const srcDir = path.join(playground, 'src');
const pkgDir = path.join(playground, 'pkg');
const hasWasm = existsSync(path.join(pkgDir, 'codechisel_wasm_bg.wasm'));
// One slop sample per supported language, keyed by extension, with the engine's language name.
const SAMPLE_LANGUAGES = {
  '.ts': 'typescript',
  '.js': 'javascript',
  '.py': 'python',
  '.go': 'go',
  '.rs': 'rust',
  '.java': 'java',
  '.kt': 'kotlin',
  '.c': 'c',
  '.cpp': 'cpp',
  '.cs': 'csharp',
};

function finding(tier, start, end = start, extra = {}) {
  return {
    rule_id: `rule/${tier}`,
    tier,
    span: { start_line: start, start_col: 1, end_line: end, end_col: 1 },
    message: 'message',
    rationale: 'rationale',
    ...extra,
  };
}

test('renderers escape engine output and mark tiers per line', () => {
  assert.equal(escapeHtml(`<img src=x onerror="a">'&`), '&lt;img src=x onerror=&quot;a&quot;&gt;&#39;&amp;');
  const hostile = finding('safe', 2, 2, { message: '<script>alert(1)</script>', rule_id: '<b>' });
  const html = renderFindingList([hostile, finding('diagnostic', 1, 3)]);
  assert.ok(!html.includes('<script>') && !html.includes('<b>'));
  assert.match(html, /SAFE-FIX[\s\S]*DIAGNOSTIC/);

  const tiers = lineTiers([finding('diagnostic', 1, 3), finding('safe', 2)]);
  assert.deepEqual([...tiers.entries()].sort(), [[1, 'diagnostic'], [2, 'safe'], [3, 'diagnostic']]);
  const gutter = renderGutter('a\nb\nc\n', [finding('safe', 2), finding('diagnostic', 2)]);
  assert.equal((gutter.match(/class="gutter-line"/g) ?? []).length, 3);
  assert.equal((gutter.match(/data-line="2"/g) ?? []).length, 2);

  const grouped = groupFindings([finding('safe', 9), finding('safe', 2), finding('diagnostic', 5)]);
  assert.deepEqual(grouped.safe.map((f) => f.span.start_line), [2, 9]);
  assert.match(renderDiff('--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n'), /diff-meta[\s\S]*diff-hunk[\s\S]*diff-del[\s\S]*diff-add/);

  const stats = Object.fromEntries(formatStats({ total_findings: 3, safe_fixable: 2, diagnostics: 1, net_lines_saved: 4, bytes_saved: 120 }, 1.234, true));
  assert.deepEqual(stats, { Findings: '3', 'Safe-fix': '2', Diagnostic: '1', Lines: '−4', Bytes: '−120', Time: '1.2 ms' });
});

test('parse error status formats parse_error_span and falls back when absent', () => {
  assert.equal(formatParseErrorStatus({ parse_errors: 0 }), null);
  assert.equal(formatParseErrorStatus({}), null);

  assert.deepEqual(
    formatParseErrorStatus({
      parse_errors: 2,
      parse_error_span: { start_line: 14, start_col: 7, end_line: 14, end_col: 12 },
    }),
    {
      text: '2 syntax error(s) (first at line 14, col 7). CodeChisel fails closed and leaves code it cannot parse untouched.',
      jumpLine: 14,
      jumpLabel: 'Jump to line 14',
    },
  );

  assert.deepEqual(
    formatParseErrorStatus({ parse_errors: 1 }),
    {
      text: '1 syntax error(s). CodeChisel fails closed and leaves code it cannot parse untouched.',
      jumpLine: null,
      jumpLabel: null,
    },
  );

  assert.deepEqual(
    formatParseErrorStatus({
      parse_errors: 3,
      parse_error_span: { start_line: 0, start_col: 1 },
    }),
    {
      text: '3 syntax error(s). CodeChisel fails closed and leaves code it cannot parse untouched.',
      jumpLine: null,
      jumpLabel: null,
    },
  );

  assert.deepEqual(
    formatParseErrorStatus({
      parse_errors: 1,
      parse_error_span: { start_line: 5 },
    }),
    {
      text: '1 syntax error(s). CodeChisel fails closed and leaves code it cannot parse untouched.',
      jumpLine: null,
      jumpLabel: null,
    },
  );
});

test('samples cover all ten languages and a clean negative control', () => {
  const slop = SAMPLES.filter((s) => !/negative control/i.test(s.label));
  assert.deepEqual(slop.map((s) => path.extname(s.file)).sort(), Object.keys(SAMPLE_LANGUAGES).sort());
  assert.equal(new Set(SAMPLES.map((s) => s.id)).size, SAMPLES.length);
  assert.ok(SAMPLES.some((s) => /negative control/i.test(s.label)));

  const hint = /Use a file name ending in ([^`]+)\./.exec(readFileSync(path.join(srcDir, 'app.js'), 'utf8'))[1];
  for (const ext of Object.keys(SAMPLE_LANGUAGES)) {
    assert.ok(hint.split(/,? (?:or )?/).includes(ext), `unsupported-language hint omits ${ext}`);
  }

  const tsSample = SAMPLES.find((s) => s.id === 'ts-handler');
  assert.ok(tsSample);
  assert.match(tsSample.source, /catch \(err\) \{\s*\}/, 'ts-handler should showcase silent empty catch');
  assert.match(tsSample.source, /catch \(err\) \{\s*\/\/[^\n]+/, 'ts-handler should contrast commented catch');
  assert.match(tsSample.source, /if \(!id\) \{\s*return null;\s*\} else \{/, 'ts-handler should showcase redundant else');
  assert.match(tsSample.source, /\/\/ codechisel-ignore-next-line control\/noop-try-catch -- /, 'ts-handler should showcase inline suppression');
});

test('the site makes no external requests and pins snippets to the engine version', () => {
  const allowed = [/^https:\/\/github\.com\/prathamekad\/codechisel/, /^http:\/\/www\.w3\.org\/2000\/svg/];
  for (const file of readdirSync(srcDir)) {
    const text = readFileSync(path.join(srcDir, file), 'utf8');
    for (const [url] of text.matchAll(/https?:\/\/[^\s'"`)<>]+/g)) {
      assert.ok(allowed.some((pattern) => pattern.test(url)), `${file} references ${url}`);
    }
    assert.ok(!/\bfetch\s*\(\s*['"`]https?:/.test(text), `${file} fetches a remote URL`);
    for (const [, specifier] of text.matchAll(/^import .* from '([^']+)';$/gm)) {
      assert.ok(specifier.startsWith('./'), `${file} imports ${specifier}`);
    }
  }
  const html = readFileSync(path.join(srcDir, 'index.html'), 'utf8');
  assert.match(html, /Content-Security-Policy[\s\S]*default-src 'self'[\s\S]*connect-src 'self'/);

  const tabs = setupTabs('9.8.7');
  assert.deepEqual(
    ['npx', 'uvx', 'brew', 'cargo', 'action', 'pre-commit', 'kiro', 'claude', 'cursor'],
    tabs.map((t) => t.id),
  );
  assert.match(tabs.find((t) => t.id === 'action').code, /prathamekad\/codechisel@v9\.8\.7/);
  assert.match(tabs.find((t) => t.id === 'pre-commit').code, /rev: v9\.8\.7/);
  for (const tab of tabs.filter((t) => t.id === 'kiro' || t.id === 'cursor')) {
    assert.deepEqual(JSON.parse(tab.code).mcpServers.codechisel, { command: 'codechisel', args: ['mcp'] });
  }
});

test('the build copies every referenced asset and precaches it for offline use', () => {
  const outDir = path.join(mkdtempSync(path.join(os.tmpdir(), 'codechisel-site-')), 'dist');
  const { files } = buildPlayground({ outDir });
  const built = new Set(files.map((f) => f.file));
  const html = readFileSync(path.join(outDir, 'index.html'), 'utf8');
  for (const [, ref] of html.matchAll(/(?:src|href)="\.\/([^"]+)"/g)) {
    assert.ok(built.has(ref), `index.html references missing ${ref}`);
  }
  const worker = readFileSync(path.join(outDir, 'sw.js'), 'utf8');
  assert.ok(!worker.includes('__CACHE_NAME__') && !worker.includes('__ASSETS__'));
  const precached = JSON.parse(/const ASSETS = (\[.*\]);/.exec(worker)[1]);
  for (const file of built) {
    if (file !== 'sw.js') {
      assert.ok(precached.includes(`./${file}`), file);
    }
  }
  assert.equal(built.has('pkg/codechisel_wasm_bg.wasm'), hasWasm);
});

test('the WASM engine cleans every sample in under 10 ms and leaves the control alone', { skip: !hasWasm && 'run scripts/build-wasm.mjs first' }, async () => {
  const bytes = readFileSync(path.join(pkgDir, 'codechisel_wasm_bg.wasm'));
  assertBrowserOnlyImports(bytes);
  const { initSync, clean_snippet: clean, scan_snippet: scan } = await import('../pkg/codechisel_wasm.js');
  initSync({ module: bytes });

  const covered = new Set();
  for (const sample of SAMPLES) {
    const result = JSON.parse(clean(sample.file, sample.source));
    assert.equal(result.parse_errors, 0, sample.id);
    if (/negative control/i.test(sample.label)) {
      assert.equal(result.total_findings, 0, sample.id);
      assert.equal(result.cleaned, sample.source);
      continue;
    }
    assert.equal(result.language, SAMPLE_LANGUAGES[path.extname(sample.file)], sample.id);
    covered.add(result.language);
    assert.ok(result.safe_fixable > 0 && result.diagnostics > 0, `${sample.id}: needs both tiers`);
    assert.ok(result.edits_applied > 0 && result.diff.startsWith(`--- a/${sample.file}`), sample.id);
    assert.equal(result.bytes_saved, Buffer.byteLength(sample.source) - Buffer.byteLength(result.cleaned));
    const rescan = JSON.parse(scan(sample.file, result.cleaned));
    assert.equal(rescan.parse_errors, 0, `${sample.id}: clean broke the syntax`);
    assert.equal(rescan.safe_fixable, 0, `${sample.id}: clean is not idempotent`);
    assert.equal(JSON.parse(clean(sample.file, result.cleaned)).cleaned, result.cleaned, `${sample.id}: second clean changed the output`);
    if (sample.id === 'ts-handler') {
      const ruleCount = (id) => result.findings.filter((f) => f.rule_id === id).length;
      assert.equal(ruleCount('control/empty-catch'), 1, 'ts-handler: silent catch flagged, commented catch kept');
      assert.equal(ruleCount('control/redundant-else'), 1, 'ts-handler: redundant else flagged');
      assert.equal(ruleCount('control/noop-try-catch'), 1, 'ts-handler: one noop-try-catch suppressed, one active');
    }

    const timings = Array.from({ length: 30 }, () => {
      const started = performance.now();
      JSON.parse(clean(sample.file, sample.source));
      return performance.now() - started;
    }).sort((a, b) => a - b);
    assert.ok(timings[15] < 10, `${sample.id}: median ${timings[15].toFixed(2)} ms`);
  }
  assert.deepEqual([...covered].sort(), Object.values(SAMPLE_LANGUAGES).sort());
  assert.throws(() => scan('notes.rb', 'puts 1'), /unsupported language or file extension/);
});
