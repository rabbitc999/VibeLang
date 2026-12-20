#!/bin/sh
# Validate every worked example embedded in prompts/*.en.md through the full
# pipeline (extract -> structure check -> build -> embedded --self-test ->
# AI-generated tests -> main run). Keeps the prompt examples honest: if a
# prompt example ever stops compiling or passing, this fails.
set -e
cd "$(dirname "$0")/.."
BIN=./target/release/vibe.exe
[ -x "$BIN" ] || BIN=./target/release/vibe
E=tests/prompt_examples
STDIN=$(printf '3 4\n')

check() { # $1=file $2=expect $3=stdin $4=lang $5=mode
    echo "== $1 [$4/$5]"
    "$BIN" check --response "$E/$1" --expect "$2" --stdin "$3" --lang "$4" --mode "$5"
}

check python_single-a.txt "7" "$STDIN" python single
check python_single-b.txt "5050" "" python single
check python_project.txt "7" "$STDIN" python project
check rust_single-a.txt "7" "$STDIN" rust single
check rust_single-b.txt "5050" "" rust single
check rust_project.txt "7" "$STDIN" rust project
check lua_single-a.txt "7" "$STDIN" lua single
check lua_single-b.txt "5050" "" lua single
check lua_project.txt "7" "$STDIN" lua project
echo "all prompt examples pass"
