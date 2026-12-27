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
    yield JSON.stringify({ type: "turn.started" });
    for (const item of items) {
      yield JSON.stringify({ type: "item.completed", item });
    }
  });

  const client = new Codex({ codexPathOverride: "unused-test-runtime" });
  const result = await client.startThread().run("fixture input");
  expect(result.finalResponse).toBe(finalResponse);
  expect(result.items).toEqual(items);
});

it.each([
  { last: agentMessage("legacy"), expected: "legacy" },
  { last: agentMessage("progress", "commentary"), expected: "" },
])("selects the answer only from the last turn ($expected)", async ({ last, expected }) => {
  const items = [agentMessage("first", "final_answer"), agentMessage("unclassified"), last];
  const usage = {
    input_tokens: 2,
    cached_input_tokens: 1,
    output_tokens: 3,
    reasoning_output_tokens: 1,
  };
  jest.spyOn(CodexExec.prototype, "run").mockImplementation(async function* () {
    for (const turn of [items.slice(0, 2), [last]]) {
      yield JSON.stringify({ type: "turn.started" });
      for (const item of turn) {
        yield JSON.stringify({ type: "item.completed", item });
      }
      yield JSON.stringify({ type: "turn.completed", usage });
    }
  });
  const client = new Codex({ codexPathOverride: "unused-test-runtime" });
  const result = await client.startThread().run("fixture input");
  expect(result.finalResponse).toBe(expected);
  expect(result.items).toEqual(items);
  expect(result.usage).toEqual({
    input_tokens: 4,
    cached_input_tokens: 2,
    cache_write_input_tokens: 0,
    output_tokens: 6,
    reasoning_output_tokens: 2,
  });
});
