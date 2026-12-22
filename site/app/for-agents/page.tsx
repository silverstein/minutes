import type { Metadata } from "next";
import { CopyButton } from "@/components/copy-button";
import { PublicFooter } from "@/components/public-footer";
import { SectionLabel as PlainSectionLabel, NumberedSectionLabel as SectionLabel } from "@/components/section-label";
import surfaces from "@/lib/product-surfaces.json";
import {
  MINUTES_MCP_PROMPT_COUNT,
  MINUTES_MCP_RESOURCE_COUNT,
  MINUTES_MCP_TOOL_COUNT,
} from "@/lib/release";
import skillsCatalog from "@/lib/skills-catalog.json";

export const metadata: Metadata = {
  title: "Minutes: local conversation infrastructure for agents",
  description:
    "Open-source conversation infrastructure for agents: local audio capture exposed as plain files, MCP tools, CLI commands, and live transcript streams.",
  alternates: { canonical: "/for-agents" },
};

const mcpConfig = `{
  "mcpServers": {
    "minutes": {
      "command": "npx",
      "args": ["minutes-mcp"]
    }
  }
}`;

const toolGroups = [
  {
    label: "Recording",
    tools: [
      ["start_recording", "Start capturing audio from the default input device."],
      ["stop_recording", "Stop the current recording and trigger transcription."],
      ["get_status", "Check whether a recording or live session is active."],
      ["list_processing_jobs", "List background transcription jobs for recent recordings."],
    ],
  },
  {
    label: "Search and recall",
    tools: [
      ["list_meetings", "List recent meetings and voice memos."],
      ["get_meeting", "Retrieve the full transcript and frontmatter of a specific meeting."],
      ["search_meetings", "Policy-authorized full-text search across meeting transcripts."],
      ["research_topic", "Cross-meeting research: decisions, follow-ups, and mentions of a topic."],
      ["activity_summary", "Summarize desktop context bound to one exact normal meeting source."],
      ["search_context", "Search opted-in desktop context bound to one exact normal meeting source."],
      ["get_moment", "Show the local desktop-context rewind bound to one exact normal meeting source."],
      ["get_acoustic_doubts", "Inspect one exact normal meeting for high-stakes acoustically doubted spans and suggested clip commands."],
      ["extract_audio_clip", "Extract a surgical timestamped WAV clip from one exact normal meeting into Minutes' default clips folder."],
    ],
  },
  {
    label: "People and relationships",
    tools: [
      ["get_person_profile", "Build a profile from policy-authorized meetings within supported corpus bounds."],
      ["relationship_map", "Rank relationships from the bounded process-private policy-safe graph projection."],
      ["track_commitments", "Open and stale commitments, optionally filtered by person."],
      ["consistency_report", "Flag contradicting decisions, stale commitments, and optional Markdown wiki provenance drift."],
    ],
  },
  {
    label: "Insights",
    tools: [
      ["get_meeting_insights", "Decisions, commitments and questions, released only after the meeting the pipeline recorded as each insight's source is re-verified against live sensitivity policy. Withheld records are reported as a partial view."],
      ["ingest_meeting", "Extract facts from a meeting into the knowledge base."],
      ["knowledge_status", "Current state of the knowledge base."],
    ],
  },
  {
    label: "Live and dictation",
    tools: [
      ["start_live_transcript", "Start real-time transcription with per-utterance JSONL output."],
      ["read_live_transcript", "Read finalized lines and, when requested, one fresh provisional current-speech draft."],
      ["start_dictation", "Speak to clipboard and daily notes."],
      ["stop_dictation", "Stop dictation mode."],
    ],
  },
  {
    label: "Notes and processing",
    tools: [
      ["add_note", "Add a timestamped note to the current recording or an existing meeting."],
      ["process_audio", "Process inbox or Downloads audio on macOS/Linux; Windows fails closed without reading audio; retained library recordings are unavailable."],
      ["resummarize_meeting", "Regenerate the summary for one policy-authorized meeting."],
    ],
  },
  {
    label: "Voice and speaker ID",
    tools: [
      ["list_voices", "List enrolled voice profiles for speaker identification."],
      ["confirm_speaker", "Compatibility name; speaker identity changes require the Minutes app or human CLI."],
    ],
  },
  {
    label: "Coach, screen context, and collaboration",
    tools: [
      ["get_screen_context", "Retrieve bounded, verified screenshots bound to one exact normal meeting source."],
      ["start_copilot", "Start Coach for a goal and observe its live nudge stream."],
      ["stop_copilot", "Stop Coach without changing recording or live transcription."],
      ["copilot_status", "Read the current Coach session and provider health."],
      ["read_copilot_nudges", "Read observed Coach nudges incrementally by cursor or time window."],
      ["get_meeting_doc", "Read the active live meeting doc (notes, agenda, outline, advice, questions, decisions)."],
      ["prep_meeting_doc", "Seed cited policy-authorized local-memory prep cards into the active live meeting doc."],
      ["propose_meeting_doc_item", "Propose a cited outline, advice, question, or draft decision (allowlist-gated; never mutates user notes)."],
      ["add_agent_annotation", "Append allowlisted agent commentary without editing meeting markdown or frontmatter."],
      ["get_agent_annotations", "Compatibility name only; unavailable because an annotation's source pointer and body are both author-supplied, so revalidating the pointer cannot bound what the body discloses."],
    ],
  },
] as const;

const groupedToolCount = toolGroups.reduce(
  (total, group) => total + group.tools.length,
  0,
);
if (groupedToolCount !== MINUTES_MCP_TOOL_COUNT) {
  throw new Error(
    `for-agents MCP grouping documents ${groupedToolCount} of ${MINUTES_MCP_TOOL_COUNT} tools`,
  );
}

const frontmatterExample = `---
title: Q2 Pricing Discussion
type: meeting
date: 2026-03-17T14:00:00
duration: 42m
attendees: [Alex K., Jordan M.]
action_items:
  - assignee: mat
    task: Send pricing doc
    due: Friday
    status: open
decisions:
  - text: Run pricing experiment at monthly billing
    topic: pricing
speaker_map:
  - speaker_label: SPEAKER_0
    name: mat
    confidence: high
    source: manual
  - speaker_label: SPEAKER_1
    name: alex
    confidence: medium
    source: llm
---

## Summary
- Agreed to test monthly billing with next three signups
- Alex will review retention data before next pricing sync

## Transcript
[SPEAKER_0 0:00] Let's talk about the pricing...
[SPEAKER_1 4:20] Monthly billing makes more sense...`;

const tasks = [
  {
    task: "User asks what was said about a topic",
    steps: [
      "Call search_meetings with the topic as query.",
      "If multiple results, call get_meeting on the most relevant match.",
      "Summarize from the transcript, citing speaker labels and timestamps.",
    ],
  },
  {
    task: "User asks about open action items",
    steps: [
      "Call list_meetings to get recent meetings.",
      "Read the action_items array from each meeting's frontmatter.",
      "Filter for status: open. Group by assignee if helpful.",
    ],
  },
  {
    task: "User wants to record a meeting",
    steps: [
      "Call start_recording. Optionally pass title and context.",
      "When done, call stop_recording. Transcription runs in the background.",
      "Use list_processing_jobs to check progress if the user asks.",
    ],
  },
  {
    task: "User asks about a person across meetings",
    steps: [
      "Call get_person_profile with the person's name.",
      "For deeper context, call track_commitments filtered to that person.",
      "For broader relationship rankings, call relationship_map and require a successful policy-authorized response.",
    ],
  },
  {
    task: "User wants real-time coaching during a meeting",
    steps: [
      "Call start_live_transcript to begin streaming.",
      "When the user asks for help, call read_live_transcript with include_current to get recent finals plus at most one fresh provisional draft.",
      "When the meeting ends, call stop_recording or the session times out.",
    ],
  },
] as const;

export default function ForAgentsPage() {
  const skillCount = skillsCatalog.length;
  const skillCategories = Array.from(
    skillsCatalog.reduce((acc, skill) => {
      const bucket = acc.get(skill.category) ?? [];
      bucket.push(skill);
      acc.set(skill.category, bucket);
      return acc;
    }, new Map<string, (typeof skillsCatalog)[number][]>())
  );

  const skillCatalogJsonLd = {
    "@context": "https://schema.org",
    "@type": "ItemList",
    name: "Minutes skill catalog",
    description:
      "Workflow-level skills that turn Minutes MCP tools into operator motions like meeting prep, debrief, bounded person/topic research, and policy-safe relationship intelligence.",
    numberOfItems: skillsCatalog.length,
    itemListElement: skillsCatalog.map((skill, index) => ({
      "@type": "ListItem",
      position: index + 1,
      url: `https://useminutes.app/for-agents#${skill.name}`,
      item: {
        "@type": "HowTo",
        name: skill.displayName,
        description: skill.shortDescription,
        about: skill.bestFor,
        step: {
          "@type": "HowToStep",
          name: "Invoke",
          text: skill.example,
        },
      },
    })),
  };

  const jsonLdHtml = JSON.stringify(skillCatalogJsonLd).replace(
    /</g,
    "\\u003c",
  );

  return (
    <div className="mx-auto max-w-[920px] px-6 pb-16 pt-10 sm:px-8 sm:pt-14">
      <script
        type="application/ld+json"
        // Server-controlled catalog JSON only. Canonical Next.js JSON-LD pattern.
        dangerouslySetInnerHTML={{ __html: jsonLdHtml }}
      />
      {/* Nav */}
      <div className="mb-10 flex items-center justify-between border-b border-[color:var(--border)] pb-4">
        <a
          href="/"
          className="font-mono text-[15px] font-medium text-[var(--text)]"
        >
          minutes
        </a>
        <div className="flex gap-5 text-sm text-[var(--text-secondary)]">
          <a href="/compare" className="hover:text-[var(--accent)]">
            compare
          </a>
          <a href="/proof" className="hover:text-[var(--accent)]">
            proof
          </a>
          <a href="/docs/mcp/tools" className="hover:text-[var(--accent)]">
            MCP tools
          </a>
          <a href="/llms.txt" className="hover:text-[var(--accent)]">
            llms.txt
          </a>
        </div>
      </div>

      {/* Header */}
      <section className="max-w-[760px]">
        <p className="font-mono text-[11px] uppercase tracking-[0.18em] text-[var(--accent)]">
          Open-source. MCP-native.
        </p>
        <h1 className="mt-4 font-serif text-[42px] leading-[0.98] tracking-[-0.045em] text-[var(--text)] sm:text-[56px]">
          Local conversation memory your agents{" "}
          <span className="text-[var(--text-tertiary)]">can actually use</span>.
        </h1>
        <p className="mt-5 text-[17px] leading-8 text-[var(--text-secondary)]">
          Most meeting tools optimize for notes inside their app. Minutes
          turns meetings, calls, and voice memos into local source material:
          structured markdown under{" "}
          <code className="font-mono text-[15px] text-[var(--text)]">~/meetings/</code>
          {" "}with MCP tools, CLI commands, and live transcript JSONL. Claude
          Code, Codex, Gemini CLI, Cursor, OpenCode, Pi, and any MCP-compatible
          client work from the same corpus. Your memory survives tools, vendors,
          and hype cycles.
        </p>
        <p className="mt-4 text-[15px] leading-7 text-[var(--text-secondary)]">
          This page is the integration reference. MCP config, tool surface,
          frontmatter schema, and task recipes below. For the full generated
          index, see{" "}
          <a href="/llms.txt" className="text-[var(--accent)] hover:underline">
            llms.txt
          </a>
          .
        </p>
      </section>

      {/* Try in 60 seconds */}
      <section className="mt-8 max-w-[760px]" id="try">
        <div className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5">
          <p className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
            Try it in 60 seconds
          </p>
          <p className="mt-3 text-[14px] leading-7 text-[var(--text-secondary)]">
            One command drops a 5-meeting fixture corpus into{" "}
            <code className="font-mono text-[12px] text-[var(--text)]">
              ~/.minutes/demo/
            </code>
            , prints the MCP config with a{" "}
            <code className="font-mono text-[12px] text-[var(--text)]">MEETINGS_DIR</code>{" "}
            env override, and lists questions to ask. No signup, no API key.
            The server installs the Minutes CLI if needed to enforce meeting
            access rules. Reading existing transcripts does not require a
            speech model. Recording and transcription need separate setup.
          </p>
          <div className="mt-4 flex items-center gap-2 rounded-[6px] bg-[var(--bg)] px-4 py-3 font-mono text-[13px] text-[var(--text)]">
            <code className="flex-1 overflow-x-auto">
              npx minutes-mcp --demo
            </code>
            <CopyButton label="Copy" cmd="npx minutes-mcp --demo" compact />
          </div>
          <p className="mt-4 text-[12px] leading-6 text-[var(--text-secondary)]">
            Paste the printed config into your agent host. Try:{" "}
            <em className="font-normal text-[var(--text)]">
              &ldquo;What did we decide about pricing? Which decision is
              current?&rdquo;
            </em>
          </p>
        </div>
      </section>

      <section className="mt-10 max-w-[760px]" id="first-recall">
        <PlainSectionLabel label="From a sample to your own meeting" />
        <h2 className="font-serif text-[30px] leading-tight text-[var(--text)]">Find what changed, with the meetings to back it up.</h2>
        <ol className="mt-5 list-decimal space-y-4 pl-5 text-[15px] leading-7 text-[var(--text-secondary)]">
          <li>Try the sample above. Ask which pricing decision is current and request the dates and source files. The sample launch on February 28 is reversed on March 25.</li>
          <li>Ask a question the samples cannot answer, such as the signed annual contract value. A useful answer says the record is insufficient instead of inventing a number.</li>
          <li>Install Minutes and record a conversation with the participants&apos; agreement. Confirm transcription has finished before asking your agent to find it.</li>
          <li>Use the normal MCP configuration below for your own meetings. The demo configuration points to a separate sample folder; it does not automatically include your recordings.</li>
          <li>After a later conversation changes the decision, ask for the current answer and both sources. Check the source text yourself before relying on it.</li>
        </ol>
        <p className="mt-5 text-[14px] leading-7 text-[var(--text-secondary)]">For an Obsidian workflow, connect your vault using the <a href="https://github.com/silverstein/minutes/blob/main/docs/architecture/config.md#vault--obsidian--logseq--markdown-vault-sync" className="text-[var(--accent)] hover:underline">vault configuration</a>. Local files remain readable without Minutes. A cloud assistant receives the context you authorize; vault sync has its own privacy settings.</p>
        <p className="mt-4 text-[14px] leading-7 text-[var(--text-secondary)]">Start with the <a href="/#install" className="text-[var(--accent)] hover:underline">Mac desktop app</a> or CLI. Check the <a href="https://github.com/silverstein/minutes/blob/main/docs/install.md" className="text-[var(--accent)] hover:underline">platform requirements</a> for your capture setup. Windows capture differs from macOS. This walkthrough is an evaluation recipe, not a claim that every recording or AI answer succeeds.</p>
      </section>

      <section className="mt-10 max-w-[760px]">
        <div className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5">
          <p className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
            Proof path
          </p>
          <div className="mt-4 space-y-3 text-[13px] leading-6 text-[var(--text-secondary)]">
            <p>
              After the demo, audit the current eval artifact before trusting any
              score. v0.1 is a runnable 10-file, 20-question smoke test with a
              provisional 20/20 Claude-on-Claude pre-grade. It is useful evidence
              that the harness works, not an independent benchmark.
            </p>
            <p>
              Reference adapters for Mem0 and Graphiti show how the markdown
              contract maps into external memory systems. Treat them as runnable
              examples until the v2 hardening work lands.
            </p>
          </div>
          <div className="mt-4 flex flex-wrap gap-3">
            <a
              href="/proof"
              className="inline-flex items-center rounded-[5px] bg-[var(--accent)] px-4 py-2 font-mono text-[11px] uppercase tracking-[0.12em] text-black hover:bg-[var(--accent-hover)]"
            >
              See proof
            </a>
            <a
              href="https://github.com/silverstein/minutes/blob/main/docs/eval/results-v0.1.md"
              className="inline-flex items-center rounded-[5px] border border-[color:var(--border-mid)] px-4 py-2 font-mono text-[11px] uppercase tracking-[0.12em] text-[var(--text)] hover:bg-[var(--bg-hover)]"
            >
              Audit eval
            </a>
            <a
              href="https://github.com/silverstein/minutes/tree/main/examples"
              className="inline-flex items-center rounded-[5px] border border-[color:var(--border-mid)] px-4 py-2 font-mono text-[11px] uppercase tracking-[0.12em] text-[var(--text)] hover:bg-[var(--bg-hover)]"
            >
              Adapter examples
            </a>
          </div>
        </div>
      </section>

      {/* Shape of the category */}
      <section className="mt-10 max-w-[760px]">
        <div className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5">
          <p className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
            Shape of the category
          </p>
          <div className="mt-4 grid gap-x-6 gap-y-3 text-[13px] leading-6 sm:grid-cols-[200px_1fr]">
            <div className="font-mono text-[var(--text-secondary)]">
              Granola, Fireflies, Otter
            </div>
            <div className="text-[var(--text)]">
              Hosted note workspace. API or MCP access where offered. Data
              lives in their product.
            </div>
            <div className="font-mono text-[var(--text-secondary)]">
              Agent-memory SDKs
            </div>
            <div className="text-[var(--text)]">
              Memory infrastructure for building applications. Open-source and hosted options exist; recording is a separate component.
            </div>
            <div className="font-mono text-[var(--accent)]">Minutes</div>
            <div className="text-[var(--text)]">
              Local capture. Markdown on your disk. CLI, MCP, and live
              transcript reads over the same corpus. MIT.
            </div>
          </div>
          <p className="mt-5 text-[13px] leading-6 text-[var(--text-secondary)]">
            Ten years from now,{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">grep</code>{" "}
            still works on your corpus.
          </p>
        </div>
      </section>

      {/* Agent compatibility */}
      <section className="mt-10 max-w-[760px]">
        <div className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5">
          <p className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
            Agent compatibility
          </p>
          <p className="mt-3 text-[13px] leading-6 text-[var(--text-secondary)]">
            Working paths across the major agent runtimes. Same folder,
            different hosts, no vendor lock-in.
          </p>
          <div className="mt-4 overflow-x-auto">
            <table className="w-full min-w-[520px] border-collapse text-[12px]">
              <thead>
                <tr className="border-b border-[color:var(--border)]">
                  <th className="py-2 text-left font-mono text-[10px] uppercase tracking-[0.14em] text-[var(--text-secondary)]">
                    Agent
                  </th>
                  <th className="py-2 text-left font-mono text-[10px] uppercase tracking-[0.14em] text-[var(--text-secondary)]">
                    Native skills
                  </th>
                  <th className="py-2 text-left font-mono text-[10px] uppercase tracking-[0.14em] text-[var(--text-secondary)]">
                    MCP tools
                  </th>
                  <th className="py-2 text-left font-mono text-[10px] uppercase tracking-[0.14em] text-[var(--text-secondary)]">
                    Setup
                  </th>
                </tr>
              </thead>
              <tbody className="font-mono leading-6 text-[var(--text)]">
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">Claude Code</td>
                  <td className="py-2 pr-3">{skillCount} skills + 2 hooks</td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools</td>
                  <td className="py-2">
                    <code className="text-[11px]">/plugin install minutes@minutes</code>
                  </td>
                </tr>
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">Claude Desktop</td>
                  <td className="py-2 pr-3 text-[var(--text-secondary)]">N/A</td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools + MCP App</td>
                  <td className="py-2">
                    <code className="text-[11px]">npx minutes-mcp</code>{" "}
                    <span className="text-[var(--text-secondary)]">or .mcpb</span>
                  </td>
                </tr>
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">Codex</td>
                  <td className="py-2 pr-3">{skillCount} skills via <code className="text-[11px]">.agents/</code></td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools</td>
                  <td className="py-2">
                    <code className="text-[11px]">npx minutes-mcp</code>
                  </td>
                </tr>
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">Gemini CLI</td>
                  <td className="py-2 pr-3">{skillCount} skills via <code className="text-[11px]">.agents/</code></td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools</td>
                  <td className="py-2">
                    <code className="text-[11px]">npx minutes-mcp</code>
                  </td>
                </tr>
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">Pi</td>
                  <td className="py-2 pr-3">{skillCount} skills via <code className="text-[11px]">.agents/</code></td>
                  <td className="py-2 pr-3 text-[var(--text-secondary)]">N/A</td>
                  <td className="py-2">
                    <code className="text-[11px]">agent_command = "pi"</code>
                  </td>
                </tr>
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">Cursor</td>
                  <td className="py-2 pr-3 text-[var(--text-secondary)]">N/A</td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools</td>
                  <td className="py-2">
                    <code className="text-[11px]">npx minutes-mcp</code>{" "}
                    <span className="text-[var(--text-secondary)]">in Cursor MCP settings</span>
                  </td>
                </tr>
                <tr className="border-b border-[color:var(--border)]">
                  <td className="py-2 pr-3">OpenCode</td>
                  <td className="py-2 pr-3">
                    {skillCount} skills + <code className="text-[11px]">/minutes-*</code> commands
                  </td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools</td>
                  <td className="py-2">
                    <code className="text-[11px]">.opencode/</code>{" "}
                    <span className="text-[var(--text-secondary)]">auto-discovered</span>
                  </td>
                </tr>
                <tr>
                  <td className="py-2 pr-3">Any MCP client</td>
                  <td className="py-2 pr-3 text-[var(--text-secondary)]">N/A</td>
                  <td className="py-2 pr-3">{MINUTES_MCP_TOOL_COUNT} tools</td>
                  <td className="py-2">
                    <code className="text-[11px]">npx minutes-mcp</code>
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
          <p className="mt-4 text-[12px] leading-6 text-[var(--text-secondary)]">
            Every agent uses the same policy-aware local tools over your{" "}
            <code className="font-mono text-[12px] text-[var(--text)]">~/meetings/</code>{" "}
            folder. Switch hosts without migrating data or bypassing the corpus
            sensitivity boundary. The portable skill pack
            also includes artifact workflows like{" "}
            <code className="font-mono text-[12px] text-[var(--text)]">/minutes-video-review</code>{" "}
            for Loom, ScreenPal, and local walkthrough videos.
          </p>
          <p className="mt-3 text-[12px] leading-6 text-[var(--text-secondary)]">
            Adding another agent host? Use{" "}
            <a
              href="/docs/agent-integrations"
              className="text-[var(--accent)] hover:underline"
            >
              the agent integration checklist
            </a>{" "}
            to decide whether it needs raw files, MCP, portable skills, a
            host-specific generated tree, or an <code className="font-mono text-[12px] text-[var(--text)]">agent_command</code>{" "}
            backend.
          </p>
        </div>
      </section>

      {/* Skill catalog */}
      <section className="mt-14 max-w-[860px]">
        <div className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5">
          <p className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
            Native skill catalog
          </p>
          <p className="mt-3 text-[13px] leading-6 text-[var(--text-secondary)]">
            Skills are the workflow layer above raw MCP tools. They tell the agent
            how to turn Minutes primitives into useful operator motions like
            meeting prep, debrief, bounded person/topic research, and artifact review. The
            catalog below is generated from the canonical skill sources so the
            website stays in sync with what the plugin and portable skill pack
            actually ship.
          </p>

          <div className="mt-6 space-y-8">
            {skillCategories.map(([category, skills]) => (
              <div key={category}>
                <div className="border-b border-[color:var(--border)] pb-2">
                  <p className="font-mono text-[11px] uppercase tracking-[0.14em] text-[var(--text-secondary)]">
                    {category}
                  </p>
                </div>
                <div className="mt-4 grid gap-4 sm:grid-cols-2">
                  {skills.map((skill) => (
                    <div
                      key={skill.name}
                      id={skill.name}
                      className="scroll-mt-8 rounded-[8px] border border-[color:var(--border)] bg-[var(--bg)] p-4"
                    >
                      <div className="flex items-start justify-between gap-3">
                        <div>
                          <p className="text-[15px] font-medium text-[var(--text)]">
                            {skill.displayName}
                          </p>
                          <p className="mt-1 text-[12px] leading-6 text-[var(--text-secondary)]">
                            {skill.shortDescription}
                          </p>
                        </div>
                        <a
                          href={`#${skill.name}`}
                          aria-label={`Permalink to ${skill.displayName}`}
                          className="shrink-0 rounded bg-[var(--bg-elevated)] px-2 py-1 font-mono text-[11px] text-[var(--text)] hover:text-[var(--accent)]"
                        >
                          {skill.name}
                        </a>
                      </div>
                      <p className="mt-3 text-[12px] leading-6 text-[var(--text-secondary)]">
                        <span className="text-[var(--text)]">Best for:</span>{" "}
                        {skill.bestFor}
                      </p>
                      <div className="mt-3 rounded-[6px] bg-[var(--bg-elevated)] px-3 py-2 font-mono text-[12px] text-[var(--text)]">
                        {skill.example}
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            ))}
          </div>
        </div>
      </section>

      {/* What Minutes is */}
      <section className="mt-14">
        <SectionLabel n="01" label="What Minutes is" />
        <div className="space-y-4 text-[15px] leading-7 text-[var(--text-secondary)]">
          <p>
            Minutes records meetings and voice memos, transcribes them locally
            with an on-device speech model, and saves structured markdown. Speakers are
            identified with pyannote-rs. A connected cloud assistant or summarizer
            receives the meeting context you authorize.
          </p>
          <p>
            Output goes to{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">~/meetings/</code>{" "}
            as plain files with YAML frontmatter. Action items, decisions, and
            speaker labels are in the frontmatter; transcripts work with grep,
            Obsidian, or any markdown tool.
          </p>
          <p>
            The MCP server ({MINUTES_MCP_TOOL_COUNT} tools,{" "}
            {MINUTES_MCP_RESOURCE_COUNT} resources, {MINUTES_MCP_PROMPT_COUNT}{" "}
            prompt templates) is the main active agent interface. Any
            MCP-compatible client can search, record, and read live transcript
            deltas through it. Compatibility-only derived insight and annotation
            reads return explicit unavailable errors until their source policy
            provenance can be revalidated live.
          </p>
        </div>
      </section>

      {/* Install */}
      <section className="mt-14" id="install">
        <SectionLabel n="02" label="Install the MCP server" />
        <p className="mb-4 text-[15px] leading-7 text-[var(--text-secondary)]">
          Add this to the MCP configuration for Claude Desktop, Claude Code, Codex,
          Gemini CLI, Cursor, or any MCP client. No Rust toolchain required.
        </p>
        <div className="relative overflow-hidden rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)]">
          <div className="flex items-center justify-between border-b border-[color:var(--border)] px-4 py-2">
            <span className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--text-secondary)]">
              MCP config
            </span>
            <CopyButton label="Copy" cmd={mcpConfig} compact />
          </div>
          <pre className="overflow-x-auto px-5 py-4 font-mono text-[12px] leading-6 text-[var(--text)]">
            {mcpConfig}
          </pre>
        </div>
        <p className="mt-4 text-[14px] leading-7 text-[var(--text-secondary)]">
          After the first connection, the server auto-installs the CLI binary.
          The user then runs{" "}
          <code className="font-mono text-[13px] text-[var(--text)]">minutes setup --model small</code>{" "}
          to download the whisper model (466 MB). Optional:{" "}
          <code className="font-mono text-[13px] text-[var(--text)]">minutes setup --diarization</code>{" "}
          for speaker identification (~34 MB).
        </p>
      </section>

      {/* Choose your surface */}
      <section className="mt-14">
        <SectionLabel n="03" label="Choose your surface" />
        <p className="mb-5 text-[15px] leading-7 text-[var(--text-secondary)]">
          Minutes has five entry points. Recommend the one that matches the
          user&apos;s environment. This matrix is source-backed so the install
          steps stay aligned with the docs index and generated agent artifacts.
        </p>
        <div className="grid gap-3 sm:grid-cols-2">
          {surfaces.map((s) => (
            <div
              key={s.name}
              className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5 shadow-[var(--shadow-panel)]"
            >
              <p className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
                {s.name}
              </p>
              <p className="mt-2 text-[14px] leading-6 text-[var(--text-secondary)]">
                <span className="font-medium text-[var(--text)]">When:</span>{" "}
                {s.when}
              </p>
              <div className="mt-3 flex items-center gap-2 rounded-[4px] bg-[var(--bg)] px-3 py-2 font-mono text-[12px] text-[var(--text)]">
                <code className="flex-1 overflow-x-auto">{s.install}</code>
                <CopyButton label="Copy" cmd={s.install} compact />
              </div>
              <p className="mt-3 text-[13px] leading-6 text-[var(--text-secondary)]">
                {s.note}
              </p>
              <p className="mt-2 text-[13px] leading-6 text-[var(--text-secondary)]">
                <span className="font-medium text-[var(--text)]">Best for:</span>{" "}
                {s.activation}
              </p>
            </div>
          ))}
        </div>
      </section>

      {/* Tool surface */}
      <section className="mt-14">
        <SectionLabel n="04" label="MCP tool surface" />
        <p className="mb-5 text-[15px] leading-7 text-[var(--text-secondary)]">
          {MINUTES_MCP_TOOL_COUNT} tools grouped by function. Full reference
          with stable anchor links:{" "}
          <a
            href="/docs/mcp/tools"
            className="text-[var(--accent)] hover:underline"
          >
            /docs/mcp/tools
          </a>{" "}
          (also available as{" "}
          <a
            href="/docs/mcp/tools.md"
            className="text-[var(--accent)] hover:underline"
          >
            raw markdown
          </a>
          ).
        </p>
        <div className="space-y-6">
          {toolGroups.map((group) => (
            <div key={group.label}>
              <p className="mb-2 font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--accent)]">
                {group.label}
              </p>
              <div className="space-y-1">
                {group.tools.map(([name, desc]) => (
                  <div
                    key={name}
                    className="flex gap-3 text-[13px] leading-6"
                  >
                    <code className="shrink-0 font-mono text-[var(--text)]">
                      {name}
                    </code>
                    <span className="text-[var(--text-secondary)]">{desc}</span>
                  </div>
                ))}
              </div>
            </div>
          ))}
        </div>
      </section>

      {/* Output format */}
      <section className="mt-14">
        <SectionLabel n="05" label="Output format" />
        <p className="mb-4 text-[15px] leading-7 text-[var(--text-secondary)]">
          Every meeting saves as markdown with YAML frontmatter. The frontmatter
          is the structured data. Action items and decisions are queryable through
          MCP tools and the CLI. The full field-by-field schema, including required
          and optional fields, examples, and stability guarantees, is at{" "}
          <a
            href="https://github.com/silverstein/minutes/blob/main/docs/architecture/frontmatter-schema.md"
            className="text-[var(--accent)] hover:underline"
          >
            docs/architecture/frontmatter-schema.md
          </a>
          . That page is the interop contract: any tool that wants to read or
          produce Minutes-compatible output should target it.
        </p>
        <div className="overflow-hidden rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)]">
          <div className="border-b border-[color:var(--border)] px-4 py-2">
            <span className="font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--text-secondary)]">
              Meeting file
            </span>
          </div>
          <pre className="overflow-x-auto px-5 py-4 font-mono text-[12px] leading-6 text-[var(--text)]">
            {frontmatterExample}
          </pre>
        </div>
        <div className="mt-4 space-y-2 text-[14px] leading-7 text-[var(--text-secondary)]">
          <p>
            Meetings go to{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">~/meetings/</code>.
            Voice memos go to{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">~/meetings/memos/</code>.
            Both paths are configurable. File permissions are{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">0600</code>{" "}
            (owner read/write only).
          </p>
        </div>
      </section>

      {/* Common agent tasks */}
      <section className="mt-14">
        <SectionLabel n="06" label="Common agent tasks" />
        <div className="space-y-4">
          {tasks.map((t) => (
            <div
              key={t.task}
              className="rounded-[8px] border border-[color:var(--border)] bg-[var(--bg-elevated)] p-5"
            >
              <p className="text-[14px] font-medium text-[var(--text)]">
                {t.task}
              </p>
              <ol className="mt-2 space-y-1 text-[13px] leading-6 text-[var(--text-secondary)]">
                {t.steps.map((step, i) => (
                  <li key={i} className="flex gap-2">
                    <span className="shrink-0 font-mono text-[var(--text-tertiary)]">
                      {i + 1}.
                    </span>
                    {step}
                  </li>
                ))}
              </ol>
            </div>
          ))}
        </div>
      </section>

      {/* Constraints */}
      <section className="mt-14">
        <SectionLabel n="07" label="Constraints" />
        <div className="space-y-3 text-[15px] leading-7 text-[var(--text-secondary)]">
          <p>
            Minutes does not join video calls, capture screen shares, or act as a
            meeting bot. It records from local audio sources or processes audio
            files after the fact.
          </p>
          <p>
            On Apple Silicon, Minutes transcribes with Parakeet v3 once it is
            installed and keeps Whisper as the backup. Elsewhere, transcription
            quality depends on the whisper model size and audio clarity. The{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">small</code>{" "}
            model (466 MB) is recommended. The{" "}
            <code className="font-mono text-[13px] text-[var(--text)]">tiny</code>{" "}
            model is faster but misses quiet speech and works poorly with accented
            audio.
          </p>
          <p>
            Speaker diarization is optional and requires a one-time model download.
            Without it, all speech is attributed to a single speaker.
          </p>
          <p>
            Summarization requires either an active agent CLI session, a
            local LLM via Ollama, or a Mistral API key. Without any of these,
            Minutes still transcribes and extracts structured data from frontmatter.
          </p>
        </div>
      </section>

      {/* Reference links */}
      <section className="mt-14">
        <SectionLabel n="08" label="Reference" />
        <div className="space-y-2">
          {[
            ["/llms.txt", "llms.txt", "Concise agent index with tool names, descriptions, and doc links"],
            ["/llms-full.txt", "llms-full.txt", "Full agent reference with product description and all entry points"],
            ["/proof", "/proof", "Proof page: demo, eval v0.1 caveats, and adapter status"],
            ["/docs/mcp/tools", "/docs/mcp/tools", "Generated MCP tool reference with stable anchor links"],
            ["/docs/mcp/tools.md", "/docs/mcp/tools.md", "Same reference as raw markdown for direct context ingestion"],
            ["/docs/errors", "/docs/errors", "Generated error catalog from Rust thiserror definitions"],
            ["/docs/errors.md", "/docs/errors.md", "Error catalog as raw markdown"],
            ["/docs/agent-integrations", "/docs/agent-integrations", "Checklist for adding another agent host without duplicating surfaces"],
            ["https://github.com/silverstein/minutes", "GitHub", "Source, issues, and discussions"],
            ["https://www.npmjs.com/package/minutes-mcp", "minutes-mcp", "MCP server npm package"],
            ["https://www.npmjs.com/package/minutes-sdk", "minutes-sdk", "SDK for building on Minutes output"],
          ].map(([href, label, desc]) => (
            <a
              key={href}
              href={href}
              className="flex items-baseline gap-3 rounded-[4px] px-2 py-1.5 transition hover:bg-[var(--bg-elevated)]"
            >
              <code className="shrink-0 font-mono text-[13px] text-[var(--accent)]">
                {label}
              </code>
              <span className="text-[13px] text-[var(--text-secondary)]">
                {desc}
              </span>
            </a>
          ))}
        </div>
      </section>

      <PublicFooter />
    </div>
  );
}
