import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { mkdtemp, rm, writeFile } from "fs/promises";
import { tmpdir } from "os";
import { join } from "path";
import { createMinutesToolDefinitions } from "./ai-tools.js";

describe("createMinutesToolDefinitions", () => {
  let dir: string;

  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), "minutes-ai-tools-"));
    await writeFile(
      join(dir, "2026-04-02-pricing-review.md"),
      `---
title: Q2 Pricing Review
type: meeting
date: 2026-04-02T14:00:00Z
duration: 30m
attendees:
  - Sarah Chen
  - Mat Silverstein
tags:
  - pricing
  - enterprise
decisions:
  - text: Keep Pro tier at $49/seat with 15% annual discount
    topic: pricing
action_items:
  - assignee: Sarah Chen
    task: Send updated enterprise order form
    due: 2026-04-10
    status: open
---

## Summary

Reviewed annual enterprise pricing and SOC2 timeline with Sarah.

## Transcript

[Sarah Chen 0:00] Enterprise buyers want annual invoicing with a 15% discount.
`,
      "utf-8"
    );

    await writeFile(
      join(dir, "2026-04-03-board-hr.md"),
      `---
title: Confidential Compensation Review
type: meeting
date: 2026-04-03T16:00:00Z
duration: 20m
sensitivity: restricted
attendees:
  - Sarah Chen
decisions:
  - text: SECRET_RESTRICTED_COMP_DECISION
    topic: pricing
action_items:
  - assignee: Sarah Chen
    task: SECRET_RESTRICTED_ACTION
    status: open
---

SECRET_RESTRICTED_BODY about pricing.
`,
      "utf-8"
    );
  });

  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  it("exposes valid JSON-Schema definitions and enforces restricted exclusion by default", async () => {
    const tools = createMinutesToolDefinitions({ dir });

    expect(Object.keys(tools).sort()).toEqual([
      "find_decisions",
      "find_open_actions",
      "get_meeting",
      "get_person_profile",
      "list_meetings",
      "search_meetings",
    ]);

    for (const def of Object.values(tools)) {
      expect(def.inputSchema.type).toBe("object");
      expect(def.inputSchema.additionalProperties).toBe(false);
      expect(def.inputSchema.properties).not.toHaveProperty("includeRestricted");
    }

    const listed = await tools.list_meetings.execute({ limit: 10 });
    expect(listed.meetings).toHaveLength(1);
    expect(listed.meetings[0].title).toBe("Q2 Pricing Review");
    expect(listed.meetings[0].open_action_count).toBe(1);
    expect(listed.meetings[0].decision_count).toBe(1);

    const searched = await tools.search_meetings.execute({ query: "pricing" });
    expect(searched.matches).toHaveLength(1);
    expect(searched.matches[0].title).toBe("Q2 Pricing Review");
    expect(JSON.stringify(searched)).not.toContain("SECRET_RESTRICTED");

    const actions = await tools.find_open_actions.execute({
      assignee: "Sarah Chen",
    });
    expect(actions.actions).toHaveLength(1);
    expect(actions.actions[0].item.task).toBe(
      "Send updated enterprise order form"
    );

    const decisions = await tools.find_decisions.execute({ topic: "pricing" });
    expect(decisions.decisions).toHaveLength(1);
    expect(decisions.decisions[0].decision.text).toContain("$49/seat");

    const profile = await tools.get_person_profile.execute({
      name: "Sarah Chen",
    });
    expect(profile.meetings).toHaveLength(1);
    expect(profile.openActions).toHaveLength(1);

    // Direct path access to a restricted meeting returns only the policy stub.
    const restrictedRead = await tools.get_meeting.execute({
      path: join(dir, "2026-04-03-board-hr.md"),
    });
    expect(restrictedRead.found).toBe(true);
    expect(restrictedRead.restricted_stub).toBe(true);
    expect(restrictedRead.body).not.toContain("SECRET_RESTRICTED_BODY");
  });

  it("truncates long meeting bodies according to maxBodyChars and validates required inputs", async () => {
    const longPath = join(dir, "2026-04-04-long.md");
    await writeFile(
      longPath,
      `---
title: Long Call
type: meeting
date: 2026-04-04T10:00:00Z
duration: 60m
---

${"A".repeat(1200)}
`,
      "utf-8"
    );

    const tools = createMinutesToolDefinitions({ dir, maxBodyChars: 500 });
    const result = await tools.get_meeting.execute({ path: longPath });
    expect(result.found).toBe(true);
    expect(result.truncated).toBe(true);
    expect(result.body).toContain("[truncated]");

    await expect(
      tools.search_meetings.execute({ query: "   " })
    ).rejects.toThrow("non-empty query");
    await expect(
      tools.get_meeting.execute({ path: "" })
    ).rejects.toThrow("non-empty path");
    await expect(
      tools.get_person_profile.execute({ name: "  " })
    ).rejects.toThrow("non-empty name");
  });
});
