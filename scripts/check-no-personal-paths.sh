#!/usr/bin/env bash
# Fail if a staged text file contains an absolute home-directory path (it would leak a
# username into a public repository). Called by pre-commit with the changed files.
set -uo pipefail
status=0
for f in "$@"; do
    [ -f "$f" ] || continue
    grep -Iq . "$f" 2>/dev/null || continue # skip binary files
    if grep -nE '(/home/[a-z_][a-z0-9_-]*/|/Users/[A-Za-z][A-Za-z0-9_-]*/)' "$f" | grep -vE '/home/(user|runner)/'; then
        echo "^^ $f: absolute home-directory path (use a relative path or a temp dir)" >&2
        status=1
    fi
done
exit $status
