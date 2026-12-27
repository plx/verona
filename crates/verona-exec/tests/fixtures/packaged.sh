#!/bin/sh
# One offline fixture for the process, worker and scheduled-call tests (#1591).
set -eu
case "$1" in
    literal)
        test -z "${HOME+x}${USER+x}${VERONA_LOG_PRIVATE+x}${OPENAI_API_KEY+x}"
        printf '%s\n%s\n' "$PWD" "$2"
        /bin/cat
        printf 'private diagnostics' >&2
        ;;
    isolated)
        test -z "${HOME+x}${USER+x}${VERONA_LOG_PRIVATE+x}${OPENAI_API_KEY+x}"
        if (IFS= read -r inherited <&9); then exit 19; fi
        if /bin/cat "$2"; then exit 20; fi
        if (printf 'changed' > forbidden); then exit 21; fi
        printf '%s\n%s' "$PWD" "$3"
        ;;
    simultaneous)
        /usr/bin/head -c 131072 /dev/zero
        /usr/bin/head -c 131072 /dev/zero >&2
        /bin/cat
        ;;
    overflow)
        while :; do printf 'overflow'; done
        ;;
    diagnostic-overflow)
        while :; do printf 'diagnostic overflow' >&2; done
        ;;
    marker)
        printf 'started\n' >> "$2"
        /bin/sleep 30
        printf 'finished\n' >> "$2"
        ;;
    background)
        (/bin/sleep 1; printf 'survived' > "$2") &
        printf 'leader exited'
        ;;
    idle)
        /bin/sleep 30
        ;;
    wire)
        # Receive a compact JSON document up to EOF. Return only the host id.
        request=
        IFS= read -r request || :
        case "$request" in
            *'"arguments":{"path":"final"}'*) ;;
            *) exit 23 ;;
        esac
        call=${request#*'"call":"'}
        call=${call%%'"'*}
        printf '{"version":1,"call":"%s","status":"ok","value":"checked"}' "$call"
        printf 'private diagnostics' >&2
        ;;
    *) exit 22 ;;
esac
