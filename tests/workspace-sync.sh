#!/bin/sh
# Run after cargo build, with Docker and youki available.
set -eu
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
project="$tmp/project"
export XDG_STATE_HOME="$tmp/state"
mkdir "$project"
sqa() { target/debug/sqa-container "$1" "$project"; }
check_sync() {
    result=$(sqa sync)
    echo "$result"
    echo "$result" | grep -qx "copiados=$1 eliminados=$2"
}

echo 22 > "$project/.nvmrc"
echo '*.log' > "$project/.gitignore"
mkdir "$project/node_modules"
touch "$project/.env" "$project/debug.log" "$project/node_modules/skip"
ln -s /etc/hosts "$project/link"
printf '\000\377abc' > "$project/a file"
chmod +x "$project/a file"
name=$(sqa status | cut -d' ' -f1)
test "$(sqa status)" = "$name ausente"
if docker volume inspect "$name-data" >/dev/null 2>&1; then exit 1; fi
sqa start
id=$(docker inspect -f '{{.Id}}' "$name")
test "$(docker inspect -f '{{index .Config.Labels "sqa.project"}}' "$id")" = "$name"
trap 'docker rm -f "$id"; docker volume rm "$name-data"; rm -rf "$tmp"' EXIT

# `start` already synced; only the files that are not excluded may be there.
test "$(docker exec "$id" ls -A live | LC_ALL=C sort)" = "$(printf '.gitignore\n.nvmrc\na file')"
check_sync 0 0
docker exec "$id" test -x 'live/a file'
docker exec "$id" cat 'live/a file' | cmp - "$project/a file"
docker exec "$id" touch live/report
check_sync 0 0
docker exec "$id" sh -c 'echo changed > "live/a file"'
check_sync 1 0
docker exec "$id" cat 'live/a file' | cmp - "$project/a file"
mv "$project/a file" "$project/b"
check_sync 1 1
docker exec "$id" test ! -e 'live/a file'
echo edited > "$project/b"
check_sync 1 0
docker exec "$id" cat live/b | cmp - "$project/b"
rm "$project/b"
mkdir "$project/b"
touch "$project/b/empty"
check_sync 1 1
rm "$project/b/empty"
rmdir "$project/b"
touch "$project/b"
check_sync 1 1
rm "$project/b"
sqa stop
sqa start
docker exec "$id" test ! -e live/b
check_sync 0 0
docker exec "$id" test -f live/report
test ! -e "$project/report"
mkdir "$project/many"
for n in $(seq 1 2100); do : > "$project/many/$n"; done
dd if=/dev/zero of="$project/big" bs=1048576 count=2 2>/dev/null
check_sync 2101 0
docker exec "$id" cat live/big | cmp - "$project/big"
check_sync 0 0
docker exec "$id" ln -s /tmp live/trap
mkdir "$project/trap"
touch "$project/trap/file"
if error=$(sqa sync 2>&1); then exit 1; fi
echo "$error" | grep -q 'Enlace en el destino'
docker exec "$id" test ! -e /tmp/file
