# Symphony

Symphony is a long-running automation service that continuously reads work from an issue
tracker, creates an isolated workspace for each issue, and runs a coding-agent session
for that issue inside the workspace.

This is a **Rust** implementation of the
[OpenAI Symphony specification](https://github.com/openai/symphony/blob/main/SPEC.md)
with three deliberate substitutions:

- **Coding agent:** GitHub **Copilot** via the **Agent Client Protocol (ACP)**
  (`copilot --acp`) instead of the Codex app-server.
- **Issue tracker:** **GitHub Projects v2** (read over the GitHub GraphQL API) instead of
  Linear.
- **Language:** Rust (Tokio async runtime).

See [`docs/MAPPING.md`](docs/MAPPING.md) for the full concept mapping and
[`docs/CONFORMANCE.md`](docs/CONFORMANCE.md) for the trust/safety posture and the list of
implementation-defined choices.

## How it works

On each poll tick the orchestrator:

1. reconciles active runs (stall detection + tracker state refresh),
2. validates configuration,
3. fetches candidate issues from the GitHub Projects v2 board,
4. sorts them by dispatch priority, and
5. dispatches eligible issues up to the configured concurrency, launching a Copilot ACP
   session in each issue's per-issue workspace.

The orchestrator is the single authority that mutates scheduling state; workers report
outcomes back over a channel. Failed attempts are retried with exponential backoff;
normal exits schedule a short continuation re-check.

## Requirements

- Rust (stable toolchain) and Cargo.
- The [GitHub Copilot CLI](https://github.com/github/copilot-cli) (`copilot`) available on
  `PATH` and authenticated, supporting `copilot --acp`.
- A GitHub token with access to the target Projects v2 board, provided via `GITHUB_TOKEN`
  (or `GH_TOKEN`), or referenced from `WORKFLOW.md`.

## Build & test

```bash
cargo build
cargo test
```

## Usage

```bash
symphony            # uses ./WORKFLOW.md by default

symphony path/to/WORKFLOW.md   # explicit workflow path

symphony --validate            # check WORKFLOW.md + config, then exit (no polling, no agents)
```

`--validate` (alias `--dry-run`) loads the workflow, builds and validates the effective
configuration, prints a summary, and exits — without contacting GitHub or launching any
Copilot session. Use it to safely check a new or edited `WORKFLOW.md` before a real run.

Logging goes to stderr. Control verbosity with `RUST_LOG` (e.g. `RUST_LOG=debug`) and set
`SYMPHONY_LOG_JSON=1` for JSON-formatted logs.

## Configuration (`WORKFLOW.md`)

`WORKFLOW.md` is a repository-owned, version-controlled Markdown file with optional YAML
front matter (runtime config) and a Markdown body (the per-issue prompt template, rendered
with strict Liquid). Symphony watches the file and re-applies most settings live without a
restart.

A complete annotated example is provided in
[`WORKFLOW.example.md`](WORKFLOW.example.md). Key front-matter keys:

| Key                              | Purpose                                                        |
| -------------------------------- | -------------------------------------------------------------- |
| `tracker.kind`                   | `github` (required)                                            |
| `tracker.token`                  | Token or `$VAR`; defaults to `GITHUB_TOKEN` / `GH_TOKEN`       |
| `tracker.owner`                  | Org/user that owns the Projects v2 board (required)            |
| `tracker.project_number`         | Projects v2 board number (required)                            |
| `tracker.status_field`           | Single-select field used as issue state (default `Status`)     |
| `tracker.priority_field`         | Single-select field used as priority (default `Priority`)      |
| `tracker.active_states` / `terminal_states` | Status option names that gate dispatch/cleanup      |
| `polling.interval_ms`            | Poll cadence (default `30000`)                                 |
| `workspace.root`                 | Workspace root (`~`/`$VAR` expanded; default temp dir)         |
| `hooks.*`                        | `after_create` / `before_run` / `after_run` / `before_remove` |
| `agent.max_concurrent_agents` / `max_turns` / `max_retry_backoff_ms` | Concurrency & retry limits |
| `copilot.command`                | Agent launch command (default `copilot --acp`)                 |

## Scope

This build targets **Section 18.1 Core Conformance** of the spec. The optional HTTP
server/dashboard and the `github_graphql` client-side agent tool are intentionally
deferred but the architecture leaves seams for them (see `docs/MAPPING.md`).

## Project layout

```
src/
  domain/        normalized models (Issue, OrchestratorState, ...)
  workflow.rs    WORKFLOW.md discovery + front-matter/body parsing
  config/        typed config, $VAR/~ resolution, validation, dynamic reload
  prompt.rs      strict Liquid prompt rendering
  workspace.rs   sanitized per-issue workspaces, hooks, path-safety invariants
  tracker.rs     IssueTracker trait + GitHub Projects v2 GraphQL adapter
  agent.rs       Copilot ACP stdio client (sessions, turns, streaming events)
  orchestrator/  single-authority state machine: dispatch, reconcile, retry
  cli.rs         CLI parsing + host lifecycle
```
