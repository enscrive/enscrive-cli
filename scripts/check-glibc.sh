#!/usr/bin/env bash
# check-glibc.sh MAX FILE...    fail when a program needs a glibc newer than MAX
# A program built on a new Linux may name functions that an older one does not have, and then it does not start there.
set -euo pipefail
export LC_ALL=C
max=${1:?usage: check-glibc.sh MAX FILE...}; shift
[ $# -gt 0 ] || { echo "check-glibc: no file given" >&2; exit 2; }
bad=0
for file in "$@"; do
  symbols=$(objdump -T "$file" | sed -nE 's/.*[( ]GLIBC_([0-9]+(\.[0-9]+)+)\)? +([^ ]+)$/\1 \3/p' | sort -uV)
  # Nothing found means the check does not see, not that all is well.
  [ -n "$symbols" ] || { echo "$file: no glibc version found" >&2; exit 2; }
  needs=$(tail -1 <<<"$symbols" | cut -d' ' -f1)
  if [ "$(printf '%s\n%s\n' "$needs" "$max" | sort -V | tail -1)" = "$max" ]; then
    echo "$file: needs glibc $needs, allowed is $max"
  else
    bad=1
    echo "$file: needs glibc $needs, but may need at most $max:" >&2
    while read -r version name; do
      [ "$(printf '%s\n%s\n' "$version" "$max" | sort -V | tail -1)" = "$max" ] || echo "  $name ($version)" >&2
    done <<<"$symbols"
  fi
done
exit $bad
