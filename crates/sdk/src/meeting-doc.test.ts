import { describe, it, expect } from "vitest";
import {
  getMeetingDoc,
  prepMeetingDoc,
  proposeMeetingDocItem,
  type LiveDocCliRunner,
} from "./meeting-doc.js";
import { createMinutesLiveDocToolDefinitions } from "./ai-tools.js";

function makeStubRunner(
  handler: (bin: string, args: string[]) => { stdout: string; stderr?: string } | Error
): {
  calls: Array<{ bin: string; args: string[] }>;
  runner: LiveDocCliRunner;
} {
  const calls: Array<{ bin: string; args: string[] }> = [];
  const runner: LiveDocCliRunner = async (bin, args) => {
    calls.push({ bin, args: [...args] });
    const res = handler(bin, args);
    if (res instanceof Error) throw res;
    return { stdout: res.stdout, stderr: res.stderr ?? "" };
  };
  return { calls, runner };
}

describe("meeting-doc SDK client", () => {
  it("reads active live doc JSON and passes optional section and session flags", async () => {
    const sample = {
      schema_version: 1,
      session_id: "sess-42",
      title: "Q3 Pricing",
      revision: 3,
      decisions: { rev: 1, items: [] },
    };
    const { calls, runner } = makeStubRunner(() => ({
      stdout: JSON.stringify(sample),
    }));

    const doc = await getMeetingDoc(
      { section: "decisions", session: "sess-42" },
      { bin: "/usr/local/bin/minutes", runner }
    );
    expect(doc).toEqual(sample);
    expect(calls).toEqual([
      {
        bin: "/usr/local/bin/minutes",
        args: ["doc", "show", "--format", "json", "--section", "decisions", "--session", "sess-42"],
      },
    ]);
  });

  it("returns null cleanly when no active live meeting doc exists", async () => {
    const { runner } = makeStubRunner(() => new Error("Error: no active live meeting doc"));
    const doc = await getMeetingDoc({}, { runner });
    expect(doc).toBeNull();
  });

  it("clamps limit and forwards topic/person/session on prepMeetingDoc", async () => {
    const { calls, runner } = makeStubRunner(() => ({
      stdout: "Seeded 3 advice cards.",
    }));

    const res = await prepMeetingDoc(
      { topic: "pricing", person: "Sarah", limit: 99, session: "sess-1" },
      { runner }
    );
    expect(res.output).toBe("Seeded 3 advice cards.");
    expect(calls[0].args).toEqual([
      "doc",
      "prep",
      "--limit",
      "20",
      "--topic",
      "pricing",
      "--person",
      "Sarah",
      "--session",
      "sess-1",
    ]);
  });

  it("validates citations and forwards exact argv on proposeMeetingDocItem", async () => {
    const { calls, runner } = makeStubRunner(() => ({
      stdout: "Proposed decision d1 (rev 2).",
    }));

    await expect(
      proposeMeetingDocItem(
        {
          section: "decisions",
          expected_rev: 1,
          agent: "eve",
          text: "Ship Pro at $29/mo",
          citations: [],
        },
        { runner }
      )
    ).rejects.toThrow(/citations/);

    const res = await proposeMeetingDocItem(
      {
        section: "decisions",
        expected_rev: 1,
        agent: "eve",
        text: "Ship Pro at $29/mo",
        citations: ["transcript:line-4", "meeting:2026-04-02-pricing.md"],
        ttl_secs: 600,
      },
      { runner }
    );
    expect(res.output).toContain("Proposed decision d1");
    expect(calls[0].args).toEqual([
      "doc",
      "propose",
      "--section",
      "decisions",
      "--expected-rev",
      "1",
      "--agent",
      "eve",
      "--text",
      "Ship Pro at $29/mo",
      "--cite",
      "transcript:line-4",
      "--cite",
      "meeting:2026-04-02-pricing.md",
      "--ttl",
      "600",
    ]);
  });
});

describe("createMinutesLiveDocToolDefinitions", () => {
  it("supports readOnly mode with only get_meeting_doc", async () => {
    const { runner } = makeStubRunner(() => new Error("no active live meeting doc"));
    const tools = createMinutesLiveDocToolDefinitions({ readOnly: true, runner });
    expect(Object.keys(tools)).toEqual(["get_meeting_doc"]);
    const res = await tools.get_meeting_doc.execute({});
    expect(res).toEqual({ active: false, doc: null });
  });

  it("requires a host-pinned agent in write mode and never exposes agent in model schema", async () => {
    expect(() => createMinutesLiveDocToolDefinitions({})).toThrow(/host-pinned `agent`/);

    const { calls, runner } = makeStubRunner(() => ({ stdout: "ok" }));
    const tools = createMinutesLiveDocToolDefinitions({
      agent: "eve",
      runner,
    });

    expect(Object.keys(tools).sort()).toEqual([
      "get_meeting_doc",
      "prep_meeting_doc",
      "propose_meeting_doc_item",
    ]);

    for (const def of Object.values(tools)) {
      expect(def.inputSchema.type).toBe("object");
      expect(def.inputSchema.additionalProperties).toBe(false);
    }
    // Security invariant: model cannot spoof another allowlisted agent identity.
    expect(tools.propose_meeting_doc_item.inputSchema.properties).not.toHaveProperty("agent");

    await tools.propose_meeting_doc_item.execute({
      section: "questions",
      expected_rev: 0,
      text: "Does SOC2 cover EU storage?",
      citations: ["meeting:2026-04-02-security.md"],
    });
    expect(calls[0].args).toContain("--agent");
    expect(calls[0].args[calls[0].args.indexOf("--agent") + 1]).toBe("eve");
  });
});
