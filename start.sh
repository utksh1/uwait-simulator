#!/usr/bin/env bash
DIR="$( cd "$( dirname "${BASH_SOURCE[0]}" )" >/dev/null 2>&1 && pwd )"
cd "$DIR"
mkdir -p logs
cd rust && cargo build --release 2>/dev/null
cd "$DIR"
nohup ./rust/target/release/server > "$DIR/logs/backend.log" 2>&1 &
echo "🚀 uwait Simulator Backend started on http://localhost:3002 (PID: $!)"
