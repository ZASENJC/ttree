#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
python3 synth-v4.py
npx remotion render src/v4.tsx TTreeV4 out/picture-v4.mp4 --codec h264 --crf 17 --pixel-format yuv420p --concurrency=4 "$@"
ffmpeg -v error -y -i out/picture-v4.mp4 -i public/flow-v4.wav -map 0:v:0 -map 1:a:0 -c:v copy -c:a aac -b:a 320k -t 30 -movflags +faststart out/TTREE-30s-v4-vertical.mp4
