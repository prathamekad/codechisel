// Pure HTML builders. Every dynamic value goes through escapeHtml because results are
// rendered with innerHTML.

const TIERS = {
  safe: { tag: 'SAFE-FIX', short: 'S', title: 'Tier 1 · safe auto-fix' },
  diagnostic: { tag: 'DIAGNOSTIC', short: 'D', title: 'Tier 2 · diagnostic' },
};

export function escapeHtml(text) {
  return String(text)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

export function splitLines(source) {
  const lines = source.split('\n');
  return lines.at(-1) === '' && lines.length > 1 ? lines.slice(0, -1) : lines;
}

export function groupFindings(findings) {
  const byLine = (a, b) => a.span.start_line - b.span.start_line || a.span.start_col - b.span.start_col;
  return {
    safe: findings.filter((f) => f.tier === 'safe').sort(byLine),
    diagnostic: findings.filter((f) => f.tier === 'diagnostic').sort(byLine),
  };
}

/** Tier per 1-based line covered by a finding; a safe fix outranks a diagnostic. */
export function lineTiers(findings) {
  const tiers = new Map();
  for (const finding of findings) {
    for (let line = finding.span.start_line; line <= finding.span.end_line; line += 1) {
      if (tiers.get(line) !== 'safe') {
        tiers.set(line, finding.tier);
      }
    }
  }
  return tiers;
}

function findingTitle(finding) {
  const { span, rule_id: rule, message, rationale } = finding;
  return `L${span.start_line} ${TIERS[finding.tier].tag} ${rule}: ${message} ${rationale}`;
}

/** Tinted line backgrounds drawn behind the transparent editor textarea. */
export function renderBackdrop(source, findings) {
  const tiers = lineTiers(findings);
  return splitLines(source)
    .map((line, index) => {
      const tier = tiers.get(index + 1);
      const text = escapeHtml(line) || ' ';
      return tier ? `<span class="line hit-${tier}">${text}</span>` : `<span class="line">${text}</span>`;
    })
    .join('\n');
}

/** Line numbers plus one badge per finding that starts on the line. */
export function renderGutter(source, findings) {
  const starts = new Map();
  for (const finding of findings) {
    const list = starts.get(finding.span.start_line) ?? [];
    list.push(finding);
    starts.set(finding.span.start_line, list);
  }
  return splitLines(source)
    .map((_, index) => {
      const line = index + 1;
      const badges = (starts.get(line) ?? [])
        .map(
          (f) =>
            `<button type="button" class="badge badge-${f.tier}" data-line="${line}" title="${escapeHtml(findingTitle(f))}" aria-label="${escapeHtml(findingTitle(f))}">${TIERS[f.tier].short}</button>`,
        )
        .join('');
      return `<div class="gutter-line"><span class="line-number">${line}</span>${badges}</div>`;
    })
    .join('');
}

export function renderCode(source) {
  return splitLines(source)
    .map((line, index) => `<span class="line" data-n="${index + 1}">${escapeHtml(line) || ' '}</span>`)
    .join('\n');
}

export function renderDiff(diff) {
  return splitLines(diff)
    .map((line) => {
      let kind = 'context';
      if (line.startsWith('+++') || line.startsWith('---')) {
        kind = 'meta';
      } else if (line.startsWith('@@')) {
        kind = 'hunk';
      } else if (line.startsWith('+')) {
        kind = 'add';
      } else if (line.startsWith('-')) {
        kind = 'del';
      }
      return `<span class="line diff-${kind}">${escapeHtml(line) || ' '}</span>`;
    })
    .join('\n');
}

export function renderFindingList(findings) {
  const groups = groupFindings(findings);
  return Object.entries(groups)
    .map(([tier, list]) => {
      const { tag, title } = TIERS[tier];
      const items = list
        .map(
          (f) => `<li>
  <button type="button" class="finding" data-line="${f.span.start_line}">
    <span class="badge badge-${tier}">${tag}</span>
    <span class="finding-line">L${f.span.start_line}${f.span.end_line > f.span.start_line ? `–${f.span.end_line}` : ''}</span>
    <code class="finding-rule">${escapeHtml(f.rule_id)}</code>
    <span class="finding-message">${escapeHtml(f.message)}</span>
  </button>
  <p class="finding-rationale">${escapeHtml(f.rationale)}</p>
</li>`,
        )
        .join('\n');
      const body = items || '<li class="empty">None.</li>';
      return `<section class="finding-group" aria-label="${title}">
<h3>${title} <span class="count">${list.length}</span></h3>
<ol>${body}</ol>
</section>`;
    })
    .join('\n');
}

export function formatParseErrorStatus(result) {
  const count = result?.parse_errors ?? 0;
  if (count <= 0) {
    return null;
  }
  const span = result.parse_error_span;
  const line = Number.isInteger(span?.start_line) && span.start_line > 0 ? span.start_line : null;
  const col = Number.isInteger(span?.start_col) && span.start_col > 0 ? span.start_col : null;
  if (line !== null && col !== null) {
    return {
      text: `${count} syntax error(s) (first at line ${line}, col ${col}). CodeChisel fails closed and leaves code it cannot parse untouched.`,
      jumpLine: line,
      jumpLabel: `Jump to line ${line}`,
    };
  }
  return {
    text: `${count} syntax error(s). CodeChisel fails closed and leaves code it cannot parse untouched.`,
    jumpLine: null,
    jumpLabel: null,
  };
}

export function formatStats(result, elapsedMs, safeClean) {
  const signed = (n) => (n > 0 ? `−${n}` : n < 0 ? `+${-n}` : '0');
  return [
    ['Findings', String(result.total_findings)],
    ['Safe-fix', String(result.safe_fixable)],
    ['Diagnostic', String(result.diagnostics)],
    ['Lines', safeClean ? signed(result.net_lines_saved) : '—'],
    ['Bytes', safeClean ? signed(result.bytes_saved) : '—'],
    ['Time', `${elapsedMs < 10 ? elapsedMs.toFixed(1) : Math.round(elapsedMs)} ms`],
  ];
}
