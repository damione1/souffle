#!/usr/bin/env bash
# Run a packaged Soufflé the way someone who just installed it would: load its
# libraries, answer in a terminal, open and quit on a fresh profile, transcribe
# a file with whisper.cpp and with ONNX Runtime.
#
# Usage: scripts/ci/smoke-bundle.sh <path to .app> <dir for logs and pictures>
#
# It opens and quits the app, and writes to its real data folder: CI only.
set -euo pipefail

if [[ "${CI:-}" != "true" ]]; then
  echo "error: this opens Soufflé on its real data folder; it only runs in CI" >&2
  exit 2
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
app="$1"
out="$2"
souffle="$app/Contents/MacOS/souffle"
data="$HOME/Library/Application Support/com.souffle.desktop"
crashes="$HOME/Library/Logs/DiagnosticReports"
mkdir -p "$out"

fail() {
  echo "::error::$1" >&2
  exit 1
}

sw_vers
echo "asks for macOS $(plutil -extract LSMinimumSystemVersion raw "$app/Contents/Info.plist")"
[[ ! -e "$data" ]] || fail "the profile is not fresh: $data"

echo "::group::Libraries"
"$root/scripts/ci/check-bundle-imports.py" "$app"
echo "::endgroup::"

echo "::group::Command line"
"$souffle" --version
"$souffle" --help
"$souffle" models list
echo "::endgroup::"

echo "::group::Open and quit"
open -n "$app"
opened=0
for _ in $(seq 1 60); do
  if grep -rqs "Loading ONNX Runtime dylib" "$data/logs"; then
    opened=1
    break
  fi
  sleep 1
done
[[ "$opened" == 1 ]] || fail "Soufflé did not start within 60 s"
sleep 15
cat "$data"/logs/*
screencapture -x "$out/open.png" || true
pgrep -f "$souffle" > /dev/null || fail "Soufflé closed on its own"
if grep -rqs "ONNX engines will be unavailable" "$data/logs"; then
  fail "ONNX Runtime did not load"
fi
# Soufflé cancels the request, saves, then quits on its own.
osascript -e 'tell application id "com.souffle.desktop" to quit' || true
for _ in $(seq 1 30); do
  pgrep -f "$souffle" > /dev/null || break
  sleep 1
done
if pgrep -f "$souffle" > /dev/null; then
  fail "Soufflé did not quit within 30 s"
fi
if compgen -G "$crashes/souffle*" > /dev/null; then
  cp "$crashes"/souffle* "$out/"
  fail "Soufflé left a crash report"
fi
echo "::endgroup::"

# It reads the database that the app has just created.
echo "::group::MCP server"
answer="$(printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}' \
  | "$app/Contents/MacOS/souffle-mcp" 2> "$out/mcp.log" || true)"
echo "$answer"
jq -e .result.serverInfo <<< "$answer" || fail "souffle-mcp did not answer: $(cat "$out/mcp.log")"
echo "::endgroup::"

fetch() {
  local dir="$data/models/$1" base="https://huggingface.co/$2"
  shift 2
  mkdir -p "$dir"
  for file in "$@"; do
    curl -fsSL --retry 3 -o "$dir/$file" "$base/$file"
  done
}

expect_words() {
  local engine="$1" model="$2" text
  echo "::group::Transcribe with $engine"
  text="$("$souffle" transcribe "$root/app/fixtures/audio/sou-030/hesitation-b-gap0200ms.wav" \
    --engine "$engine" --model "$model" --json | tee /dev/stderr | jq -r .text)"
  echo "::endgroup::"
  for word in rapport publier semaine; do
    grep -qi "$word" <<< "$text" || fail "$engine did not hear '$word': $text"
  done
}

fetch cohere/transcribe-2.0-nano/onnx-ort \
  damgoe/cohere-transcribe-2.0-nano-onnx-int8/resolve/c34bf692ae11a1c134899d7ebecf25485557eff1 \
  encoder_model_quantized.onnx decoder_model_merged_quantized.onnx tokenizer.json
expect_words cohere transcribe-2.0-nano

fetch whisper/turbo-q5/whisper-rs \
  ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1 \
  ggml-large-v3-turbo-q5_0.bin
expect_words whisper turbo-q5
