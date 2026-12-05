// Eve / Vercel AI SDK tool bridge for Minutes conversation memory.
//
// In a standalone Eve or Next.js project, install `minutes-sdk` and import from
// "minutes-sdk" instead of the relative workspace path below.

import {
  createMinutesToolDefinitions,
  defaultDir,
  type MinutesToolDefinition,
  type MinutesToolSet,
} from "../../../crates/sdk/src/index.js";

/**
 * Policy-enforced read-only Minutes tools.
 *
 * `includeRestricted` is intentionally pinned to `false` so prompt injections
 * inside untrusted transcripts cannot elevate a tool call to read restricted
 * meetings.
 */
export const minutesTools: MinutesToolSet = createMinutesToolDefinitions({
  dir: process.env.MEETINGS_DIR || defaultDir(),
  includeRestricted: false,
  maxBodyChars: 12_000,
});

/**
 * Helper for adapting `minutesTools` directly into Vercel AI SDK v5/v6:
 *
 * ```ts
 * import { generateText, jsonSchema, tool } from "ai";
 * import { toAiSdkTools, minutesTools } from "./tools/minutes.js";
 *
 * const tools = toAiSdkTools(minutesTools, { tool, jsonSchema });
 * const result = await generateText({
 *   model: "anthropic/claude-sonnet-4.6",
 *   prompt: "Prepare a pre-call brief for my meeting with Sarah on Q2 pricing.",
 *   tools,
 * });
 * ```
 */
export function toAiSdkTools<TAiTool>(
  toolSet: MinutesToolSet,
  adapter: {
    tool: (config: {
      description: string;
      inputSchema: unknown;
      execute: (input: any) => Promise<unknown>;
    }) => TAiTool;
    jsonSchema: (schema: unknown) => unknown;
  }
): Record<keyof MinutesToolSet, TAiTool> {
  const entries = Object.entries(toolSet) as Array<
    [keyof MinutesToolSet, MinutesToolDefinition<any, any>]
  >;

  return Object.fromEntries(
    entries.map(([key, def]) => [
      key,
      adapter.tool({
        description: def.description,
        inputSchema: adapter.jsonSchema(def.inputSchema),
        execute: def.execute,
      }),
    ])
  ) as Record<keyof MinutesToolSet, TAiTool>;
}
