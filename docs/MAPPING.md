# Mapping: Symphony SPEC → this implementation

This build follows the [OpenAI Symphony SPEC](https://github.com/openai/symphony/blob/main/SPEC.md)
with three deliberate substitutions. This document records how the language-agnostic
spec concepts map onto the concrete technologies used here, so the implementation can be
reviewed against both the spec and the upstream protocols/APIs.

## 1. Language: Rust

- Async runtime: **Tokio**.
- The orchestrator is the single mutator of scheduling state; workers report outcomes
  back over an `mpsc` channel, mirroring the spec's single-authority model (SPEC §7).

## 2. Coding agent: GitHub Copilot via ACP (replaces Codex app-server)

| Spec concept (Codex)            | This build (Copilot)                                  |
| ------------------------------- | ----------------------------------------------------- |
| `codex` front-matter block      | `copilot` front-matter block                          |
| `codex app-server` (default)    | `copilot --acp` (default `copilot.command`)           |
| Codex app-server stdio protocol | **ACP (Agent Client Protocol)**, JSON-RPC 2.0 / stdio |
| `thread_id` (Codex thread)      | ACP `sessionId` from `session/new`                    |
| `turn_id` (Codex turn)          | per-turn sequence counter (1-based)                   |
| `session_id = <thread>-<turn>`  | `<acp_session_id>-<turn_seq>` (SPEC §4.2 preserved)   |
| Approval/sandbox pass-through   | `copilot.approval_policy` / `copilot.sandbox`         |

- Symphony is the ACP **client**; Copilot is the ACP **server**. Symphony owns the
  session lifecycle: `initialize` → `session/new` (cwd = workspace) → `session/prompt`
  turns with streamed `session/update` notifications → `stop`.
- The first turn sends the full rendered prompt; continuation turns send only guidance on
  the same session (SPEC §10.2 / §7.1).
- ACP message shapes are isolated in `src/agent.rs` and documented inline, because the
  protocol is the source of truth and may drift (SPEC §10).

## 3. Issue tracker: GitHub Projects v2 (replaces Linear)

| Spec concept (Linear)               | This build (GitHub Projects v2)                          |
| ----------------------------------- | -------------------------------------------------------- |
| `tracker.kind: linear`              | `tracker.kind: github`                                   |
| `tracker.endpoint` (Linear GraphQL) | `https://api.github.com/graphql`                         |
| `tracker.api_key` / `LINEAR_API_KEY`| `tracker.token` / `GITHUB_TOKEN` (or `GH_TOKEN`)         |
| `tracker.project_slug`              | `tracker.owner` + `tracker.project_number`               |
| Issue workflow `state`              | Projects v2 single-select **Status** field option        |
| `priority` (Linear field)           | Projects v2 single-select **Priority** field → integer   |
| `identifier` (e.g. `ABC-123`)       | `<owner>/<repo>#<number>` (e.g. `acme/web#42`)           |
| `id`                                | GitHub issue GraphQL node ID                             |
| `blocked_by` (inverse `blocks`)     | GitHub **native issue dependencies** (blocked-by)        |
| `labels`                            | GitHub issue labels (trimmed + lowercased)               |

- The board is repo-agnostic: all issues on the configured Projects v2 board are
  candidates, regardless of which repository they live in.
- The configurable field names (`status_field`, `priority_field`) default to `Status`
  and `Priority`.
- GraphQL query construction is isolated and unit-tested with mocked responses, because
  the GitHub schema can drift (SPEC §11.2).

## Scope and extension seams

This build targets **Section 18.1 Core Conformance** only. Two optional extensions are
intentionally deferred but the architecture preserves seams for them:

- **HTTP server / dashboard (SPEC §13.7):** the orchestrator keeps a serializable
  runtime-snapshot data model (`domain::OrchestratorState`) that a future `/api/v1/state`
  endpoint can render.
- **`github_graphql` client-side agent tool** (the `linear_graphql` analog, SPEC §10.5):
  the ACP client has a seam to advertise client-side tools during session startup.
- The tracker is defined behind an `IssueTracker` trait so additional adapters can be
  added later.
