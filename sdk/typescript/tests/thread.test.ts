import { afterEach, expect, it, jest } from "@jest/globals";

import { Codex } from "../src/codex";
import { CodexExec } from "../src/exec";
import type { AgentMessageItem, MessagePhase } from "../src/items";

function agentMessage(text: string, phase?: MessagePhase): AgentMessageItem {
  return { id: text, type: "agent_message", text, phase };
}

afterEach(() => {
  jest.restoreAllMocks();
});

it.each([
  {
    name: "prefers a final answer to later commentary or an unclassified message",
    items: [
      agentMessage("progress", "commentary"),
      agentMessage("final", "final_answer"),
      agentMessage("old unclassified message"),
      agentMessage("partial", "partial_answer"),
      agentMessage("done", "commentary"),
    ],
    finalResponse: "final",
  },
  {
    name: "falls back to the last unclassified message for older CLIs",
    items: [agentMessage("first"), agentMessage("second"), agentMessage("progress", "commentary")],
    finalResponse: "second",
  },
  {
    name: "does not treat commentary or partial answers as a final response",
    items: [agentMessage("progress", "commentary"), agentMessage("partial", "partial_answer")],
    finalResponse: "",
  },
])("$name", async ({ items, finalResponse }) => {
  jest.spyOn(CodexExec.prototype, "run").mockImplementation(async function* () {
    for (const item of items) {
      yield JSON.stringify({ type: "item.completed", item });
    }
  });

  const client = new Codex({ codexPathOverride: "unused-test-runtime" });
  const result = await client.startThread().run("fixture input");
  expect(result.finalResponse).toBe(finalResponse);
  expect(result.items).toEqual(items);
});
