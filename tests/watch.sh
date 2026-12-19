#!/bin/sh
# Run after cargo build with Docker and youki available.
set -eu
tmp=$(mktemp -d)
project="$tmp/project"
bin=target/debug/sqa-container
export XDG_STATE_HOME="$tmp/state"
mkdir "$project"
echo 22 > "$project/.nvmrc"
echo '*.log' > "$project/.gitignore"
echo first > "$project/input"
name=$("$bin" status "$project" | cut -d' ' -f1)
test "$("$bin" status "$project")" = "$name ausente"
if docker volume inspect "$name-data" >/dev/null 2>&1; then exit 1; fi
cleanup() {
    if [ -n "${pid:-}" ]; then kill "$pid" 2>/dev/null || true; fi
    cat "$tmp/log"
    if [ "$(docker inspect -f '{{index .Config.Labels "sqa.project"}}' "$name" 2>/dev/null)" = "$name" ]; then
        docker rm -f "$name"
        docker volume rm "$name-data"
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT
wait_for() {
    for _ in $(seq 1 150); do
        if grep -q "$1" "$tmp/log"; then return; fi
        kill -0 "$pid"
        sleep 0.1
    done
    exit 1
}

"$bin" watch "$project" -- node -e '
    const fs = require("fs");
    const value = fs.existsSync("input") ? fs.readFileSync("input", "utf8").trim() : "missing";
    console.log(value);
    if (value === "first") setTimeout(() => process.exit(9), 1000);
' >"$tmp/output" 2>"$tmp/log" &
pid=$!
wait_for 'generación 1$'
echo during > "$project/input"
wait_for 'generación 2, salida 0'
echo ignored > "$project/test.log"
echo private > "$project/.env"
echo during > "$project/input"
sleep 1
test "$(wc -l < "$tmp/output")" -eq 2
for n in 1 2 3 4; do echo "edit$n" > "$project/input"; done
wait_for 'generación 3, salida 0'
mv "$project/input" "$project/renamed"
wait_for 'generación 4, salida 0'
kill -INT "$pid"
wait "$pid"
pid=
printf 'first\nduring\nedit4\nmissing\n' | cmp - "$tmp/output"
"$bin" results "$project" | grep -q '"source":"continuous"'
grep -q 'generación 1, salida 9' "$tmp/log"

echo 'debugger;' > "$project/file.ts"
: > "$tmp/log"
"$bin" check "$project" --watch >"$tmp/checks" 2>"$tmp/log" &
pid=$!
wait_for 'generación 1, salida 0'
"$bin" findings "$project" --file file.ts | grep -q '"rule":"no-debugger"'
rm "$project/file.ts"
wait_for 'generación 2, salida 1'
test "$("$bin" findings "$project")" = '[]'
"$bin" findings "$project" --summary | grep -q '"generation":2'
kill -INT "$pid"
wait "$pid"
pid=

echo '{"compilerOptions":{"strict":true,"target":"ES2022"}}' > "$project/tsconfig.json"
echo 'export const count: number = true;' > "$project/file.ts"
: > "$tmp/log"
"$bin" check "$project" --watch --type-check >"$tmp/typed" 2>"$tmp/log" &
pid=$!
wait_for 'generación 1, salida 1'
"$bin" findings "$project" --severity error | grep -q 'TS2322'
echo 'export const count: number = 42;' > "$project/file.ts"
wait_for 'generación 2, salida 0'
test "$("$bin" findings "$project")" = '[]'
kill -INT "$pid"
wait "$pid"
pid=
