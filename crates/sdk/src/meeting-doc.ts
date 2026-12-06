// Living War Room (live meeting doc) client for minutes-sdk.
//
// Delegates to the local `minutes doc` CLI via safe `execFile` (argv array,
// never shell interpolation) so every allowlist check (`~/.minutes/agents.allow`),
// optimistic revision check, and `sensitivity: restricted` exclusion stays
// enforced in a single place (`minutes-core`).

import { execFile } from "node:child_process";

export const LIVE_DOC_SECTIONS = [
  "notes",
  "agenda",
  "outline",
  "advice",
  "questions",
  "decisions",
] as const;

export type LiveDocSection = (typeof LIVE_DOC_SECTIONS)[number];

export const LIVE_DOC_AGENT_SECTIONS = [
  "outline",
  "advice",
  "questions",
  "decisions",
] as const;

export type LiveDocAgentSection = (typeof LIVE_DOC_AGENT_SECTIONS)[number];

export interface LiveDocCitation {
  source_kind: string;
  event_id: string;
}

export interface LiveDocProposalItem {
  id: string;
  text: string;
  status: "proposed" | "accepted" | "dismissed" | string;
  proposed_by?: string;
  citations?: LiveDocCitation[];
}

export interface LiveDocAdviceCard {
  id: string;
  text: string;
  author_agent?: string;
  citations?: LiveDocCitation[];
}

export interface LiveMeetingDoc {
  schema_version: number;
  session_id: string;
  title?: string | null;
  revision: number;
  frozen?: boolean;
  notes?: {
    rev: number;
    entries: Array<{ id: string; text: string; elapsed?: string | null }>;
  };
  agenda?: {
    rev: number;
    items: Array<{ id: string; text: string; status: string }>;
  };
  outline?: {
    rev: number;
    body?: string;
    author_agent?: string | null;
    citations?: LiveDocCitation[];
  };
  advice?: {
    rev: number;
    cards: LiveDocAdviceCard[];
  };
  questions?: {
    rev: number;
    items: LiveDocProposalItem[];
  };
  decisions?: {
    rev: number;
    items: LiveDocProposalItem[];
  };
}

export type LiveDocCliRunner = (
  bin: string,
  args: string[],
  options: { timeoutMs: number; env?: NodeJS.ProcessEnv }
) => Promise<{ stdout: string; stderr: string }>;

export interface LiveDocCliOptions {
  /** Path or name of the `minutes` CLI binary. Defaults to `"minutes"`. */
  bin?: string;
  /** Subprocess timeout in milliseconds. Defaults to 15,000 ms. */
  timeoutMs?: number;
  /** Optional environment overrides passed to the child process. */
  env?: NodeJS.ProcessEnv;
  /** Optional runner override for deterministic tests. */
  runner?: LiveDocCliRunner;
}

export interface GetMeetingDocInput {
  section?: LiveDocSection;
  session?: string;
}

export interface PrepMeetingDocInput {
  topic?: string;
  person?: string;
  limit?: number;
  session?: string;
}

export interface ProposeMeetingDocInput {
  section: LiveDocAgentSection;
  expected_rev: number;
  agent: string;
  text: string;
  citations: string[];
  session?: string;
  ttl_secs?: number;
}

const DEFAULT_TIMEOUT_MS = 15_000;
const MAX_CLI_BUFFER_BYTES = 4 * 1024 * 1024;

const defaultRunner: LiveDocCliRunner = (bin, args, options) =>
  new Promise((resolve, reject) => {
    execFile(
      bin,
      args,
      {
        timeout: options.timeoutMs,
        maxBuffer: MAX_CLI_BUFFER_BYTES,
        env: options.env ?? process.env,
        windowsHide: true,
      },
      (error, stdout, stderr) => {
        if (error) {
          const err = new Error(
            (stderr && stderr.trim()) || error.message || "minutes doc command failed"
          ) as Error & { stderr?: string; code?: string | number | null };
          err.stderr = stderr;
          err.code = (error as NodeJS.ErrnoException).code ?? null;
          reject(err);
          return;
        }
        resolve({ stdout, stderr });
      }
    );
  });

function resolveRunner(options?: LiveDocCliOptions): {
  bin: string;
  timeoutMs: number;
  env?: NodeJS.ProcessEnv;
  runner: LiveDocCliRunner;
} {
  const bin =
    typeof options?.bin === "string" && options.bin.trim().length > 0
      ? options.bin.trim()
      : "minutes";
  const timeoutMs =
    typeof options?.timeoutMs === "number" && Number.isFinite(options.timeoutMs)
      ? Math.max(1_000, Math.min(120_000, Math.trunc(options.timeoutMs)))
      : DEFAULT_TIMEOUT_MS;
  return {
    bin,
    timeoutMs,
    env: options?.env,
    runner: options?.runner ?? defaultRunner,
  };
}

function assertCleanToken(value: unknown, field: string): string {
  if (typeof value !== "string" || value.trim().length === 0) {
    throw new Error(`${field} must be a non-empty string`);
  }
  return value.trim();
}

function isNotFoundMessage(message: string): boolean {
  const lower = message.toLowerCase();
  return (
    lower.includes("no active live meeting doc") ||
    lower.includes("meeting doc not found") ||
    lower.includes("not found")
  );
}

/**
 * Read the active live meeting doc (or a single section) as structured JSON.
 * Returns `null` when no active live meeting doc exists.
 */
export async function getMeetingDoc(
  input: GetMeetingDocInput = {},
  options: LiveDocCliOptions = {}
): Promise<LiveMeetingDoc | Record<string, unknown> | null> {
  const args = ["doc", "show", "--format", "json"];
  if (input.section !== undefined) {
    if (!LIVE_DOC_SECTIONS.includes(input.section)) {
      throw new Error(
        `Invalid section "${String(input.section)}"; expected one of ${LIVE_DOC_SECTIONS.join(", ")}`
      );
    }
    args.push("--section", input.section);
  }
  if (typeof input.session === "string" && input.session.trim().length > 0) {
    args.push("--session", input.session.trim());
  }

  const { bin, timeoutMs, env, runner } = resolveRunner(options);
  try {
    const { stdout } = await runner(bin, args, { timeoutMs, env });
    const trimmed = stdout.trim();
    if (!trimmed) {
      return null;
    }
    return JSON.parse(trimmed) as LiveMeetingDoc | Record<string, unknown>;
  } catch (error) {
    const msg = error instanceof Error ? error.message : String(error);
    if (isNotFoundMessage(msg)) {
      return null;
    }
    throw error;
  }
}

/**
 * Seed the active live meeting doc with cited local-memory prep cards
 * (unresolved decision contradictions, open commitments, and prior meetings).
 * Strictly excludes `sensitivity: restricted` meetings in `minutes-core`.
 */
export async function prepMeetingDoc(
  input: PrepMeetingDocInput = {},
  options: LiveDocCliOptions = {}
): Promise<{ output: string }> {
  const rawLimit =
    typeof input.limit === "number" && Number.isFinite(input.limit)
      ? Math.trunc(input.limit)
      : 6;
  const limit = Math.min(20, Math.max(1, rawLimit));

  const args = ["doc", "prep", "--limit", String(limit)];
  if (typeof input.topic === "string" && input.topic.trim().length > 0) {
    args.push("--topic", input.topic.trim());
  }
  if (typeof input.person === "string" && input.person.trim().length > 0) {
    args.push("--person", input.person.trim());
  }
  if (typeof input.session === "string" && input.session.trim().length > 0) {
    args.push("--session", input.session.trim());
  }

  const { bin, timeoutMs, env, runner } = resolveRunner(options);
  const { stdout } = await runner(bin, args, { timeoutMs, env });
  return {
    output: stdout.trim() || "Seeded local-memory prep cards into live meeting doc.",
  };
}

/**
 * Propose a cited outline update, advice card, open question, or draft decision
 * in the active live meeting doc. Gated by `~/.minutes/agents.allow` and
 * optimistic revision checking; never edits user notes or saved meeting markdown.
 */
export async function proposeMeetingDocItem(
  input: ProposeMeetingDocInput,
  options: LiveDocCliOptions = {}
): Promise<{ output: string }> {
  if (!LIVE_DOC_AGENT_SECTIONS.includes(input.section)) {
    throw new Error(
      `Invalid agent section "${String(input.section)}"; expected one of ${LIVE_DOC_AGENT_SECTIONS.join(", ")}`
    );
  }
  if (
    typeof input.expected_rev !== "number" ||
    !Number.isInteger(input.expected_rev) ||
    input.expected_rev < 0
  ) {
    throw new Error("expected_rev must be a non-negative integer");
  }
  const agent = assertCleanToken(input.agent, "agent");
  const text = assertCleanToken(input.text, "text");
  if (!Array.isArray(input.citations)) {
    throw new Error("citations must be a non-empty array of kind:id strings");
  }
  const citations = input.citations
    .map((c) => (typeof c === "string" ? c.trim() : ""))
    .filter((c) => c.length > 0);
  if (citations.length === 0) {
    throw new Error("citations must contain at least one non-empty citation");
  }

  const args = [
    "doc",
    "propose",
    "--section",
    input.section,
    "--expected-rev",
    String(input.expected_rev),
    "--agent",
    agent,
    "--text",
    text,
  ];
  for (const cite of citations) {
    args.push("--cite", cite);
  }
  if (typeof input.session === "string" && input.session.trim().length > 0) {
    args.push("--session", input.session.trim());
  }
  if (input.ttl_secs !== undefined) {
    if (!Number.isInteger(input.ttl_secs) || input.ttl_secs <= 0) {
      throw new Error("ttl_secs must be a positive integer");
    }
    args.push("--ttl", String(input.ttl_secs));
  }

  const { bin, timeoutMs, env, runner } = resolveRunner(options);
  const { stdout } = await runner(bin, args, { timeoutMs, env });
  return {
    output: stdout.trim() || `Proposed update to ${input.section}.`,
  };
}
