import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { appendChunks, contextAppend, LiveTranscript } from "./live-protocol";

interface ReviewFile { path: string; additions: number; deletions: number }
interface PreparedReview {
  title: string; number: number; author: string; body: string; url: string;
  owner: string; repository: string; baseRef: string; baseOid: string; headRef: string;
  additions: number; deletions: number; changedFiles: number; files: ReviewFile[];
  context: string; checkoutPath: string;
}
interface NegotiateResponse { sdp: string; sessionId: string; model: string }
interface DelegationResponse { delegationItemId: string; result: string }
interface AgentProgress { eventType: string; detail: string; content?: unknown }
type VoiceStatus = "idle" | "connecting" | "listening" | "speaking" | "error";

const $ = <T extends Element>(selector: string) => document.querySelector<T>(selector)!;
const setup = $("#setup");
const workspace = $("#workspace");
const form = $("#pr-form") as HTMLFormElement;
const urlInput = $("#pr-url") as HTMLInputElement;
const loadButton = $("#load") as HTMLButtonElement;
const errorLabel = $("#setup-error");
const connectButton = $("#connect") as HTMLButtonElement;
const audio = $("#remote-audio") as HTMLAudioElement;
const browserFrame = $("#browser-frame") as HTMLElement;
let browserUrl = "";

let review: PreparedReview | null = null;
let peer: RTCPeerConnection | null = null;
let microphone: MediaStream | null = null;
let events: RTCDataChannel | null = null;
let viewportTimer: number | null = null;
let lastViewportContext = "";
let liveSessionStarted = false;
let transcript = new LiveTranscript();
let startupTimer: number | null = null;
let closingTimer: number | null = null;
let speakingTimer: number | null = null;
let latestSelectionContext = "";
let logFilePath = "";
const pendingDelegations = new Map<string, { prompt: string; startedAt: number; latestEvent: string; resultEventId?: string }>();
const acpCommand = "goose acp";

interface ReviewSelection { text: string; url: string; file?: string | null; line?: string | null }
void listen<ReviewSelection>("review-selection", ({ payload }) => {
  const location = [payload.file, payload.line ? `line ${payload.line}` : ""].filter(Boolean).join(", ");
  const context = `PASSIVE USER SELECTION — NOT A REQUEST TO SPEAK. The user highlighted text in the embedded GitHub review. Use it to resolve their next spoken reference.\nURL: ${payload.url}${location ? `\nLocation: ${location}` : ""}\nSelected text:\n${payload.text}`;
  latestSelectionContext = context;
  appendContext(context);
  logEvent("app.selection.changed", { file: payload.file, line: payload.line, characters: payload.text.length }, "app");
  $("#context-status").textContent = "Selection synced";
});

function setVoiceStatus(status: VoiceStatus, title: string, detail: string) {
  for (const dot of [$("#status-dot"), $("#voice-dot")]) dot.setAttribute("data-status", status);
  $("#status-label").textContent = status === "idle" ? "Voice offline" : title;
  $("#voice-title").textContent = title;
  $("#detail").textContent = detail;
}

function message(error: unknown) {
  return error instanceof Error ? error.message : String(error);
}

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  errorLabel.textContent = "";
  loadButton.disabled = true;
  loadButton.textContent = "Preparing…";
  try {
    review = await invoke<PreparedReview>("prepare_review", { request: { prUrl: urlInput.value } });
    renderReview(review);
  } catch (error) {
    errorLabel.textContent = message(error);
  } finally {
    loadButton.disabled = false;
    loadButton.textContent = "Load review";
  }
});

function renderReview(value: PreparedReview) {
  setup.setAttribute("hidden", "");
  workspace.removeAttribute("hidden");
  $("#repo-name").textContent = `${value.owner} / ${value.repository}`;
  $("#pr-title").textContent = value.title;
  $("#pr-meta").textContent = `#${value.number} by @${value.author} · ${value.baseRef} ← ${value.headRef}`;
  $("#additions").textContent = `+${value.additions}`;
  $("#deletions").textContent = `−${value.deletions}`;
  $("#file-count").textContent = `${value.changedFiles} files`;
  $("#browser-url").textContent = `${value.owner}/${value.repository}/pull/${value.number}/files`;
  clearEvents();
  logEvent("app.review.prepared", {
    repository: `${value.owner}/${value.repository}`,
    pull_request: value.number,
    changed_files: value.changedFiles,
    checkout: value.checkoutPath,
  }, "app");
  browserUrl = `${value.url}/files`;
  void showBrowser(browserUrl);
  startViewportPolling();
}

function browserBounds(url = browserUrl) {
  const rect = browserFrame.getBoundingClientRect();
  return { url, x: rect.left, y: rect.top, width: rect.width, height: rect.height };
}

async function showBrowser(url: string) {
  await new Promise((resolve) => requestAnimationFrame(resolve));
  try {
    await invoke("show_review_browser", { request: browserBounds(url) });
    appendContext(`The embedded review browser navigated to ${url}. This is the user's current page.`);
  } catch (error) {
    errorLabel.textContent = message(error);
  }
}

let resizeFrame = 0;
window.addEventListener("resize", () => {
  cancelAnimationFrame(resizeFrame);
  resizeFrame = requestAnimationFrame(() => {
    if (review) void invoke("resize_review_browser", { request: browserBounds() });
  });
});

function startViewportPolling() {
  if (viewportTimer) window.clearInterval(viewportTimer);
  viewportTimer = window.setInterval(captureViewportContext, 2500);
}

function captureViewportContext() {
  if (!liveSessionStarted || closingTimer !== null || events?.readyState !== "open" || !review) return;
  const context = `PASSIVE APPLICATION STATE — NOT A USER REQUEST. Do not speak or delegate merely because this update arrived. Wait for the user's next spoken question.\nCurrent embedded viewport URL: ${browserUrl}\nThe native embedded browser is displaying the GitHub Files changed page for ${review.owner}/${review.repository} PR #${review.number}. The remote page is isolated from the application. Use the authoritative full patch and selected-file context only as background when answering a user question.`;
  if (context !== lastViewportContext) {
    lastViewportContext = context;
    appendContext(context);
    $("#context-status").textContent = "Context synced";
  }
}

function appendContext(text: string) {
  if (!liveSessionStarted || closingTimer !== null || events?.readyState !== "open") return;
  for (const chunk of appendChunks(text)) {
    const event = contextAppend(`event_${crypto.randomUUID()}`, chunk);
    events.send(JSON.stringify(event));
    logEvent(event.type, { event_id: event.event_id, characters: chunk.length }, "client");
  }
}

connectButton.addEventListener("click", () => {
  if (peer) closeSession(); else void connect();
});

async function waitForIce(connection: RTCPeerConnection) {
  if (connection.iceGatheringState === "complete") return;
  await new Promise<void>((resolve, reject) => {
    const onState = () => {
      if (connection.iceGatheringState !== "complete") return;
      clearTimeout(timeout);
      connection.removeEventListener("icegatheringstatechange", onState);
      resolve();
    };
    const timeout = window.setTimeout(() => {
      connection.removeEventListener("icegatheringstatechange", onState);
      reject(new Error("Timed out while gathering WebRTC ICE candidates."));
    }, 10_000);
    connection.addEventListener("icegatheringstatechange", onState);
    onState();
  });
}

async function connect() {
  if (!review) return;
  const { context } = review;
  connectButton.disabled = true;
  setVoiceStatus("connecting", "Connecting", "Requesting microphone access…");
  let connection: RTCPeerConnection | undefined;
  try {
    connection = new RTCPeerConnection();
    peer = connection;
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
    });
    if (peer !== connection) {
      stream.getTracks().forEach((track) => track.stop());
      return;
    }
    microphone = stream;
    connection.ontrack = ({ streams, track }) => {
      if (peer !== connection) return;
      audio.srcObject = streams[0] ?? new MediaStream([track]);
      void audio.play();
    };
    connection.onconnectionstatechange = () => {
      if (peer !== connection || !connection) return;
      if (["failed", "disconnected", "closed"].includes(connection.connectionState)) {
        disconnect("The connection ended without final session usage.");
      }
    };
    for (const track of stream.getAudioTracks()) connection.addTrack(track, stream);
    const channel = connection.createDataChannel("oai-events");
    events = channel;
    channel.onmessage = ({ data }) => {
      if (events !== channel) return;
      let event: Record<string, unknown>;
      try { event = JSON.parse(data); } catch { console.debug("Non-JSON live event", data); return; }
      if (event && typeof event.type === "string") describeEvent(event);
    };
    channel.onclose = () => {
      if (events === channel) disconnect("The connection ended without final session usage.");
    };
    await connection.setLocalDescription(await connection.createOffer());
    await waitForIce(connection);
    if (peer !== connection) return;
    const sdp = connection.localDescription?.sdp;
    if (!sdp) throw new Error("The browser did not create an SDP offer.");
    setVoiceStatus("connecting", "Connecting", "Sending PR context securely…");
    const answer = await invoke<NegotiateResponse>("negotiate_live", { request: { sdp, context } });
    if (peer !== connection) return;
    $("#model").textContent = answer.model;
    logEvent("app.live.negotiated", { session_id: answer.sessionId, model: answer.model }, "app");
    startupTimer = window.setTimeout(() => {
      cleanup();
      connectButton.disabled = false;
      setVoiceStatus("error", "Could not connect", "Timed out waiting for the Live session to start.");
    }, 15_000);
    await connection.setRemoteDescription({ type: "answer", sdp: answer.sdp });
  } catch (error) {
    if (connection && peer !== connection) return;
    cleanup();
    connectButton.disabled = false;
    setVoiceStatus("error", "Could not connect", message(error));
  }
}

function describeEvent(event: Record<string, unknown>) {
  const type = String(event.type);
  console.debug("Live event", event);
  logEvent(type, event, "server");
  if (type === "session.closed") {
    disconnect("The live session ended.");
    return;
  }
  if (type === "session.commentary.appended") {
    const match = [...pendingDelegations].find(([, pending]) =>
      pending.resultEventId && pending.resultEventId === event.client_event_id);
    if (match) {
      logEvent("delegation.result.acknowledged", { delegation_id: match[0], client_event_id: event.client_event_id }, "app");
      removePendingDelegation(match[0]);
    }
  }
  if (type === "error") {
    const error = event.error as { message?: string; client_event_id?: string } | undefined;
    const match = [...pendingDelegations].find(([, pending]) =>
      pending.resultEventId && pending.resultEventId === error?.client_event_id);
    if (match) removePendingDelegation(match[0]);
    if (closingTimer === null) setVoiceStatus("error", "Session error", error?.message ?? "The live session reported an error.");
    return;
  }
  if (closingTimer !== null) return;
  if (type === "session.started") {
    if (startupTimer !== null) clearTimeout(startupTimer);
    startupTimer = null;
    liveSessionStarted = true;
    connectButton.disabled = false;
    connectButton.textContent = "Stop voice";
    setVoiceStatus("listening", "Listening", "Ask about the pull request or visible code.");
    captureViewportContext();
    if (latestSelectionContext) appendContext(latestSelectionContext);
  } else if (type === "session.input_transcript.delta") {
    transcript.add("User", event);
  } else if (type === "session.output_transcript.delta") {
    transcript.add("Assistant", event);
    setVoiceStatus("speaking", "Responding", "The voice reviewer is responding.");
    if (speakingTimer !== null) clearTimeout(speakingTimer);
    // Transcript deltas indicate response activity, not exact audio playback.
    speakingTimer = window.setTimeout(() => {
      if (closingTimer === null && $("#voice-dot").getAttribute("data-status") === "speaking") {
        setVoiceStatus("listening", "Listening", "Ask another review question.");
      }
    }, 1500);
  } else if (type === "session.delegation.created") {
    void handleDelegation(event);
  }
}

async function handleDelegation(event: Record<string, unknown>) {
  const delegation = event.delegation as { id?: string; target?: string } | undefined;
  if (!delegation?.id || delegation.target !== "client" || typeof event.offset_ms !== "number" || !review || !events) return;
  const id = delegation.id;
  if (pendingDelegations.has(id)) return;
  const channel = events;
  const { context } = review;
  const selectionContext = latestSelectionContext;
  addPendingDelegation(id, "Collecting the spoken question…");
  // The delegation can arrive slightly before nearby transcript fragments.
  await new Promise((resolve) => window.setTimeout(resolve, 400));
  if (events !== channel || closingTimer !== null) return;
  const prompt = transcript.forDelegation(event.offset_ms);
  let result = "I couldn't identify a question for that lookup. Please ask again.";
  if (prompt) {
    const pending = pendingDelegations.get(id);
    if (pending) pending.prompt = prompt;
    updatePendingDelegation(id, "Starting agent…");
    logEvent("agent.started", { delegation_id: id, prompt }, "app");
    setVoiceStatus("connecting", "Investigating", "The code review agent is analyzing the PR…");
    try {
      const progress = new Channel<AgentProgress>();
      progress.onmessage = (event) => {
        if (events !== channel || closingTimer !== null) return;
        updatePendingDelegation(id, event.detail);
        logEvent(event.eventType, { delegation_id: id, detail: event.detail, content: event.content }, "app");
      };
      const response = await invoke<DelegationResponse>("run_delegated_review", {
        request: { delegationItemId: id, prompt, context, selectionContext, acpCommand },
        onEvent: progress,
      });
      result = response.result.trim() || "The code review agent didn't return an answer.";
      logEvent("agent.completed", { delegation_id: id, characters: result.length }, "app");
    } catch (error) {
      result = "I couldn't complete that review lookup because the backend agent failed.";
      logEvent("agent.failed", { delegation_id: id, error: message(error) }, "app");
    }
  } else {
    logEvent("agent.failed", { delegation_id: id, error: "No user transcript near the delegation" }, "app");
  }
  if (events !== channel || closingTimer !== null) return;
  try {
    const pending = pendingDelegations.get(id);
    if (!pending || channel.readyState !== "open") return;
    // Send one concise, speakable result and wait for its correlated acknowledgment.
    const chunk = appendChunks(result).next().value ?? result;
    const event = contextAppend(`event_${crypto.randomUUID()}`, chunk, id);
    pending.resultEventId = event.event_id;
    channel.send(JSON.stringify(event));
    updatePendingDelegation(id, "Waiting for voice agent acknowledgement…");
    logEvent(event.type, { delegation_id: id, event_id: event.event_id, characters: chunk.length }, "client");
  } catch (error) {
    logEvent("delegation.result.failed", { delegation_id: id, error: message(error) }, "app");
    removePendingDelegation(id);
  }
}

function addPendingDelegation(id: string, prompt: string) {
  pendingDelegations.set(id, { prompt, startedAt: Date.now(), latestEvent: "Starting agent…" });
  renderPendingDelegations();
}

function updatePendingDelegation(id: string, latestEvent: string) {
  const pending = pendingDelegations.get(id);
  if (!pending) return;
  pending.latestEvent = latestEvent;
  renderPendingDelegations();
}

function removePendingDelegation(id: string) {
  pendingDelegations.delete(id);
  renderPendingDelegations();
}

function renderPendingDelegations() {
  const list = $("#pending-list");
  $("#pending-count").textContent = String(pendingDelegations.size);
  if (!pendingDelegations.size) {
    list.innerHTML = `<p class="pending-empty">No outstanding calls.</p>`;
    return;
  }
  list.replaceChildren(...Array.from(pendingDelegations.entries()).map(([id, pending]) => {
    const entry = document.createElement("article");
    entry.className = "pending-call";
    entry.dataset.delegationId = id;
    entry.innerHTML = `<div><span class="pending-spinner" aria-hidden="true"></span><strong>Agent working</strong><time>${formatElapsed(pending.startedAt)}</time></div><p>${escapeHtml(pending.prompt)}</p><small>${escapeHtml(pending.latestEvent)}</small>`;
    return entry;
  }));
}

function formatElapsed(startedAt: number) {
  return `${Math.max(0, Math.floor((Date.now() - startedAt) / 1000))}s`;
}
window.setInterval(() => {
  if (pendingDelegations.size) renderPendingDelegations();
}, 1000);

function clearPendingDelegations() {
  pendingDelegations.clear();
  renderPendingDelegations();
}

function cleanup() {
  if (startupTimer !== null) clearTimeout(startupTimer);
  if (closingTimer !== null) clearTimeout(closingTimer);
  if (speakingTimer !== null) clearTimeout(speakingTimer);
  startupTimer = closingTimer = speakingTimer = null;
  liveSessionStarted = false;
  transcript = new LiveTranscript();
  lastViewportContext = "";
  clearPendingDelegations();
  const channel = events;
  const connection = peer;
  events = peer = null;
  channel?.close();
  connection?.close();
  microphone?.getTracks().forEach((track) => track.stop());
  microphone = null;
  audio.srcObject = null;
}

function closeSession() {
  if (closingTimer !== null) return;
  if (!liveSessionStarted || events?.readyState !== "open") {
    disconnect();
    return;
  }
  connectButton.disabled = true;
  microphone?.getAudioTracks().forEach((track) => { track.enabled = false; });
  setVoiceStatus("connecting", "Ending session", "Waiting for final session usage…");
  const event = { type: "session.close", event_id: `event_${crypto.randomUUID()}` };
  try {
    events.send(JSON.stringify(event));
    logEvent(event.type, { event_id: event.event_id }, "client");
    closingTimer = window.setTimeout(() => disconnect("Session finalization timed out; final usage is unconfirmed."), 5000);
  } catch {
    disconnect("Could not close the session gracefully; final usage is unconfirmed.");
  }
}

function disconnect(detail = "Start voice when you’re ready.") {
  cleanup(); connectButton.disabled = false; connectButton.textContent = "Start voice";
  setVoiceStatus("idle", "Ready to review", detail);
}

$("#back").addEventListener("click", () => {
  closeSession(); review = null; browserUrl = ""; latestSelectionContext = "";
  void invoke("hide_review_browser"); workspace.setAttribute("hidden", ""); setup.removeAttribute("hidden");
});
window.addEventListener("beforeunload", cleanup);

const IMPORTANT_EVENT_FIELDS = [
  "event_id", "client_event_id", "session_id", "response_id", "item_id", "delegation_id", "offset_ms",
  "call_id", "name", "status", "reason", "target", "role",
];

function logEvent(type: string, payload: Record<string, unknown>, direction: "server" | "client" | "app") {
  const timestamp = new Date();
  void invoke<string>("append_event_log", {
    entry: {
      timestamp: timestamp.toISOString(),
      direction,
      eventType: type,
      payload: safeLogPayload(payload),
    },
  }).then((path) => {
    if (!logFilePath) {
      logFilePath = path;
      const pathLabel = $("#log-path") as HTMLElement;
      pathLabel.textContent = path;
      pathLabel.title = path;
    }
  }).catch((error) => console.error("Could not persist event log", error));

  const log = $("#event-log");
  log.querySelector(".event-empty")?.remove();
  const entry = document.createElement("article");
  const time = timestamp.toLocaleTimeString([], { hour12: false, hour: "2-digit", minute: "2-digit", second: "2-digit" });
  const details = eventDetails(payload);
  entry.className = `event event-${eventKind(type)} direction-${direction}`;
  entry.innerHTML = `<div><time>${time}</time><span>${direction}</span></div><strong>${escapeHtml(type)}</strong>${details ? `<pre>${escapeHtml(details)}</pre>` : ""}`;
  log.append(entry);
  log.scrollTop = log.scrollHeight;
}

function safeLogPayload(payload: Record<string, unknown>) {
  return sanitizeLogValue(structuredClone(payload)) as Record<string, unknown>;
}

function sanitizeLogValue(value: unknown, key = ""): unknown {
  if (typeof value === "string") {
    if (key === "audio" || key === "delta") return `[${value.length} characters omitted]`;
    if (value.length > 80_000) return `${value.slice(0, 80_000)}\n[truncated in log]`;
    return value;
  }
  if (Array.isArray(value)) return value.map((item) => sanitizeLogValue(item));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([childKey, child]) => [childKey, sanitizeLogValue(child, childKey)]));
  }
  return value;
}

function eventDetails(payload: Record<string, unknown>) {
  const details: Record<string, unknown> = {};
  for (const field of IMPORTANT_EVENT_FIELDS) {
    if (payload[field] !== undefined) details[field] = payload[field];
  }
  const delegation = payload.delegation as Record<string, unknown> | undefined;
  if (delegation) for (const field of ["id", "target"]) {
    if (delegation[field] !== undefined) details[`delegation.${field}`] = delegation[field];
  }
  const error = payload.error as Record<string, unknown> | undefined;
  if (error?.message) details.error = error.message;
  const delta = payload.delta;
  if (typeof delta === "string" && delta.length < 180) details.delta = delta;
  return Object.keys(details).length ? JSON.stringify(details, null, 2) : "";
}

function eventKind(type: string) {
  if (type.includes("delegation") || type.includes("function_call") || type.includes("tool")) return "tool";
  if (type.includes("error") || type.includes("failed")) return "error";
  if (type.includes("session")) return "session";
  if (type.includes("turn") || type.includes("transcript")) return "turn";
  return "response";
}

function clearEvents() {
  $("#event-log").innerHTML = `<p class="event-empty">Start voice to see API activity.</p>`;
}
$("#clear-events").addEventListener("click", clearEvents);

function escapeHtml(text: string) {
  const node = document.createElement("span"); node.textContent = text; return node.innerHTML;
}
