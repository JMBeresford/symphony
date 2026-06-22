---
# Symphony workflow contract (GitHub Projects v2 + Copilot ACP).
# This file is repository-owned and version-controlled. Symphony watches it and
# re-applies most settings live (SPEC §6.2). See docs/MAPPING.md for the Linear->GitHub
# and Codex->Copilot mappings.

tracker:
  kind: github
  # Auth token: a literal or a $VAR reference. If omitted, GITHUB_TOKEN / GH_TOKEN are used.
  token: $GITHUB_TOKEN
  # The org/user that owns the Projects v2 board, plus the board number.
  owner: acme
  project_number: 7
  # Projects v2 single-select fields that map to issue state and priority.
  status_field: Status
  priority_field: Priority
  # An issue must carry every required label (case-insensitive) to be dispatched.
  required_labels: []
  # Status option names treated as dispatchable / terminal.
  active_states: ["Todo", "In Progress"]
  terminal_states: ["Done", "Closed", "Cancelled", "Canceled", "Duplicate"]

polling:
  interval_ms: 30000

workspace:
  # ~ and $VAR are expanded; relative paths resolve against this file's directory.
  root: ~/symphony_workspaces

hooks:
  # Runs once when a new per-issue workspace directory is created. Failure aborts creation.
  after_create: |
    git clone https://github.com/acme/web.git . || true
  # Runs before each agent attempt. Failure aborts the attempt.
  before_run: |
    git fetch --all --prune || true
  timeout_ms: 60000

agent:
  max_concurrent_agents: 4
  max_turns: 20
  max_retry_backoff_ms: 300000
  # Optional per-state concurrency overrides (state names are matched case-insensitively).
  max_concurrent_agents_by_state:
    In Progress: 2

copilot:
  # Launched via `bash -lc` in the workspace directory. Must speak ACP over stdio.
  command: copilot --acp
  turn_timeout_ms: 3600000
  read_timeout_ms: 5000
  stall_timeout_ms: 300000
---
You are working on a GitHub issue assigned to this engineering workflow.

## Issue
- **{{ issue.identifier }}**: {{ issue.title }}
- State: {{ issue.state }}
{% if issue.url %}- Link: {{ issue.url }}{% endif %}

{% if issue.description %}### Description
{{ issue.description }}
{% endif %}

{% if issue.labels.size > 0 %}Labels: {% for label in issue.labels %}`{{ label }}`{% unless forloop.last %}, {% endunless %}{% endfor %}{% endif %}

{% if attempt %}
This is a continuation/retry run (attempt {{ attempt }}). Review what has already been
done in this workspace and continue toward completion rather than starting over.
{% else %}
This is the first run for this issue. Implement the change, validate it, and open a pull
request. Move the issue to the next handoff state when your work is ready for review.
{% endif %}

Work only inside this workspace. When the task is complete (or handed off for review),
summarize what you changed and why.
