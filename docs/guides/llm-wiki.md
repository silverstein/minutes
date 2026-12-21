# Using Minutes as the Spoken-Memory Layer for an LLM Wiki

If you keep a user-owned Markdown knowledge base compiled by coding agents
(Claude Code, Codex, OpenCode, Pi, or an Obsidian vault), Minutes fits into the
**raw-source and verification layer** without trying to own your wiki compiler.

```text
  Calls & Voice Memos
          │
          ▼  (local capture + Whisper/Parakeet + Sortformer/pyannote + DeepFilterNet3)
  ~/meetings/*.md                  ← immutable, schema-versioned raw sources (`minutes schema`)
          │
          ├── minutes room --scoped  ← read-only capability snapshot for untrusted/sandboxed agents
          ├── minutes clip --doubt   ← surgical 3–8 s WAV verification of uncertain high-stakes spans
          │
          ▼  (compiled by Claude Code / Codex / OpenCode / Pi into your wiki)
  ~/wiki/**/*.md                   ← user-owned Markdown knowledge base (entities, decisions, briefs)
          │
          ▼  (deterministic read-only check, zero LLM required)
  minutes consistency --wiki ~/wiki --fail-on-error
```

## 1. Raw Sources Stay Immutable

Minutes writes every meeting and voice memo as plain Markdown with YAML
frontmatter in `~/meetings/` (inspect the exact contract with `minutes schema`).
Your agent reads from `~/meetings/` (or from a capability-bounded
`minutes room --scoped` snapshot that excludes `sensitivity: restricted` and
`capture: none` files) and writes compiled summaries, entity pages, and decision
logs into your own wiki repo.

## 2. Verifiable Citation Formats

When your agent compiles a claim from a meeting into a wiki page, use any of
these deterministic citation formats:

- **Canonical Minutes URI** (recommended):
  `minutes://2026-12-10-product-pricing-sync@14:20#Mat`
- **Obsidian / Wiki link**:
  `[[2026-12-10-product-pricing-sync#14:20]]` or `[[2026-12-10-product-pricing-sync]] @ 14:20`
- **Standard Markdown link**:
  `[Pricing Sync](meetings/2026-12-10-product-pricing-sync.md#t=14:20)`
- **Optional digest pin** (matches `source_revision` from `minutes search`):
  append `rev:<sha256-prefix>` (8+ hex chars) on the same line to catch edits or
  re-transcription drift.
- **Optional explicit speaker annotation**:
  append `#Name` on a `minutes://` URI, `#14:20@Name` on a link fragment, or
  `speaker: Name` on the same line.

Normal non-meeting wiki links like `[[Architecture]]` or `[Roadmap](./roadmap.md)`
are ignored so linting stays quiet on the rest of your vault.

## 3. Verify High-Stakes Claims Against Raw Audio

Before cementing a number, proper name, negation, or commitment into your wiki:

```bash
# Surface acoustically uncertain high-stakes spans and cut only those ~3–8 s WAV clips
minutes clip 2026-12-10-product-pricing-sync --doubt --cut --json

# Or slice an exact timestamp window on demand
minutes clip 2026-12-10-product-pricing-sync 14:15-14:30 --json
```

Only the doubted slices ever need audio inspection — 98% stays local text, 2%
gets waveform-grounded.

## 4. Deterministic Provenance Linting

Run the read-only linter after any agent wiki pass, in a pre-commit hook, or on
a nightly schedule:

```bash
minutes consistency --wiki ~/wiki --fail-on-error
```

The linter checks every meeting citation deterministically (zero LLM calls,
read-only, fail-closed on restricted meetings):

| Kind | Severity | What it catches |
|---|---|---|
| `missing_source` | `error` | Cited meeting does not exist in the authorized corpus (deleted, renamed, or restricted). |
| `timestamp_out_of_range` | `error` | Cited `@MM:SS` exceeds the meeting's actual duration / transcript timeline. |
| `ambiguous_source` | `warning` | Bare filename matches multiple subdirectories; cite a relative path under `meetings_dir`. |
| `revision_drifted` | `warning` | Pinned `rev:<hex>` / `sha256:<hex>` no longer matches the raw meeting file digest. |
| `speaker_mismatch` | `warning` | Explicitly attributed speaker disagrees with high-confidence `speaker_map` attribution in `±15 s`. |
| `quote_not_found` | `warning` | Verbatim `"..."` quote (≥ 20 chars, ≥ 4 words) on a single-citation line does not appear in the transcript window. |
| `decision_superseded` | `warning` | Cited meeting's decision was superseded by a newer meeting in `minutes consistency`. |
| `stale_cited_commitment` | `info` | Cited line references an open commitment flagged stale/overdue by `minutes consistency`. |

Every speaker or quote finding includes the exact `minutes clip <meeting> <start>-<end>`
command so you (or your harness) can re-check the raw audio in one step.
