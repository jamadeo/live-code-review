# live-code-review

A macOS demo for reviewing public GitHub pull requests in a continuously listening conversation with GPT-Live.

## What it does

1. Accepts a public GitHub pull request URL.
2. Uses `gh` to load the PR description, metadata, changed files, and complete patch.
3. Clones the public repository into the app data directory and checks out the exact base commit in detached, read-only review state—never the PR branch.
4. Opens GitHub's **Files changed** view inside the application.
5. Starts a WebRTC conversation with [`gpt-live-1.1`](https://developers.openai.com/api/docs/models/gpt-live-1.1) via the [GPT-Live API](https://developers.openai.com/api/docs/guides/live).
6. Seeds the session with PR context and continuously appends compact viewport/page context through `session.thinking.append`.
7. Observes text highlighted in the native GitHub WebView and appends the selection, URL, and best-effort file/line information as passive context.
8. Handles `session.delegation.created` by using recent speech transcript events to build a request for the ACP backend (`goose acp`). Streams agent/tool/permission events into the UI and returns spoken results through `session.commentary.append`.
9. Displays outstanding agent delegations in a separate pending-call section and removes each one when GPT-Live acknowledges or rejects its result.
10. Displays a live protocol event log, with agent, delegation, function-call, and tool events highlighted.
11. Persists the full structured event stream as JSON Lines in the macOS application log directory.

GPT-Live 1.1 accepts audio and text, not images. The prototype therefore sends text context: the complete patch, PR metadata, selected-file state, page URL, and visible DOM text when the embedded page permits access. GitHub's cross-origin restrictions can prevent DOM extraction, in which case the full patch remains authoritative context.

## Requirements

- macOS
- Rust 1.95 or newer and Node.js/npm
- GitHub CLI (`gh`)
- Git
- An OpenAI project API key with access to `gpt-live-1.1`

Only public GitHub repositories are supported.

## Run

```sh
npm install
export OPENAI_API_KEY='...'
npm run tauri dev
```

Paste a public PR URL, click **Load review**, then **Start voice**. Headphones are recommended.

Events are appended to:

```text
~/Library/Logs/com.jackamadeo.live-code-review/live-events.jsonl
```

The exact resolved path is displayed above the in-app event log. **Clear UI** only clears the visible entries; it does not erase the persistent log. Large audio and text fields are truncated before being written.

## Prototype limitations

- GitHub sends `X-Frame-Options: deny`, so it cannot render in an HTML iframe. The app uses a native Tauri child WebView instead.
- The isolated GitHub WebView DOM is not directly read by the app. Selected files, URL state, metadata, and the complete patch are supplied as context.
- Very large PR context is truncated to stay within the GPT-Live session's 8,192-token startup input limit.
- This demo is read-only and does not run tests, modify code, or publish review comments.
- Delegated work runs through the configured local Goose ACP server and its available tools.
