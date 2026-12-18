#!/usr/bin/env bash
# commit-msg hook: this repository's commits carry no AI-tool attribution trailers.
#
# The tool names are spelled with a character class (e.g. "x[y]z") so that this file
# itself never contains the strings it rejects.
set -euo pipefail
msg_file=${1:?usage: check-commit-msg.sh COMMIT_MSG_FILE}

pattern='co-authored-by:.*(cl[a]ude|anthr[o]pic)|noreply@anthr[o]pic\.com|generated with \[?cl[a]ude|cl[a]ude\.ai/(code|chat)|cl[a]ude-session'
if grep -Eiq "$pattern" "$msg_file"; then
    echo "commit-msg: AI-tool attribution found in the commit message; remove it (repository policy)." >&2
    exit 1
fi
