import type { Metadata } from "next";
import { CopyButton } from "@/components/copy-button";
import { PublicFooter } from "@/components/public-footer";
import { RelatedResources } from "@/components/related-resources";
import { SectionLabel } from "@/components/section-label";
import { resourceArticleSchema } from "@/lib/schema";

export const metadata: Metadata = {
  title: "AI meeting notes with human approval and citations",
  description:
    "How section-owned Live Meeting Docs separate your notes and agenda from citation-backed agent proposals so AI never silently rewrites what your team decided.",
  alternates: {
    canonical: "/resources/ai-meeting-notes-with-human-approval",
  },
};

const LAST_REVIEWED = "2026-12-05";

const sources = [
  { label: "Minutes Meeting Doc store implementation", href: "https://github.com/silverstein/minutes/blob/main/crates/core/src/meeting_doc.rs" },
  { label: "Minutes Rex & doc watch guide", href: "https://github.com/silverstein/minutes/blob/main/docs/integration/rex.md" },
  { label: "Minutes evidence & memory contracts", href: "https://github.com/silverstein/minutes/blob/main/docs/architecture/evidence-memory.md" },
] as const;

const sections = [
  {
    name: "notes",
    owner: "User only",
    rule: "Agents can never write or edit your notes. Mirrored to current-notes.md so post-meeting summarization preserves your wording.",
  },
  {
    name: "agenda",
    owner: "User items · Agent status",
    rule: "You own the wording of every agenda item. Allowlisted agents may only update status (open, covered, skipped) with citations.",
  },
  {
    name: "outline",
    owner: "Allowlisted agents",
    rule: "Live structured summary replaced atomically at a matching optimistic revision with provenance citations.",
  },
  {
    name: "advice",
    owner: "Allowlisted agents",
    rule: "Append-only, expiring copilot cards (e.g., flagging a contradiction against a prior meeting) bounded to 32 cards.",
  },
  {
    name: "questions",
    owner: "Agent proposes · User decides",
    rule: "Open questions require citations and start as proposed until you explicitly accept or dismiss them.",
  },
  {
    name: "decisions",
    owner: "Agent proposes · User decides",
    rule: "Draft decisions never become canonical meeting record until you accept them (`minutes doc accept` or `a` in minutes-tui).",
  },
] as const;

export default function HumanApprovedMeetingNotesPage() {
  return (
    <div className="mx-auto max-w-[980px] px-6 pb-16 pt-10 sm:px-8 sm:pt-14">
      <script
        type="application/ld+json"
        dangerouslySetInnerHTML={{
          __html: JSON.stringify(
            resourceArticleSchema({
              metadata,
              path: "/resources/ai-meeting-notes-with-human-approval",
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
          <a href="/resources/ai-meeting-notes-with-human-approval.md" className="hover:text-[var(--accent)]">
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
          Governance & architecture · Reviewed {LAST_REVIEWED}
        </p>
        <h1 className="mt-4 font-serif text-[40px] leading-[0.98] tracking-[-0.045em] text-[var(--text)] sm:text-[56px]">
          AI meeting notes with human approval and citations
        </h1>
        <p className="mt-5 text-[17px] leading-8 text-[var(--text-secondary)]">
          Silent AI rewrites are worse than no AI notes at all. A joking suggestion, a hypothetical
          tradeoff, or a misattributed speaker turns into a fake &ldquo;decision&rdquo; in your
          archive — and weeks later another agent cites it as fact. Minutes solves this with a
          revisioned, section-owned Live Meeting Doc where agents propose with citations and only
          you decide what enters the record.
        </p>
        <div className="mt-6 flex flex-wrap gap-3">
          <CopyButton label="Watch live meeting doc" cmd="minutes doc watch" />
          <CopyButton label="Add your own note" cmd='minutes doc note "Confirm rollout date"' />
        </div>
      </section>

      <section className="mt-14">
        <SectionLabel label="The six-section ownership contract" />
        <div className="overflow-x-auto rounded-[12px] border border-[color:var(--border)]">
          <table className="w-full min-w-[640px] border-collapse text-[14px]">
            <thead>
              <tr className="bg-[var(--bg-elevated)] text-left">
                <th className="p-4 font-medium text-[var(--text)]">Section</th>
                <th className="p-4 font-medium text-[var(--text)]">Ownership</th>
                <th className="p-4 font-medium text-[var(--text)]">Enforcement rule</th>
              </tr>
            </thead>
            <tbody>
              {sections.map((sec) => (
                <tr key={sec.name} className="border-t border-[color:var(--border)]">
                  <td className="p-4 font-mono text-[13px] text-[var(--accent)]">{sec.name}</td>
                  <td className="p-4 font-medium text-[var(--text)]">{sec.owner}</td>
                  <td className="p-4 leading-6 text-[var(--text-secondary)]">{sec.rule}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>

      <section className="mt-14 max-w-[760px] space-y-5 text-[15px] leading-8 text-[var(--text-secondary)]">
        <SectionLabel label="How citations, allowlists, and tamper checks work" />
        <p>
          Every agent write to a Live Meeting Doc requires three checks enforced in{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">minutes-core</span> before the
          store accepts it:
        </p>
        <ul className="list-disc space-y-2 pl-6">
          <li>
            <strong className="text-[var(--text)]">Explicit grant:</strong> the agent must hold a
            section scope in{" "}
            <span className="font-mono text-[13px] text-[var(--text)]">~/.minutes/agents.allow</span>{" "}
            (such as <span className="font-mono text-[13px] text-[var(--text)]">live_doc.decisions</span>).
          </li>
          <li>
            <strong className="text-[var(--text)]">Mandatory provenance citation:</strong> every
            agent write attaches at least one citation token (for example{" "}
            <span className="font-mono text-[13px] text-[var(--text)]">transcript_final:line-14</span>{" "}
            or <span className="font-mono text-[13px] text-[var(--text)]">meeting_artifact:2026-11-26</span>).
          </li>
          <li>
            <strong className="text-[var(--text)]">Optimistic revision + SHA-256 projection:</strong>{" "}
            Minutes owns the canonical JSON store and projects a read-only{" "}
            <span className="font-mono text-[13px] text-[var(--text)]">meeting-doc.md</span>. Direct
            agent edits to the projected Markdown file are detected by SHA-256 mismatch and
            overwritten on the next projection.
          </li>
        </ul>
        <p>
          When capture stops, <span className="font-mono text-[13px] text-[var(--text)]">minutes doc freeze</span>{" "}
          locks agent sections while keeping your own notes and{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">accept</span> /{" "}
          <span className="font-mono text-[13px] text-[var(--text)]">dismiss</span> actions open so
          you can finish reviewing proposals after the call ends.
        </p>
      </section>

      <section className="mt-14 max-w-[760px]">
        <SectionLabel label="When a different workflow wins" />
        <p className="text-[15px] leading-8 text-[var(--text-secondary)]">
          If you want a zero-friction collaborative team doc where teammates co-edit enhanced notes
          in a hosted web workspace (like Granola or Notion AI), a hosted editor is smoother for
          multi-user editing. Minutes is built for operators and engineers who want inspectable
          local Markdown files where AI proposals stay strictly separated from confirmed decisions.
        </p>
      </section>

      <RelatedResources slug="ai-meeting-notes-with-human-approval" />
      <PublicFooter />
    </div>
  );
}
