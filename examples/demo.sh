#!/bin/sh
# Demo: claude-code-rs against a local scripted mock Anthropic server.
# No network, no API key, no real model. Everything runs from this checkout.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)

work=$(mktemp -d)
cleanup() { rm -rf "$work"; }
trap cleanup EXIT INT TERM

home="$work/home"
proj="$work/project"
mkdir -p "$home/.claude" "$proj"

# --- build the binary and the mock server (Rust only) ---
(cd "$root" && cargo build --quiet --locked --bin claude-code-rs --example mock_server)
bin="$root/target/debug/claude-code-rs"
mock="$root/target/debug/examples/mock_server"

# --- a little project with memory, a command and two files ---
cat > "$proj/notes.txt" <<'EOF'
line one: the demo is running
line two: the mock server answers like the Messages API
EOF
cat > "$proj/CLAUDE.md" <<'EOF'
DEMO RULE: answer in one short line.
EOF
mkdir -p "$proj/.claude/commands"
cat > "$proj/.claude/commands/summarise.md" <<'EOF'
---
description: Summarise a file
---
Summarise the file $ARGUMENTS in one sentence.
EOF

# --- scripted model replies: one tool turn, then a final answer ---
cat > "$work/script.json" <<'EOF'
[
  {
    "id": "msg_demo_1",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [
      {"type": "tool_use", "id": "toolu_demo_1", "name": "Read", "input": {"file_path": "notes.txt"}},
      {"type": "tool_use", "id": "toolu_demo_2", "name": "Bash", "input": {"command": "wc -l notes.txt"}}
    ],
    "stop_reason": "tool_use",
    "usage": {"input_tokens": 120, "output_tokens": 40, "cache_creation_input_tokens": 30, "cache_read_input_tokens": 0}
  },
  {
    "id": "msg_demo_2",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [
      {"type": "text", "text": "notes.txt has 2 lines; the demo loop ran Read and Bash through the mock server."}
    ],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 200, "output_tokens": 25, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 180}
  }
]
EOF

echo "== 1. one-shot JSON run against the local mock server =="
"$mock" --port 0 --script "$work/script.json" --requests "$work/requests.jsonl" \
  --max-requests 2 --ready-file "$work/url" > "$work/mock.log" 2>&1 &
mock_pid=$!
i=0
while [ ! -s "$work/url" ] && [ "$i" -lt 100 ]; do
  i=$((i + 1))
  sleep 0.1
done
[ -s "$work/url" ] || { echo "mock server did not start"; cat "$work/mock.log"; exit 1; }
url=$(cat "$work/url")

HOME="$home" CLAUDE_CODE_RS_BASE_URL="$url" ANTHROPIC_API_KEY="demo-key" \
  "$bin" --cwd "$proj" -p "/summarise notes.txt" --permission-mode acceptEdits \
  --output-format json | tee "$work/result.json"
echo
wait "$mock_pid"

echo "== 2. what the mock server received =="
echo "requests: $(wc -l < "$work/requests.jsonl")"
echo "---- first request body (trimmed) ----"
head -c 420 "$work/requests.jsonl"; echo
echo "---- second request (trimmed) ----"
sed -n '2p' "$work/requests.jsonl" | cut -c 1-600

echo "== 3. transcript written under our own directory =="
find "$home/.claude-code-rs" -name '*.jsonl' -print
first=$(find "$home/.claude-code-rs" -name '*.jsonl' | head -n 1)
head -n 2 "$first" | cut -c 1-220

echo "== 4. interactive REPL local commands (no model call) =="
printf '/help\n/cost\n/doctor\n/exit\n' | HOME="$home" "$bin" --cwd "$proj" | sed -n '1,18p'

echo
echo "demo ok"
