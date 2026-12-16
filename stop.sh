#!/usr/bin/env bash
pkill -9 -f "uwait-simulator/rust/target/.*/server" 2>/dev/null || true
echo "🛑 uwait Simulator stopped."
