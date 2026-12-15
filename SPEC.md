# Live Code Review

Build a macOS demo application named `live-code-review`: a voice-interaction code review assistant powered by GPT-Live.

## Documentation

Use the current [GPT-Live guide](https://developers.openai.com/api/docs/guides/live) and [WebRTC quickstart](https://developers.openai.com/api/docs/guides/voice-webrtc?api=live).

## Product goal

The user starts the app with a public GitHub pull request URL. The app initializes an AI agent with:

- The pull request description
- The full pull request diff
- A working copy of the repository checked out to `main`, not the PR branch, for safety

The app displays the pull request in an embedded browser/WebView and starts a continuously listening voice assistant. The assistant can see the current embedded-browser viewport and answer questions as if it were another engineer looking over the user's shoulder. For example, if the user asks, “Why is this function defined here?”, the assistant should use the visible code and available PR/repository context to answer.

The application is a demo rather than a production-grade product.

## Platform and technology

- Target macOS only for now.
- Use Rust.
- Use Tauri for the minimal desktop UI and embedded browser experience.
- Use the local Goose ACP server (`goose acp`) as the sole delegated code-review backend.
- Use the published `oi-kit-providers` crate to create GPT-Live WebRTC sessions.
- Use the GPT-Live model `gpt-live-1.1`.
- Authenticate with an API key read from `OPENAI_API_KEY`.
- Use continuous listening rather than push-to-talk.

## Browser and viewport context

Use an embedded browser/WebView rather than observing an external browser. This keeps the prototype simpler and gives the application direct ownership of the viewport.

GPT-Live does not accept image pixels directly. Capture page state in the application and provide compact text context to GPT-Live. Prefer visible DOM/accessibility text when the embedded page permits access, with the current URL, selected file, PR metadata, and full patch as the fallback. A future vision-capable backend may analyze screenshots and append a conversational text description.

## GitHub and repository handling

- Support public repositories only.
- Shell out to the installed `gh` CLI for GitHub access and PR metadata.
- Clone repositories into an app-owned directory.
- Check out `main`, never the pull request branch.
- Keep the assistant read-only.
- The assistant does not need to execute tests or other repository commands.
- Conversation is the only output; do not create GitHub review comments.

## Initial proof of concept

Before implementing the complete code-review workflow, build a small PoC proving the GPT-Live API integration works.

The PoC should include:

- A minimal Tauri UI
- A Rust backend
- Connection to `gpt-live-1.1`
- Authentication through `OPENAI_API_KEY`
- Continuous microphone input
- Spoken model responses
- A basic conversational agent with no tool access
- Simple connection and session status in the UI

The PoC explicitly excludes:

- Delegated code-review reasoning
- Agent tools
- GitHub integration
- Repository cloning or inspection
- PR context
- Embedded browsing
- Viewport captures
- Code-review-specific behavior

These features will be added incrementally after the basic voice conversation is proven.
