import type { Metadata } from "next";
import { CopyButton } from "@/components/copy-button";
import { PublicFooter } from "@/components/public-footer";
import { RelatedResources } from "@/components/related-resources";
import { SectionLabel } from "@/components/section-label";
import { resourceArticleSchema } from "@/lib/schema";

export const metadata: Metadata = {
  title: "Voice AI assistant for meetings and local meeting memory",
  description:
    "How Minutes Voice Live lets you talk directly to your local meeting archive, calendar, and Live Meeting Doc on Gemini 4 Live with explicit cloud consent and host-reviewed agent handoff.",
  alternates: {
    canonical: "/resources/voice-ai-assistant-for-meetings",
  },
};

const LAST_REVIEWED = "2026-12-05";

const sources = [
  { label: "Minutes Voice continuity integration architecture", href: "https://github.com/silverstein/minutes/blob/main/docs/architecture/voice-continuity-integration.md" },
  { label: "Minutes Voice Live protocol & Gemini 4 Live support", href: "https://github.com/silverstein/minutes/blob/main/crates/core/src/voice_live/protocol.rs" },
  { label: "Minutes security & privacy model", href: "https://useminutes.app/security" },
] as const;

const boundaries = [
  {
    layer: "Meeting capture, transcription, and storage",
    where: "On your machine",
    detail: "Recording, local Whisper/Parakeet transcription, and Markdown storage in ~/meetings/ stay local whether Voice Live is enabled or off.",
  },
  {
    layer: "Voice Live conversation (opt-in)",
    where: "Google Gemini Live API",
    detail: "Off by default and gated by explicit first-run consent. While a Voice session is active, your microphone audio and authorized tool answers go to Google's Live API (`gemini-4-live`).",
  },
  {
    layer: "Restricted meetings",
    where: "Excluded",
    detail: "Meetings marked restricted stay excluded from Voice Live lookups and never reach the provider.",
  },
  {
    layer: "Live Meeting Doc writes & local agent handoff",
    where: "Host-reviewed",
    detail: "Voice Live can read your Live Meeting Doc directly, while notes/agenda/decision writes and local coding-agent handoffs (`claude`/`codex`) require explicit host approval before execution.",
  },
] as const;

export default function VoiceAiAssistantForMeetingsPage() {
  return (
    <div className="mx-auto max-w-[980px] px-6 pb-16 pt-10 sm:px-8 sm:pt-14">
      <script
        type="application/ld+json"
        dangerouslySetInnerHTML={{
          __html: JSON.stringify(
            resourceArticleSchema({
              metadata,
              path: "/resources/voice-ai-assistant-for-meetings",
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
          <a href="/resources/voice-ai-assistant-for-meetings.md" className="hover:text-[var(--accent)]">
            .md
          </a>
          <a href="/resources" className="hover:text-[var(--accent)]">
            resources
          </a>
          <a href="/security" className="hover:text-[var(--accent)]">
            security
          </a>
        </div>
      </div>

      <section className="max-w-[800px]">
        <p className="font-mono text-[11px] uppercase tracking-[0.18em] text-[var(--accent)]">
          Voice Live · Reviewed {LAST_REVIEWED}
        </p>
        <h1 className="mt-4 font-serif text-[40px] leading-[0.98] tracking-[-0.045em] text-[var(--text)] sm:text-[56px]">
          Voice AI assistant for meetings and local meeting memory
        </h1>
        <p className="mt-5 text-[17px] leading-8 text-[var(--text-secondary)]">
          Sometimes you do not want to type a prompt before walking into a call — you just want to
          ask out loud, &ldquo;What did Priya and I agree on last week about production
          permissions?&rdquo; Minutes Voice Live connects a low-latency voice session directly to
          your local Markdown meeting corpus, calendar, and Live Meeting Doc while keeping your
          recording pipeline and consent boundaries intact.
        </p>
        <div className="mt-6 flex flex-wrap gap-3">
          <CopyButton label="Start terminal Voice Live" cmd="minutes talk" />
          <a
            href="/#install"
            className="inline-flex h-10 items-center rounded-full border border-[color:var(--border-mid)] px-5 text-[14px] font-medium text-[var(--text)] hover:bg-[var(--bg-hover)]"
          >
            Install Minutes desktop app
          </a>
        </div>
      </section>

      <section className="mt-14 max-w-[760px] space-y-5 text-[15px] leading-8 text-[var(--text-secondary)]">
        <SectionLabel label="What Voice Live does" />
        <ul className="list-disc space-y-3 pl-6">
          <li>
            <strong className="text-[var(--text)]">Gemini 4 Live (`minimal` + async thinking):</strong>{" "}
            defaults to <span className="font-mono text-[13px] text-[var(--text)]">gemini-4-live</span>{" "}
            with <span className="font-mono text-[13px] text-[var(--text)]">thinking_level = &quot;minimal&quot;</span>{" "}
            for fast conversational turns (~0.39s median first audio in smoke checks), or{" "}
            <span className="font-mono text-[13px] text-[var(--text)]">low</span> /{" "}
            <span className="font-mono text-[13px] text-[var(--text)]">medium</span> /{" "}
            <span className="font-mono text-[13px] text-[var(--text)]">high</span> for native
            background reasoning with non-blocking tool execution.
          </li>
          <li>
            <strong className="text-[var(--text)]">Protected Desktop Voice HUD & Settings:</strong>{" "}
            start from the menu bar, app header, or your own global shortcut. The HUD stays
            screen-share protected, opens immediately while Keychain lookup and connection run off
            the main thread, and keeps any startup error visible until you dismiss it.
          </li>
          <li>
            <strong className="text-[var(--text)]">Live Meeting Doc tools:</strong> ask Voice Live
            what is still open on the agenda or have it stage a note, agenda item, or decision
            review against your active Meeting Doc.
          </li>
          <li>
            <strong className="text-[var(--text)]">Reviewed local-agent handoff:</strong> when
            enabled, Voice Live can prepare bounded dialogue and shared evidence for your local
            coding agent (<span className="font-mono text-[13px] text-[var(--text)]">claude</span>{" "}
            or <span className="font-mono text-[13px] text-[var(--text)]">codex</span>) behind an
            exact local approval review. Rejected, expired (120s), or replaced reviews send an
            explicit state update so the voice model never refers to a stale review.
          </li>
        </ul>
      </section>

      <section className="mt-14">
        <SectionLabel label="Exact privacy and data boundaries" />
        <div className="overflow-x-auto rounded-[12px] border border-[color:var(--border)]">
          <table className="w-full min-w-[640px] border-collapse text-[14px]">
            <thead>
              <tr className="bg-[var(--bg-elevated)] text-left">
                <th className="p-4 font-medium text-[var(--text)]">Surface</th>
                <th className="p-4 font-medium text-[var(--text)]">Where data runs</th>
                <th className="p-4 font-medium text-[var(--text)]">Boundary</th>
              </tr>
            </thead>
            <tbody>
              {boundaries.map((row) => (
                <tr key={row.layer} className="border-t border-[color:var(--border)]">
                  <td className="p-4 font-medium text-[var(--text)]">{row.layer}</td>
                  <td className="p-4 font-mono text-[12px] text-[var(--accent)]">{row.where}</td>
                  <td className="p-4 leading-6 text-[var(--text-secondary)]">{row.detail}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>

      <section className="mt-14 max-w-[760px]">
        <SectionLabel label="When a 100% offline stack wins" />
        <p className="text-[15px] leading-8 text-[var(--text-secondary)]">
          Voice Live uses Google&apos;s Gemini Live API for real-time speech-to-speech interaction,
          so it requires an internet connection and your own Gemini API key stored in Keychain or
          environment variables. If your policy forbids sending any voice or tool snippets to a
          cloud LLM, keep Voice Live turned off and use Minutes&apos; local capture + local Whisper
          / Parakeet transcription paired with Ollama or a fully offline local assistant (such as
          Open WebUI or StenoAI) over the same{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">~/meetings/</span> Markdown
          folder.
        </p>
      </section>

      <RelatedResources slug="voice-ai-assistant-for-meetings" />
      <PublicFooter />
    </div>
  );
}
