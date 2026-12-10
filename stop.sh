#!/usr/bin/env bash
pkill -9 -f "uwait-simulator/backend/server.js" 2>/dev/null || true
pkill -9 -f "uwait-simulator/backend/simulator.js" 2>/dev/null || true
echo "🛑 uwait Simulator stopped."
