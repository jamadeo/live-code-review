import assert from "node:assert/strict";
import { test } from "node:test";
import { appendChunks, contextAppend, LiveTranscript } from "../src/live-protocol.ts";

test("passive context and client delegation results use separate Live events", () => {
  assert.deepEqual(contextAppend("ctx", "Selected line 5"), {
    type: "session.thinking.append", event_id: "ctx", delegation_id: null, content: "Selected line 5",
  });
  assert.deepEqual(contextAppend("res", "It handles the empty case.", "task_1"), {
    type: "session.commentary.append", event_id: "res", delegation_id: "task_1", content: "It handles the empty case.",
  });
});

test("context chunks fit the append budget and preserve Unicode", () => {
  const text = "a".repeat(479) + "👋行".repeat(300);
  const chunks = [...appendChunks(text)];
  assert.ok(chunks.length > 1);
  assert.equal(chunks.join(""), text);
  for (const chunk of chunks) {
    assert.ok(Buffer.byteLength(chunk) <= 480);
    assert.equal(Buffer.from(chunk).toString("utf8"), chunk);
  }
});

test("delegation uses nearby transcript deltas in timeline order", () => {
  const transcript = new LiveTranscript();
  transcript.add("User", { delta: "Unrelated earlier question", start_ms: 100, end_ms: 500 });
  transcript.add("Assistant", { delta: "It handles empty results.", start_ms: 33_000, end_ms: 34_000 });
  transcript.add("User", { delta: " here?", start_ms: 40_500, end_ms: 41_000 });
  transcript.add("User", { delta: "Why", start_ms: 40_000, end_ms: 40_500 });
  transcript.add("User", { delta: "Another later question", start_ms: 44_000, end_ms: 45_000 });
  assert.equal(transcript.forDelegation(40_800), "Assistant: It handles empty results.\nUser: Why here?");
  assert.equal(transcript.forDelegation(38_000), "");
});
