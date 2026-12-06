// Zero-dependency tool definitions for wiring Minutes conversation memory into
// Vercel AI SDK, Vercel Eve, or any JSON-Schema function-calling agent runtime.
//
// Security invariant: `includeRestricted` is bound at host configuration time,
// never accepted from model-supplied tool arguments, so a prompt injection in
// an untrusted transcript cannot elevate a tool call to read restricted files.

import {
  defaultDir,
  findDecisions,
  findOpenActions,
  getMeeting,
  getPersonProfile,
  listMeetings,
  searchMeetings,
  SDK_DECISION_RESULT_MAX,
  SDK_MEETING_RESULT_MAX,
  SDK_OPEN_ACTION_RESULT_MAX,
  type ActionItem,
  type Decision,
  type MeetingFile,
  type ReadOptions,
} from "./reader.js";

import {
  getMeetingDoc,
  LIVE_DOC_AGENT_SECTIONS,
  LIVE_DOC_SECTIONS,
  prepMeetingDoc,
  proposeMeetingDocItem,
  type GetMeetingDocInput,
  type LiveDocAgentSection,
  type LiveDocCliOptions,
  type LiveDocSection,
  type LiveMeetingDoc,
  type PrepMeetingDocInput,
} from "./meeting-doc.js";

export interface JsonSchemaProperty {
  type: "string" | "integer" | "number" | "boolean" | "array";
  description: string;
  minimum?: number;
  maximum?: number;
  enum?: readonly string[];
  items?: { type: "string" };
  minItems?: number;
}

export interface JsonSchemaObject {
  type: "object";
  properties: Record<string, JsonSchemaProperty>;
  required?: string[];
  additionalProperties: false;
}

export interface MinutesToolDefinition<TInput, TOutput> {
  name: string;
  description: string;
  inputSchema: JsonSchemaObject;
  execute: (input: TInput) => Promise<TOutput>;
}

export interface MinutesToolOptions {
  /** Meetings directory. Defaults to `defaultDir()` (`$MEETINGS_DIR` or `~/meetings`). */
  dir?: string;
  /**
   * Include `sensitivity: restricted` meetings. Defaults to `false`.
   * Bound by the host application, never exposed as a model-controlled parameter.
   */
  includeRestricted?: boolean;
  /** Maximum transcript/body characters returned by `get_meeting`. Defaults to 12,000. */
  maxBodyChars?: number;
}

export interface MeetingSummaryRow {
  title: string;
  date: string;
  type: string;
  duration: string;
  path: string;
  attendees: string[];
  tags: string[];
  open_action_count: number;
  decision_count: number;
}

export interface SearchMeetingRow extends MeetingSummaryRow {
  snippet: string;
  match_tier: number | null;
}

export interface GetMeetingToolOutput {
  found: boolean;
  restricted_stub?: boolean;
  path?: string;
  title?: string;
  date?: string;
  type?: string;
  duration?: string;
  attendees?: string[];
  tags?: string[];
  decisions?: Decision[];
  action_items?: ActionItem[];
  body?: string;
  truncated?: boolean;
}

export interface MinutesToolSet {
  list_meetings: MinutesToolDefinition<
    { limit?: number },
    { meetings: MeetingSummaryRow[] }
  >;
  search_meetings: MinutesToolDefinition<
    { query: string; limit?: number },
    { query: string; matches: SearchMeetingRow[] }
  >;
  get_meeting: MinutesToolDefinition<{ path: string }, GetMeetingToolOutput>;
  find_open_actions: MinutesToolDefinition<
    { assignee?: string; limit?: number },
    { actions: Array<{ path: string; item: ActionItem }> }
  >;
  find_decisions: MinutesToolDefinition<
    { topic?: string; limit?: number },
    {
      decisions: Array<{
        path: string;
        title: string;
        date: string;
        decision: Decision;
      }>;
    }
  >;
  get_person_profile: MinutesToolDefinition<
    { name: string },
    {
      name: string;
      meetings: Array<{ title: string; date: string; path: string }>;
      openActions: ActionItem[];
      topics: string[];
    }
  >;
}

const DEFAULT_MAX_BODY_CHARS = 12_000;

function clampInt(
  value: number | undefined,
  fallback: number,
  min: number,
  max: number
): number {
  if (typeof value !== "number" || !Number.isFinite(value)) {
    return fallback;
  }
  return Math.min(max, Math.max(min, Math.trunc(value)));
}

function summarizeMeeting(meeting: MeetingFile): MeetingSummaryRow {
  return {
    title: meeting.frontmatter.title,
    date: meeting.frontmatter.date,
    type: meeting.frontmatter.type,
    duration: meeting.frontmatter.duration,
    path: meeting.path,
    attendees: meeting.frontmatter.attendees,
    tags: meeting.frontmatter.tags,
    open_action_count: meeting.frontmatter.action_items.filter(
      (item) => item.status === "open"
    ).length,
    decision_count: meeting.frontmatter.decisions.length,
  };
}

function extractSnippet(meeting: MeetingFile): string {
  const firstQuote = meeting.evidence?.segments?.[0]?.quote?.trim();
  if (firstQuote) {
    return firstQuote;
  }
  const compact = meeting.body.replace(/\s+/g, " ").trim();
  return compact.length > 240 ? `${compact.slice(0, 237)}...` : compact;
}

/**
 * Create framework-agnostic, policy-enforced Minutes memory tools.
 *
 * Each tool exposes `{ name, description, inputSchema, execute }` with zero
 * third-party runtime dependencies so it works directly with Vercel AI SDK
 * (`tool({ description, inputSchema: jsonSchema(t.inputSchema), execute: t.execute })`),
 * Vercel Eve agent workspaces, and any JSON-Schema tool-calling harness.
 */
export function createMinutesToolDefinitions(
  options: MinutesToolOptions = {}
): MinutesToolSet {
  const dir = options.dir ?? defaultDir();
  const readOpts: ReadOptions = {
    rootDir: dir,
    includeRestricted: options.includeRestricted === true,
  };
  const maxBodyChars = clampInt(
    options.maxBodyChars,
    DEFAULT_MAX_BODY_CHARS,
    500,
    200_000
  );

  return {
    list_meetings: {
      name: "list_meetings",
      description:
        "List recent policy-authorized meetings and voice memos from the local Minutes corpus, newest first.",
      inputSchema: {
        type: "object",
        properties: {
          limit: {
            type: "integer",
            description: `Maximum number of meetings to return (1-${SDK_MEETING_RESULT_MAX}, default 15).`,
            minimum: 1,
            maximum: SDK_MEETING_RESULT_MAX,
          },
        },
        additionalProperties: false,
      },
      execute: async (input = {}) => {
        const limit = clampInt(input.limit, 15, 1, SDK_MEETING_RESULT_MAX);
        const meetings = await listMeetings(dir, limit, readOpts);
        return { meetings: meetings.map(summarizeMeeting) };
      },
    },

    search_meetings: {
      name: "search_meetings",
      description:
        "Search policy-authorized meeting titles and transcripts for a topic, person, decision, or quote.",
      inputSchema: {
        type: "object",
        properties: {
          query: {
            type: "string",
            description: "Search terms to look up across meetings.",
          },
          limit: {
            type: "integer",
            description: `Maximum number of matching meetings to return (1-${SDK_MEETING_RESULT_MAX}, default 10).`,
            minimum: 1,
            maximum: SDK_MEETING_RESULT_MAX,
          },
        },
        required: ["query"],
        additionalProperties: false,
      },
      execute: async (input) => {
        const query = typeof input?.query === "string" ? input.query.trim() : "";
        if (!query) {
          throw new Error("search_meetings requires a non-empty query");
        }
        const limit = clampInt(input.limit, 10, 1, SDK_MEETING_RESULT_MAX);
        const matches = await searchMeetings(dir, query, limit, readOpts);
        return {
          query,
          matches: matches.map((meeting) => ({
            ...summarizeMeeting(meeting),
            snippet: extractSnippet(meeting),
            match_tier: meeting.retrieval?.tier ?? null,
          })),
        };
      },
    },

    get_meeting: {
      name: "get_meeting",
      description:
        "Read structured frontmatter, decisions, action items, and transcript body for a single meeting path.",
      inputSchema: {
        type: "object",
        properties: {
          path: {
            type: "string",
            description:
              "Path to the meeting markdown file (from list_meetings or search_meetings).",
          },
        },
        required: ["path"],
        additionalProperties: false,
      },
      execute: async (input) => {
        const filePath = typeof input?.path === "string" ? input.path.trim() : "";
        if (!filePath) {
          throw new Error("get_meeting requires a non-empty path");
        }
        const result = await getMeeting(filePath, readOpts);
        if (!result) {
          return { found: false };
        }
        if (result.restricted_stub) {
          return {
            found: true,
            restricted_stub: true,
            title: result.frontmatter.title,
            date: result.frontmatter.date,
            type: result.frontmatter.type,
            body: result.body,
          };
        }
        const truncated = result.body.length > maxBodyChars;
        return {
          found: true,
          restricted_stub: false,
          path: result.path,
          title: result.frontmatter.title,
          date: result.frontmatter.date,
          type: result.frontmatter.type,
          duration: result.frontmatter.duration,
          attendees: result.frontmatter.attendees,
          tags: result.frontmatter.tags,
          decisions: result.frontmatter.decisions,
          action_items: result.frontmatter.action_items,
          body: truncated
            ? `${result.body.slice(0, maxBodyChars)}\n\n[truncated]`
            : result.body,
          truncated,
        };
      },
    },

    find_open_actions: {
      name: "find_open_actions",
      description:
        "List open action items and commitments across policy-authorized meetings, optionally filtered by assignee.",
      inputSchema: {
        type: "object",
        properties: {
          assignee: {
            type: "string",
            description: "Optional assignee name to filter open action items.",
          },
          limit: {
            type: "integer",
            description: `Maximum number of open action items to return (1-${SDK_OPEN_ACTION_RESULT_MAX}, default 25).`,
            minimum: 1,
            maximum: SDK_OPEN_ACTION_RESULT_MAX,
          },
        },
        additionalProperties: false,
      },
      execute: async (input = {}) => {
        const assignee =
          typeof input.assignee === "string" && input.assignee.trim().length > 0
            ? input.assignee.trim()
            : undefined;
        const limit = clampInt(input.limit, 25, 1, SDK_OPEN_ACTION_RESULT_MAX);
        const actions = await findOpenActions(dir, assignee, {
          ...readOpts,
          limit,
        });
        return { actions };
      },
    },

    find_decisions: {
      name: "find_decisions",
      description:
        "List logged decisions across policy-authorized meetings, optionally filtered by topic keyword.",
      inputSchema: {
        type: "object",
        properties: {
          topic: {
            type: "string",
            description: "Optional topic or keyword to filter decisions.",
          },
          limit: {
            type: "integer",
            description: `Maximum number of decisions to return (1-${SDK_DECISION_RESULT_MAX}, default 25).`,
            minimum: 1,
            maximum: SDK_DECISION_RESULT_MAX,
          },
        },
        additionalProperties: false,
      },
      execute: async (input = {}) => {
        const topic =
          typeof input.topic === "string" && input.topic.trim().length > 0
            ? input.topic.trim()
            : undefined;
        const limit = clampInt(input.limit, 25, 1, SDK_DECISION_RESULT_MAX);
        const decisions = await findDecisions(dir, topic, limit, readOpts);
        return { decisions };
      },
    },

    get_person_profile: {
      name: "get_person_profile",
      description:
        "Build a relationship profile for a person across policy-authorized meetings: recent meetings, open actions, and topics.",
      inputSchema: {
        type: "object",
        properties: {
          name: {
            type: "string",
            description: "Person name or email to look up.",
          },
        },
        required: ["name"],
        additionalProperties: false,
      },
      execute: async (input) => {
        const name = typeof input?.name === "string" ? input.name.trim() : "";
        if (!name) {
          throw new Error("get_person_profile requires a non-empty name");
        }
        return getPersonProfile(dir, name, readOpts);
      },
    },
  };
}

export interface MinutesLiveDocToolOptions extends LiveDocCliOptions {
  /**
   * Host-pinned agent identity passed to `propose_meeting_doc_item`
   * (must match an entry in `~/.minutes/agents.allow`).
   *
   * Bound at host configuration time and never exposed as a model-controlled
   * parameter, preventing prompt injections from spoofing another agent's
   * allowlist grant. Required unless `readOnly: true`.
   */
  agent?: string;
  /**
   * When `true`, omits write tools (`prep_meeting_doc`, `propose_meeting_doc_item`)
   * and returns only `get_meeting_doc`. Defaults to `false`.
   */
  readOnly?: boolean;
}

export interface MinutesLiveDocReadOnlyToolSet {
  get_meeting_doc: MinutesToolDefinition<
    GetMeetingDocInput,
    { active: boolean; doc: LiveMeetingDoc | Record<string, unknown> | null }
  >;
}

export interface MinutesLiveDocToolSet extends MinutesLiveDocReadOnlyToolSet {
  prep_meeting_doc: MinutesToolDefinition<
    PrepMeetingDocInput,
    { output: string }
  >;
  propose_meeting_doc_item: MinutesToolDefinition<
    {
      section: LiveDocAgentSection;
      expected_rev: number;
      text: string;
      citations: string[];
      session?: string;
      ttl_secs?: number;
    },
    { output: string }
  >;
}

/**
 * Create framework-agnostic tool definitions for the Living War Room
 * (`get_meeting_doc`, `prep_meeting_doc`, `propose_meeting_doc_item`).
 *
 * Compose alongside `createMinutesToolDefinitions()` to wire full pre-call
 * memory prep and cited live proposals into Vercel AI SDK, Vercel Eve, or
 * any JSON-Schema function-calling agent runtime.
 */
export function createMinutesLiveDocToolDefinitions(
  options: MinutesLiveDocToolOptions & { readOnly: true }
): MinutesLiveDocReadOnlyToolSet;
export function createMinutesLiveDocToolDefinitions(
  options: MinutesLiveDocToolOptions & { readOnly?: false }
): MinutesLiveDocToolSet;
export function createMinutesLiveDocToolDefinitions(
  options: MinutesLiveDocToolOptions = {}
): MinutesLiveDocReadOnlyToolSet | MinutesLiveDocToolSet {
  const cliOpts: LiveDocCliOptions = {
    bin: options.bin,
    timeoutMs: options.timeoutMs,
    env: options.env,
    runner: options.runner,
  };

  const get_meeting_doc: MinutesLiveDocReadOnlyToolSet["get_meeting_doc"] = {
    name: "get_meeting_doc",
    description:
      "Read the active live meeting doc (user notes, agenda, agent outline, advice cards, and pending/accepted questions and decisions).",
    inputSchema: {
      type: "object",
      properties: {
        section: {
          type: "string",
          enum: LIVE_DOC_SECTIONS,
          description: "Optional section to return instead of the full meeting doc.",
        },
        session: {
          type: "string",
          description: "Optional capture session ID that the active doc must match.",
        },
      },
      additionalProperties: false,
    },
    execute: async (input = {}) => {
      const doc = await getMeetingDoc(
        {
          section: input.section as LiveDocSection | undefined,
          session: input.session,
        },
        cliOpts
      );
      return { active: doc !== null, doc };
    },
  };

  if (options.readOnly === true) {
    return { get_meeting_doc };
  }

  const pinnedAgent =
    typeof options.agent === "string" ? options.agent.trim() : "";
  if (!pinnedAgent) {
    throw new Error(
      "createMinutesLiveDocToolDefinitions requires a non-empty host-pinned `agent` unless `readOnly: true` is set"
    );
  }

  return {
    get_meeting_doc,

    prep_meeting_doc: {
      name: "prep_meeting_doc",
      description:
        "Seed the active live meeting doc with cited local-memory prep cards (unresolved decision conflicts, open commitments, prior meetings). Strictly excludes sensitivity: restricted meetings.",
      inputSchema: {
        type: "object",
        properties: {
          topic: {
            type: "string",
            description: "Optional topic filter (e.g. 'pricing' or 'SOC2').",
          },
          person: {
            type: "string",
            description: "Optional person or assignee filter (e.g. 'Sarah').",
          },
          limit: {
            type: "integer",
            description: "Maximum number of memory prep cards to seed (1-20, default 6).",
            minimum: 1,
            maximum: 20,
          },
          session: {
            type: "string",
            description: "Optional capture session ID that the active doc must match.",
          },
        },
        additionalProperties: false,
      },
      execute: async (input = {}) => prepMeetingDoc(input, cliOpts),
    },

    propose_meeting_doc_item: {
      name: "propose_meeting_doc_item",
      description:
        "Propose a cited outline update, advice card, open question, or draft decision in the active live meeting doc for human 1-click approval. Never edits user notes or saved meeting markdown.",
      inputSchema: {
        type: "object",
        properties: {
          section: {
            type: "string",
            enum: LIVE_DOC_AGENT_SECTIONS,
            description: "Target agent-writable section (outline, advice, questions, or decisions).",
          },
          expected_rev: {
            type: "integer",
            minimum: 0,
            description: "Expected current revision of the target section (from get_meeting_doc).",
          },
          text: {
            type: "string",
            description: "Proposal or section body text.",
          },
          citations: {
            type: "array",
            items: { type: "string" },
            minItems: 1,
            description:
              "Non-empty citations in kind:id format (e.g. 'transcript:line-12' or 'meeting:2026-04-02-pricing.md').",
          },
          session: {
            type: "string",
            description: "Optional capture session ID that the active doc must match.",
          },
          ttl_secs: {
            type: "integer",
            minimum: 1,
            description: "Optional TTL in seconds for advice cards.",
          },
        },
        required: ["section", "expected_rev", "text", "citations"],
        additionalProperties: false,
      },
      execute: async (input) =>
        proposeMeetingDocItem(
          {
            ...input,
            agent: pinnedAgent,
          },
          cliOpts
        ),
    },
  };
}
