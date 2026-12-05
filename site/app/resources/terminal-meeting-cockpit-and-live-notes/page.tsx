import type { Metadata } from "next";
import { CopyButton } from "@/components/copy-button";
import { PublicFooter } from "@/components/public-footer";
import { RelatedResources } from "@/components/related-resources";
import { SectionLabel } from "@/components/section-label";
import { resourceArticleSchema } from "@/lib/schema";

export const metadata: Metadata = {
  title: "Terminal meeting cockpit and live meeting notes in the CLI",
  description:
    "How to watch live meeting transcripts, maintain a live Markdown meeting doc, and search past calls in your terminal without coupling UI to audio capture.",
  alternates: {
    canonical: "/resources/terminal-meeting-cockpit-and-live-notes",
  },
};

const LAST_REVIEWED = "2026-12-05";

const sources = [
  { label: "Minutes Terminal Cockpit (Labs)", href: "https://github.com/silverstein/minutes/tree/main/tooling/minutes-tui" },
  { label: "Minutes Rex & workspace rooms", href: "https://github.com/silverstein/minutes/blob/main/docs/integration/rex.md" },
  { label: "vercel-labs/tui", href: "https://github.com/vercel-labs/tui" },
  { label: "Minutes for agents", href: "https://useminutes.app/for-agents" },
] as const;

const modes = [
  {
    surface: "minutes transcript --follow",
    bestFor: "Lightweight single-pane live tail",
    details: "Streams finalized utterances to stdout in any terminal multiplexer (tmux, Rex, Ghostty, WezTerm). Read-only and zero UI dependencies.",
  },
  {
    surface: "minutes room --doc",
    bestFor: "Multi-pane live call + agent workspace",
    details: "Opens a live transcript pane, a live Meeting Doc watch pane (`minutes doc watch`), and your coding agent pane in Rex or herdr without ever typing into the agent.",
  },
  {
    surface: "minutes-tui (Labs)",
    bestFor: "Interactive mouse + keyboard cockpit",
    details: "Built on vercel-labs/tui (Node 24+): live transcript, Braille audio stream, rendered Markdown Meeting Doc, 1-keystroke proposal approval, fuzzy archive search (`/`), Pulse & Commitments (`4`), and `Ctrl+K` command palette.",
  },
] as const;

const faqs = [
  {
    q: "Can a terminal cockpit crash or stall my audio recording?",
    a: "No. In Minutes, capture runs in the desktop app or `minutes live` process with a failure-isolated WAV writer. Terminal views (`minutes transcript --follow`, `minutes doc watch`, and `minutes-tui`) are strictly read/CLI consumers — if a pane freezes or exits, recording continues untouched.",
  },
  {
    q: "Does the terminal cockpit expose restricted meetings?",
    a: "No. `minutes-tui` invokes `minutes list --no-sync` without `--include-restricted`, so restricted meetings stay out of the archive browser.",
  },
  {
    q: "When should I use a different terminal tool or desktop app instead?",
    a: "If you run Linux with PipeWire and want capture bundled directly inside a single Rust/Go TUI, tools like omascribe are purpose-built for that. If you prefer a graphical desktop window with one-click recording and visual Recall, use the Minutes desktop app.",
  },
] as const;

export default function TerminalMeetingCockpitPage() {
  return (
    <div className="mx-auto max-w-[980px] px-6 pb-16 pt-10 sm:px-8 sm:pt-14">
      <script
        type="application/ld+json"
        dangerouslySetInnerHTML={{
          __html: JSON.stringify(
            resourceArticleSchema({
              metadata,
              path: "/resources/terminal-meeting-cockpit-and-live-notes",
              lastReviewed: LAST_REVIEWED,
              sources,
            }),
          ),
        }}
      />
      <div className="mb-10 flex items-center justify-between border-b border-[color:var(--border)] pb-4">
        <a href="/" className="font-mono text-[15px] font-medium text-[var(--text)]">
          minutes
        </a>
        <div className="flex gap-5 text-sm text-[var(--text-secondary)]">
          <a href="/resources/terminal-meeting-cockpit-and-live-notes.md" className="hover:text-[var(--accent)]">
            .md
          </a>
          <a href="/resources" className="hover:text-[var(--accent)]">
            resources
          </a>
          <a href="/for-agents" className="hover:text-[var(--accent)]">
            for agents
          </a>
        </div>
      </div>

      <section className="max-w-[800px]">
        <p className="font-mono text-[11px] uppercase tracking-[0.18em] text-[var(--accent)]">
          Terminal workflow · Reviewed {LAST_REVIEWED}
        </p>
        <h1 className="mt-4 font-serif text-[40px] leading-[0.98] tracking-[-0.045em] text-[var(--text)] sm:text-[56px]">
          Terminal meeting cockpit and live meeting notes in the CLI
        </h1>
        <p className="mt-5 text-[17px] leading-8 text-[var(--text-secondary)]">
          If your day already lives in a terminal alongside Claude Code, Codex, or Rex, switching to
          a heavy browser tab during a call breaks flow. The right terminal meeting setup keeps
          audio capture failure-isolated in the background while giving you live transcripts, a
          rendered Meeting Doc, one-keystroke decision approval, and fuzzy archive search over plain
          local files.
        </p>
        <div className="mt-6 flex flex-wrap gap-3">
          <CopyButton
            label="Run interactive cockpit demo"
            cmd="cd tooling/minutes-tui && npm install && npm run demo"
          />
          <CopyButton label="Open Rex/herdr room" cmd="minutes room --doc" />
        </div>
      </section>

      <section className="mt-12">
        <SectionLabel label="Live cockpit preview" />
        <div className="overflow-hidden rounded-[12px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-3">
          <img
            src="/images/minutes-cockpit-live.png"
            alt="Minutes terminal cockpit showing live speaker-colored transcript, Braille audio stream, live Markdown meeting doc with contradiction alert, agenda meter, and pending agent proposals"
            className="w-full rounded-[8px] border border-[color:var(--border)]"
          />
          <p className="mt-3 px-1 font-mono text-[12px] text-[var(--text-secondary)]">
            minutes-tui (Labs): live transcript + Braille audio stream on the left; live Meeting
            Doc and one-keystroke agent proposals (`a` accept, `d` dismiss) on the right.
          </p>
        </div>
      </section>

      <section className="mt-14">
        <SectionLabel label="Three terminal surfaces in Minutes" />
        <div className="overflow-x-auto rounded-[12px] border border-[color:var(--border)]">
          <table className="w-full min-w-[640px] border-collapse text-[14px]">
            <thead>
              <tr className="bg-[var(--bg-elevated)] text-left">
                <th className="p-4 font-medium text-[var(--text)]">Command / Surface</th>
                <th className="p-4 font-medium text-[var(--text)]">Best for</th>
                <th className="p-4 font-medium text-[var(--text)]">How it works</th>
              </tr>
            </thead>
            <tbody>
              {modes.map((row) => (
                <tr key={row.surface} className="border-t border-[color:var(--border)]">
                  <td className="p-4 font-mono text-[13px] text-[var(--accent)]">{row.surface}</td>
                  <td className="p-4 font-medium text-[var(--text)]">{row.bestFor}</td>
                  <td className="p-4 leading-6 text-[var(--text-secondary)]">{row.details}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>

      <section className="mt-14 max-w-[760px]">
        <SectionLabel label="Why capture stays outside the TUI" />
        <p className="text-[15px] leading-8 text-[var(--text-secondary)]">
          Most DIY terminal notetakers bundle microphone capture, transcription, and UI rendering
          into a single process. If the TUI crashes, resizes badly, or gets closed by accident, you
          lose the recording.
        </p>
        <p className="mt-4 text-[15px] leading-8 text-[var(--text-secondary)]">
          Minutes separates those planes strictly. Audio capture and WAV preservation live in the
          desktop app or <span className="font-mono text-[13px] text-[var(--text)]">minutes live</span>.
          The terminal cockpit reads{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">~/.minutes/live-doc/meeting-doc.json</span>{" "}
          and invokes standard CLI subcommands (
          <span className="font-mono text-[13px] text-[var(--text)]">status</span>,{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">list --no-sync</span>,{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">transcript</span>,{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">doc</span>). Every untrusted
          transcript or document string is stripped of ANSI escapes, control bytes, and Unicode bidi
          overrides before painting a single cell.
        </p>
      </section>

      <section className="mt-12">
        <SectionLabel label="Pulse, talk balance, and commitments" />
        <div className="overflow-hidden rounded-[12px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-3">
          <img
            src="/images/minutes-cockpit-pulse.png"
            alt="Minutes terminal cockpit Pulse and Actions tab showing Braille conversation pace chart, per-speaker talk balance meters, and interactive commitments table"
            className="w-full rounded-[8px] border border-[color:var(--border)]"
          />
          <p className="mt-3 px-1 font-mono text-[12px] text-[var(--text-secondary)]">
            Tab [4] Pulse & Actions: multi-series Braille chart, speaker balance meters, and open
            commitments table from `minutes actions`.
          </p>
        </div>
      </section>

      <section className="mt-14 max-w-[760px]">
        <SectionLabel label="Questions and honest boundaries" />
        <dl className="space-y-6">
          {faqs.map((item) => (
            <div
              key={item.q}
              className="rounded-[10px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5"
            >
              <dt className="text-[16px] font-semibold text-[var(--text)]">{item.q}</dt>
              <dd className="mt-2 text-[15px] leading-7 text-[var(--text-secondary)]">{item.a}</dd>
            </div>
          ))}
        </dl>
      </section>

      <RelatedResources slug="terminal-meeting-cockpit-and-live-notes" />
      <PublicFooter />
    </div>
  );
}
