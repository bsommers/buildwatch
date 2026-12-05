#!/bin/sh
# buildwatch Unix probe (Linux, macOS). Owned by WP3.
#
# Sent on stdin to `sh -s -- [LOCK_FILE...]`; the script itself contains no interpolated values.
# The optional arguments are the host's configured lock files (`verify_lock`, `lock_files`),
# passed as quoted argv by the transport; a leading `~/` is expanded here.
#
# Read-only: it writes no files, sends no signals and changes no state. Every command's stderr
# is discarded and failures leave a section empty rather than aborting the run.
#
# Output (docs/PLAN.md section 4): sections introduced by `@@bw section=<name> v=<n>`, each
# ending in a line `@end` so the parser can tell a complete section from a truncated one.
# Formats (v=1), parsed by src/probe/parse_unix.rs and src/sessions/tmux.rs:
#   metrics        `os: <uname -s>`, `loadavg: ...`, `ncpu: N`, Linux `MemTotal:`/`MemAvailable:`
#                  lines, macOS `memsize: N` and `vm_stat` output, then `df -P -k -l` output.
#   procs          `pid ppid pgid elapsed lstart(5 words) args...` rows (elapsed: seconds on
#                  Linux, `etime` on macOS; lstart exactly as `LC_ALL=C ps -o lstart= -p PID`
#                  prints it, host-local time, which the session stop path re-checks before
#                  every signal), then `@cwd <pid> <path>` for build-like and claude processes,
#                  and on Linux `@ticks <pid> <starttime>` for the same processes
#                  (`/proc/<pid>/stat` field 22, clock ticks since boot: Claude Code's
#                  `procStart` there).
#   locks          `<pid>\t<configured path>` per lock holder.
#   tmux_sessions  `tmux list-sessions -F` rows (tab separated).
#   tmux_panes     `tmux list-panes -a -F` rows (tab separated).
#   claude_files   `<pid>\t<json>` per ~/.claude/sessions/<pid>.json (first 16 KiB, newlines
#                  removed). `*.key` files are never read.
#   claude_procs   `<pid>\t<cwd or ->\t<newest transcript mtime (epoch s) or ->` per claude
#                  process (fallback scan for versions without session files).

LC_ALL=C
export LC_ALL
os=$(uname -s 2>/dev/null)
if [ "$os" = Darwin ]; then
    # Non-interactive ssh on macOS gets only the system PATH (tmux lives in Homebrew).
    PATH="/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:$PATH:/usr/sbin:/sbin"
else
    PATH="$PATH:/usr/local/bin:/usr/sbin:/sbin"
fi
export PATH
cdir="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"

# Processes whose cwd matters (build-like and Claude Code), matched against args.
interesting='(^|[/ ])(cargo|cargo-[a-z]+|rustc|flock|claude)( |$)|verify[.]sh|claude-code/cli[.]js'

cwd_of() {
    # $1 = pid. Linux only; macOS uses lsof instead.
    readlink "/proc/$1/cwd" 2>/dev/null
}

mtime_of() {
    if [ "$os" = Darwin ]; then
        stat -f %m "$1" 2>/dev/null
    else
        stat -c %Y "$1" 2>/dev/null
    fi
}

# ---------------------------------------------------------------------------------------------
echo '@@bw section=metrics v=1'
printf 'os: %s\n' "$os"
if [ "$os" = Darwin ]; then
    printf 'loadavg: %s\n' "$(sysctl -n vm.loadavg 2>/dev/null)"
    printf 'ncpu: %s\n' "$(sysctl -n hw.ncpu 2>/dev/null)"
    printf 'memsize: %s\n' "$(sysctl -n hw.memsize 2>/dev/null)"
    vm_stat 2>/dev/null
else
    printf 'loadavg: %s\n' "$(cat /proc/loadavg 2>/dev/null)"
    printf 'ncpu: %s\n' "$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null)"
    grep -E '^(MemTotal|MemAvailable|MemFree|Buffers|Cached):' /proc/meminfo 2>/dev/null
fi
df -P -k -l 2>/dev/null
echo '@end'

# ---------------------------------------------------------------------------------------------
if [ "$os" = Darwin ]; then
    ps_out=$(ps -axo pid=,ppid=,pgid=,etime=,lstart=,args= 2>/dev/null | cut -c 1-640)
else
    ps_out=$(ps -eo pid=,ppid=,pgid=,etimes=,lstart=,args= 2>/dev/null | cut -c 1-640)
fi
# Leading columns up to args: pid ppid pgid elapsed `Thu Dec  4 10:00:00 2026`.
lead='^ *[0-9]+ +[0-9]+ +[0-9]+ +[0-9:-]+ +[A-Za-z]+ +[A-Za-z]+ +[0-9]+ +[0-9:]+ +[0-9]+ *'
pids=$(printf '%s\n' "$ps_out" | awk -v re="$interesting" -v lead="$lead" '{
    a = $0; sub(lead, "", a)
    if (a ~ re) print $1 }')
claude_pids=$(printf '%s\n' "$ps_out" | awk -v lead="$lead" '{
    a = $0; sub(lead, "", a)
    split(a, w, " "); n = w[1]; sub(/.*\//, "", n)
    if (n == "claude" || a ~ /claude-code\/cli[.]js/) print $1 }')

echo '@@bw section=procs v=1'
printf '%s\n' "$ps_out" | awk 'NF > 0'
if [ "$os" = Darwin ]; then
    if [ -n "$pids" ]; then
        plist=$(printf '%s\n' "$pids" | paste -s -d , -)
        lsof -a -d cwd -p "$plist" -Fpn 2>/dev/null |
            awk '/^p/ { p = substr($0, 2) } /^n/ { print "@cwd " p " " substr($0, 2) }'
    fi
else
    for p in $pids; do
        c=$(cwd_of "$p")
        [ -n "$c" ] && printf '@cwd %s %s\n' "$p" "$c"
    done
    # comm (field 2) may hold spaces and parens: drop through the last ") ", then field 22 of
    # the line is field 20 of the rest.
    for p in $pids $claude_pids; do
        t=$(awk '{ sub(/^.*\) /, ""); print $20 }' "/proc/$p/stat" 2>/dev/null)
        case $t in '' | *[!0-9]*) ;; *) printf '@ticks %s %s\n' "$p" "$t" ;; esac
    done
fi
echo '@end'

# ---------------------------------------------------------------------------------------------
echo '@@bw section=locks v=1'
for l in "$@"; do
    case $l in
        '~/'*) f="$HOME/${l#'~/'}" ;;
        *) f=$l ;;
    esac
    [ -e "$f" ] || continue
    if [ -r /proc/locks ]; then
        ino=$(stat -L -c %i "$f" 2>/dev/null)
        [ -n "$ino" ] || continue
        # `1: FLOCK  ADVISORY  WRITE 1234 00:1f:5678 0 EOF`; `->` lines are waiters, not holders.
        awk -v ino="$ino" -v path="$l" '$2 != "->" {
            n = split($6, d, ":"); if (d[n] == ino) printf "%s\t%s\n", $5, path }' /proc/locks
    else
        lsof -t -- "$f" 2>/dev/null | while read -r p; do printf '%s\t%s\n' "$p" "$l"; done
    fi
done
echo '@end'

# ---------------------------------------------------------------------------------------------
# tmux prints a literal tab in a -F format as `_`, so the formats (crate::sessions::tmux
# LIST_SESSIONS_FORMAT / LIST_PANES_FORMAT) use `|BWT|` and it is turned into a tab here.
tabs() {
    awk '{ gsub(/[|]BWT[|]/, "\t"); print }'
}

echo '@@bw section=tmux_sessions v=1'
tmux list-sessions -F '#{session_name}|BWT|#{session_windows}|BWT|#{session_attached}|BWT|#{session_created}' 2>/dev/null | tabs
echo '@end'

echo '@@bw section=tmux_panes v=1'
tmux list-panes -a -F '#{session_name}|BWT|#{window_index}|BWT|#{pane_index}|BWT|#{pane_pid}' 2>/dev/null | tabs
echo '@end'

# ---------------------------------------------------------------------------------------------
echo '@@bw section=claude_files v=1'
for f in "$cdir"/sessions/*.json; do
    [ -f "$f" ] && [ ! -L "$f" ] || continue
    b=${f##*/}
    p=${b%.json}
    case $p in '' | *[!0-9]*) continue ;; esac
    printf '%s\t' "$p"
    head -c 16384 "$f" 2>/dev/null | tr -d '\r\n'
    printf '\n'
done
echo '@end'

# ---------------------------------------------------------------------------------------------
echo '@@bw section=claude_procs v=1'
for p in $claude_pids; do
    if [ "$os" = Darwin ]; then
        c=$(lsof -a -d cwd -p "$p" -Fn 2>/dev/null | awk '/^n/ { print substr($0, 2); exit }')
    else
        c=$(cwd_of "$p")
    fi
    m=
    if [ -n "$c" ]; then
        slug=$(printf '%s' "$c" | sed 's/[^A-Za-z0-9]/-/g')
        newest=$(ls -t "$cdir/projects/$slug"/*.jsonl 2>/dev/null | head -n 1)
        [ -n "$newest" ] && m=$(mtime_of "$newest")
    fi
    printf '%s\t%s\t%s\n' "$p" "${c:--}" "${m:--}"
done
echo '@end'
exit 0
