#!/bin/bash
# Builds the Rattle core and its Rust twin, then holds them to:
#   1. each binary's in-binary selftest (same names, must be identical);
#   2. the golden vectors in vectors/policy-v1.tsv (Rattle and twin both match expected exit + stdout);
#   3. differential sweeps for mode/rule/kind/shell/host/path/evaluate, Rattle stdout/exit must equal the twin.
# Needs RATTLE_HOME for build.sh (defaults to the local toolchain under ~/.local/share).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
"$here/build.sh"
cargo build --release --offline --manifest-path "$here/twin/Cargo.toml" >/dev/null 2>&1
rb="$here/build/claude-code-policy"
tb="$here/twin/target/release/claude-code-policy-twin"
[ -x "$rb" ] || { echo "missing $rb"; exit 1; }
[ -x "$tb" ] || { echo "missing $tb"; exit 1; }

fail=0

# 1. selftest in both binaries
r_self=$("$rb" selftest)
t_self=$("$tb" selftest)
if [ "$r_self" != "$t_self" ]; then
  echo "FAIL selftest output differs between rattle and twin"
  diff <(printf '%s\n' "$r_self") <(printf '%s\n' "$t_self") || true
  fail=1
fi
if ! grep -q " 0 failed, " <<<"$r_self"; then
  echo "FAIL rattle selftest reports failures"
  printf '%s\n' "$r_self"
  fail=1
fi
echo "selftest: $(tail -n1 <<<"$r_self") (rattle and twin identical)"

# 2. golden vectors
golden_pass=0
golden_fail=0
while IFS=$'\t' read -r argsline want_exit want_out; do
  [[ -z "${argsline:-}" || "$argsline" == \#* ]] && continue
  read -r -a av <<< "$argsline"
  exp=$(printf '%b' "$want_out")
  for pair in "rattle:$rb" "twin:$tb"; do
    name=${pair%%:*}
    bin=${pair#*:}
    set +e
    got=$("$bin" ${av[@]+"${av[@]}"} 2>&1)
    code=$?
    set -e
    if [ "$code" != "$want_exit" ] || [ "$got" != "$exp" ]; then
      echo "FAIL golden [$name] $argsline: exit=$code want=$want_exit out=$(printf '%q' "$got") want=$(printf '%q' "$exp")"
      fail=1
      golden_fail=$((golden_fail + 1))
    else
      golden_pass=$((golden_pass + 1))
    fi
  done
done < "$here/vectors/policy-v1.tsv"

# usage with no arguments
for pair in "rattle:$rb" "twin:$tb"; do
  name=${pair%%:*}
  bin=${pair#*:}
  set +e
  got=$("$bin" 2>&1)
  code=$?
  set -e
  if [ "$code" != "2" ] || [[ "$got" != usage:* ]]; then
    echo "FAIL no-args [$name]: exit=$code out=$(printf '%q' "$got")"
    fail=1
    golden_fail=$((golden_fail + 1))
  else
    golden_pass=$((golden_pass + 1))
  fi
done
echo "golden vectors: $golden_pass pass, $golden_fail fail"

# 3. differential sweep: rattle vs twin
diff_total=0
diff_fail=0
compare_pair() {
  local r_out t_out r_code t_code
  set +e
  r_out=$("$rb" "$@" 2>&1)
  r_code=$?
  t_out=$("$tb" "$@" 2>&1)
  t_code=$?
  set -e
  diff_total=$((diff_total + 1))
  if [ "$r_out" != "$t_out" ] || [ "$r_code" != "$t_code" ]; then
    echo "DIFF [$*]: rattle(exit $r_code)=$(printf '%q' "$r_out") twin(exit $t_code)=$(printf '%q' "$t_out")"
    fail=1
    diff_fail=$((diff_fail + 1))
  fi
}

# mode differential sweep
modes=("default" "plan" "acceptEdits" "bypassPermissions" " plan " "acceptEdits " "yolo" "PLAN" "" "default mode")
for m in "${modes[@]}"; do
  compare_pair mode "$m"
done

# rule differential sweep
rules=("Read" "Bash(git:*)" "Read(~/x)" "Read()" "(x)" "Read(~/x" "Bash rm -rf" "*" "mcp__files" "mcp__files__read_file" "" "  Read  " "WebFetch(domain:example.com)" "a(b)c)" "a)b" "Write(notes.md)" "Read( )")
for r in "${rules[@]}"; do
  compare_pair rule "$r"
done

# kind differential sweep
kinds=("Read" "Glob" "Grep" "LS" "TodoWrite" "Task" "WebFetch" "WebSearch" "Skill" "TaskList" "TaskOutput" "Write" "Edit" "MultiEdit" "Bash" "read" "mcp__x__y" "" "Terminal")
for k in "${kinds[@]}"; do
  compare_pair kind "$k"
done

# shell differential sweep
shell_specs=("git:*" "git:" "npm run test:*" "ls -la" "*" ":*" "git: *" "git" "git push:*")
shell_cmds=("git" "git status" "git:foo" "gitk" "sudo git status" "npm run test -- --watch" "npm run testx" "ls -la" "ls -la /tmp" "" "  git  " "git: status")
for s in "${shell_specs[@]}"; do
  for c in "${shell_cmds[@]}"; do
    compare_pair shell "$s" "$c"
  done
done

# host differential sweep
host_specs=("domain:example.com" "example.com" "DOMAIN:Example.COM" "domain:" "*" "sub.example.com")
host_names=("example.com" "docs.example.com" "notexample.com" "EXAMPLE.com" "sub.example.com" "a.b.example.com" "" "example.com.")
for s in "${host_specs[@]}"; do
  for h in "${host_names[@]}"; do
    compare_pair host "$s" "$h"
  done
done

# path differential sweep (cwd /work, home /home/u)
path_specs=(
  "~/.ssh/*" "~/x" "~" "notes.md" "/etc/**" "/etc/*.conf" "/work/**" "/work" "/work/*"
  "/a/**/b" "/a/*/b" "/a/?.txt" "/a/{x,y}.txt" "/a/[xy].txt" "/a/[!x].txt" "/a/[a-z]*.txt"
  "/**/*.rs" "*.rs" "**/*.rs" "**" "/a/**/**" "/a/**" "//x" "/a/b/../c" "./notes.md"
  "/a/{b,c}/d" "/a/{x,{y,z}}.txt" "/a/[x" "/a/{x,y" "/a/}b" "*" "?.txt" "[a-c]*"
)
path_targets=(
  "/home/u/.ssh/id_ed25519" "/home/u/.other/id_ed25519" "/home/u/x" "/home/u/x/y.txt"
  "/home/u/xy" "/work/notes.md" "/work/notes.md.bak" "/work/a.txt" "/work/sub/a.txt"
  "/work2/a.txt" "/etc/nginx/nginx.conf" "/etc/nginx.conf" "/etc" "/etcetera" "/work"
  "/work/a/b" "/a/b" "/a/x/b" "/a/x/y/b" "/a/x.txt" "/a/xy.txt" "/a/y.txt" "/a/z.txt"
  "/a/abc.txt" "/a/b/d" "/a/y.txt" "/a/z.txt" "/a/x/b/d" "/a/w.txt" "/c.rs" "/a/b/c.rs"
  "notes.md" "a/b.rs" "b.rs" "" "/home/u" "/home/u2" "/x" "/a/c"
)
for s in "${path_specs[@]}"; do
  for t in "${path_targets[@]}"; do
    compare_pair path "$s" "$t" /work /home/u
  done
done
# a second cwd/home pair for relative and tilde expansion
for s in "~/x" "*.rs" "notes.md" "/a/b/../c"; do
  for t in "/h/x" "/h/x/y" "a.rs" "sub/a.rs" "notes.md" "/cwd/notes.md" "/a/c"; do
    compare_pair path "$s" "$t" /cwd /h
  done
done

# evaluate differential sweep
ev_modes=("default" "plan" "acceptEdits" "bypassPermissions" " plan " "yolo")
ev_tools=("Read" "Write" "Bash" "WebFetch" "mcp__files__read_file" "mcp__files__delete" "mcp__other__run" "read" "Terminal" "")
ev_targets=("git status" "git push origin main" "/work/a.txt" "/home/u/secrets/k" "example.com" "docs.example.com" "notexample.com" "")
ev_allows=("-" "Bash(git:*)" "Write(~/secrets/*)" "Write(/work/**)" "mcp__files" "*" "Read;;Write(/work)" "Read(" "Bash(git:*)")
ev_denies=("-" "Bash(git push:*)" "mcp__files__delete" "WebFetch(domain:example.com)" "Write(/work/a.txt)" "Read")
for m in "${ev_modes[@]}"; do
  for t in "${ev_tools[@]}"; do
    for tg in "${ev_targets[@]}"; do
      for a in "${ev_allows[@]}"; do
        for d in "${ev_denies[@]}"; do
          compare_pair evaluate "$m" "$t" "$tg" /work /home/u "$a" "$d"
        done
      done
    done
  done
done
echo "differential sweep: $((diff_total - diff_fail)) pass, $diff_fail fail, $diff_total total"

if [ "$fail" -ne 0 ]; then
  echo "FAIL"
  exit 1
fi
echo "PASS: rattle binary and Rust twin agree"
