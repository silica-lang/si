# Shared Renode invocation for the metal gates.  Every caller greps the
# transcript for '^0x…' register reads, which used to swallow the monitor's
# actual error text — a script that aborts on its first command reads as an
# empty sequence with no explanation (the 2026-07 nightly smoke failures).
#
#   renode_run RESC [TIMEOUT_SECONDS]
#
# Echoes the CR-stripped transcript on stdout for the caller to parse.  Monitor
# errors — and the whole transcript when not a single register read survived —
# are copied to stderr, which passes through $(…) and <(…) captures to the
# console, so a failing gate shows WHY.
renode_run() {
  local resc="$1" tmo="${2:-}" out
  local cmd=("$RENODE" --console --disable-xwt --plain -e "include @$resc")
  if [[ -n "$tmo" ]]; then cmd=(timeout "$tmo" "${cmd[@]}"); fi
  out="$("${cmd[@]}" </dev/null 2>&1 | tr -d '\r')" || true
  printf '%s\n' "$out"
  grep -E 'No such command|There was an error|\[ERROR\]' <<<"$out" >&2 || true
  if ! grep -qE '^0x[0-9A-Fa-f]{8}' <<<"$out"; then
    {
      echo "renode_run: no register reads in Renode's output — full transcript:"
      sed 's/^/  | /' <<<"$out"
    } >&2
  fi
}
