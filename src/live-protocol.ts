// GPT-Live limits text appends to 500 tokens. Use a conservative UTF-8
// byte budget so code, punctuation, and multilingual selections fit too.
export function* appendChunks(text: string) {
  const encoder = new TextEncoder();
  let chunk = "";
  let bytes = 0;
  for (const character of text) {
    const size = encoder.encode(character).length;
    if (bytes + size > 480) {
      yield chunk;
      chunk = "";
      bytes = 0;
    }
    chunk += character;
    bytes += size;
  }
  if (chunk) yield chunk;
}

export function contextAppend(eventId: string, text: string, delegationId: string | null = null) {
  return {
    type: delegationId === null ? "session.thinking.append" : "session.commentary.append",
    event_id: eventId,
    delegation_id: delegationId,
    content: text,
  };
}

type Speaker = "User" | "Assistant";

export class LiveTranscript {
  private fragments: { speaker: Speaker; text: string; start: number; end: number }[] = [];

  add(speaker: Speaker, event: Record<string, unknown>) {
    const { delta, start_ms, end_ms } = event;
    if (typeof delta !== "string" || typeof start_ms !== "number" || typeof end_ms !== "number") return;
    this.fragments.push({ speaker, text: delta, start: start_ms, end: end_ms });
    if (this.fragments.length > 512) this.fragments.shift();
  }

  forDelegation(offset: number) {
    // A delegation is on the audio timeline, not a completed text turn.
    // Include nearby fragments and prior replies for follow-up questions.
    const nearby = this.fragments
      .filter(({ start, end }) => end >= offset - 30_000 && start <= offset + 1_000)
      .sort((a, b) => a.start - b.start);
    if (!nearby.some(({ speaker, text }) => speaker === "User" && text.trim())) return "";
    const turns: { speaker: Speaker; text: string }[] = [];
    for (const { speaker, text } of nearby) {
      const last = turns[turns.length - 1];
      if (last?.speaker === speaker) last.text += text;
      else turns.push({ speaker, text });
    }
    return turns.map(({ speaker, text }) => `${speaker}: ${text.trim()}`).join("\n");
  }
}
