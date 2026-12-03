# Runs in a private session. File data uses fd 4 while stdout in the reader
# carries two short control messages to the watchdog.
path=$1
limit=$2
open_seconds=$3
transfer_seconds=$4
launcher=$5
set +m

private_session() {
    IFS= read -r process < "/proc/$$/stat" || return 1
    # Strip the command name, which can contain spaces and parentheses.
    set -- ${process##*) }
    [ "$2" = "$launcher" ] && [ "$3" = "$$" ] && [ "$4" = "$$" ]
}

if ! private_session; then
    printf '%s\n' 'Could not isolate and supervise the Docker reader' >&2
    exit 1
fi
if timeout --foreground 0 true >/dev/null 2>&1; then
    timer=gnu
elif command -v busybox >/dev/null 2>&1; then
    timer=busybox
else
    printf '%s\n' 'Docker reading requires GNU timeout or BusyBox ash' >&2
    exit 1
fi

reject() {
    printf '%s\n' "$1" >&2
    exit 1
}

read_source() {
    trap 'printf "failed\n"' EXIT
    trap 'exit 1' TERM
    parent=${path%/*}
    parent=${parent:-/}
    name=${path##*/}
    [ -n "$name" ] || reject 'Only regular files can be read'
    cd -P "$parent" || exit 1
    file=./$name
    directory=$(stat -Lc '%d:%i' -- .) || exit 1
    format='%s:%f:%d:%i:%y:%z'
    before=$(stat -c "$format" -- "$file") || exit 1
    size=${before%%:*}
    mode=${before#*:}
    mode=${mode%%:*}
    case "$size" in
        ''|*[!0-9]*) reject 'Invalid source file size' ;;
    esac
    case "$mode" in
        8[0-9a-f][0-9a-f][0-9a-f]) ;;
        *) reject 'Only regular files can be read' ;;
    esac

    unchanged() {
        [ "$before" = "$(stat -Lc "$format" -- /proc/self/fd/3)" ] &&
        [ "$before" = "$(stat -c "$format" -- "$file")" ] &&
        [ "$directory" = "$(stat -Lc '%d:%i' -- "$parent")" ]
    }
    # Check the actual descriptor and visible file before any data goes out.
    # A FIFO open must be interrupted by the default signal action.
    trap - TERM
    exec 3< "$file" || exit 1
    trap 'exit 1' TERM
    unchanged || reject 'The source file changed before reading'
    printf 'opened\n' || exit 1
    printf '%s\n' "$size" >&4 || exit 1
    if [ "$limit" = '-' ]; then
        cat <&3 >&4 || exit 1
    else
        head -c "$limit" <&3 >&4 || exit 1
    fi
    unchanged || reject 'The source file changed during reading'
    trap - EXIT
    printf 'done\n'
}

timed_line() {
    if [ "$timer" = gnu ]; then
        timeout --foreground "$1" sh -c 'IFS= read -r line && printf "%s\n" "$line"'
    else
        busybox sh -c 'IFS= read -r -t "$1" line && printf "%s\n" "$line"' jwm-reader "$1"
    fi
}

expect() {
    line=$(timed_line "$2") || {
        printf '%s\n' "$3" >&2
        # Process group 0 is this verified private session. No numeric PID
        # is retained or signalled by the watchdog.
        kill -s TERM 0
        exit 1
    }
    [ "$line" = "$1" ]
}

exec 4>&1
# Let the session leader reap both ends of the pipe after the watchdog
# terminates the reader. The pipeline subshells retain default SIGTERM.
trap ':' TERM
read_source | (
    exec 4>&-
    expect opened "$open_seconds" 'Timed out opening the Docker source' &&
    expect done "$transfer_seconds" 'Timed out reading the Docker source'
) || exit 1
printf 'verified\n' >&4
