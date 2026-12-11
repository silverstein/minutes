#!/usr/bin/env node
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const html = readFileSync(new URL('../tauri/src/index.html', import.meta.url), 'utf8');

function extractBlock(source, needle) {
  const start = source.indexOf(needle);
  assert.notEqual(start, -1, `${needle} must exist`);
  const opening = source.indexOf('{', start);
  let depth = 0;
  for (let index = opening; index < source.length; index += 1) {
    if (source[index] === '{') depth += 1;
    if (source[index] === '}' && --depth === 0) return source.slice(start, index + 1);
  }
  throw new Error(`Unterminated block: ${needle}`);
}

const darkBlock = extractBlock(html, '@media (prefers-color-scheme: dark)');

test('dark native form theming is gated away from macOS', () => {
  assert.match(
    darkBlock,
    /html:not\(\[data-platform="macos"\]\)\s*{\s*color-scheme: dark;/
  );
  assert.ok(
    !darkBlock.includes('html[data-platform="macos"] select.settings-field'),
    'macOS selects must keep their native rendering'
  );
});

test('dark settings selects use solid token colors and a custom non-native arrow', () => {
  const selectBlock = extractBlock(
    darkBlock,
    'html:not([data-platform="macos"]) select.settings-field'
  );
  for (const needle of [
    'appearance: none;',
    '-webkit-appearance: none;',
    'padding-right: 28px;',
    'background-color: var(--bg-elevated);',
    'linear-gradient(var(--neutral-tint), var(--neutral-tint))',
    'var(--text-secondary)',
  ]) {
    assert.ok(selectBlock.includes(needle), needle);
  }
  assert.ok(!/#[0-9a-f]{3,8}\b/i.test(selectBlock), 'select theming must use design tokens');
});

test('dark settings select options keep readable token colors', () => {
  const optionBlock = extractBlock(
    darkBlock,
    'html:not([data-platform="macos"]) select.settings-field option'
  );
  assert.ok(optionBlock.includes('background-color: var(--bg-elevated);'));
  assert.ok(optionBlock.includes('color: var(--text);'));

  const disabledBlock = extractBlock(
    darkBlock,
    'html:not([data-platform="macos"]) select.settings-field option:disabled'
  );
  assert.ok(disabledBlock.includes('color: var(--text-tertiary);'));
});

test('dark forced-colors restores native select dropdown indicator', () => {
  const forcedColorsBlock = extractBlock(darkBlock, '@media (forced-colors: active)');
  const selectReset = extractBlock(
    forcedColorsBlock,
    'html:not([data-platform="macos"]) select.settings-field'
  );
  assert.ok(selectReset.includes('appearance: auto;'));
  assert.ok(selectReset.includes('-webkit-appearance: auto;'));
  assert.ok(selectReset.includes('background-image: none;'));
});
