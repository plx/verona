#!/bin/sh
# A single compact json-stdio/v1 request from the scripted review (#1597).
# Its lines are positive integers checked by the host before launch.
set -eu
request=
IFS= read -r request || :
call=${request#*'"call":"'}
call=${call%%'"'*}
lines=${request#*'"lines":['}
lines=${lines%%']'*}
case "$lines" in
    ''|*[!0-9,]*) exit 2 ;;
esac
count=1
while [ "${lines#*,}" != "$lines" ]; do
    count=$((count + 1))
    lines=${lines#*,}
done
printf '{"version":1,"call":"%s","status":"ok","value":"%s matching lines"}\n' "$call" "$count"
