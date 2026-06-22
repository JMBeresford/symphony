# Conformance & Trust/Safety Posture

The Symphony specification requires each implementation to document its selected
behavior for `implementation-defined` items and to state its trust and safety posture
explicitly (SPEC §1, §10.5, §15). This document records those choices for this build.

## Conformance scope

- Target: **Section 18.1 Core Conformance**.
- Out of scope for this build (deferred extensions, architected for but not implemented):
  the HTTP server / dashboard (SPEC §13.7) and the `github_graphql` client-side agent
  tool (the `linear_graphql` analog, SPEC §10.5).

## Trust boundary (SPEC §15.1)

This implementation targets **trusted environments** and runs with a **high-trust**
agent posture by default:

- Copilot tool-execution and file-change permission requests are **auto-approved** for
  the session (`approval_auto_approved` events are emitted for observability).
- `user-input-required` turns are treated as a **hard failure** of the run attempt; a run
  never stalls indefinitely waiting for operator input (SPEC §10.5).
- Unsupported dynamic tool calls return a tool failure to the agent and the session
  continues, rather than stalling (SPEC §10.5).

Operators deploying in less-trusted environments SHOULD tighten this posture (see
*Hardening* below). The approval and sandbox settings are pass-through to Copilot via
`copilot.approval_policy` and `copilot.sandbox`.

## Filesystem safety (SPEC §15.2) — enforced

- The coding agent's working directory is always the per-issue workspace path.
- Workspace directory names are sanitized: only `[A-Za-z0-9._-]` is allowed; every other
  character is replaced with `_`.
- Before an agent launch, the workspace path is validated to be contained within the
  configured `workspace.root` (component-wise prefix check); out-of-root paths are
  rejected.

## Secrets (SPEC §15.3)

- `$VAR` indirection is supported for config values (e.g. `tracker.token: $GITHUB_TOKEN`).
- Tokens and secret environment values are never logged. Presence is validated without
  printing the value.

## Hooks (SPEC §15.4)

- Workspace hooks are arbitrary shell scripts from `WORKFLOW.md` and are treated as fully
  trusted configuration. They run inside the workspace directory.
- Every hook is bounded by `hooks.timeout_ms`. Hook output is truncated in logs.

## Implementation-defined choices

| Item                              | Choice in this build                                            |
| --------------------------------- | --------------------------------------------------------------- |
| Approval policy default           | Auto-approve (high-trust)                                       |
| Sandbox policy default            | Pass-through to Copilot; none added beyond Copilot/host OS       |
| `user-input-required` handling    | Fail the run attempt immediately                                |
| `session_id` composition          | `<acp_session_id>-<turn_seq>`                                   |
| Existing non-dir at workspace path| Fail safely (do not delete)                                     |
| Workspace population              | Via `after_create` / `before_run` hooks (e.g. `git clone`)      |

## Hardening guidance (SPEC §15.5)

This build does not mandate a single hardening posture. For less-trusted deployments,
operators SHOULD consider: tightening Copilot approval/sandbox settings; adding external
isolation (container/VM, network restrictions, separate credentials); filtering which
issues/projects/labels are eligible for dispatch; and minimizing the credentials,
filesystem paths, and network destinations available to the agent.
