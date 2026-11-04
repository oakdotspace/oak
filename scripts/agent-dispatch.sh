#!/usr/bin/env bash
# SPIKE: hand a task to the agent runner (.oak/workflows/agent.yml). Starts a
# branch off main whose description is the prompt, publishes it, and triggers
# the agent workflow at that exact head.
#
# Usage: scripts/agent-dispatch.sh "<prompt>"
#
# The first line of the prompt names the branch. Run it from a clean checkout.
# Until agent.yml reaches main, AGENT_WORKFLOW_FILE points at a copy to commit
# onto the task branch, since workflows are read at the triggering commit.
#
# Follow it with:
#   oak ci runs --limit 5
#   oak ci logs RUN_ID
#   oak switch BRANCH         once the run is done, to see the result
set -euo pipefail

prompt="${1:?usage: agent-dispatch.sh \"<prompt>\"}"
workflow=".oak/workflows/agent.yml"

if [ -n "$(oak status --porcelain)" ]; then
  echo "checkout is dirty; oak start would carry those files onto the task" >&2
  exit 4
fi

oak start "${prompt%%$'\n'*}" --no-push --no-watch
branch="$(oak branch --show-current)"

if [ ! -f "$workflow" ]; then
  if [ -z "${AGENT_WORKFLOW_FILE:-}" ]; then
    echo "$workflow isn't on main yet; set AGENT_WORKFLOW_FILE to a copy" >&2
    exit 1
  fi
  cp "$AGENT_WORKFLOW_FILE" "$workflow"
  oak commit "$workflow"
fi

printf '%s\n' "$prompt" | oak desc --file -
oak push

head="$(oak hash)"
oak ci trigger --workflow agent --expected-commit "$head" \
  --idempotency-key "agent-$branch-$head" --json
