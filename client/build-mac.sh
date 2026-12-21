#!/usr/bin/env bash
# brew install sdl2 ffmpeg pkg-config
set -e
cd "$(dirname "$0")"
cc -O2 -Wall -o quicklink quicklink.c $(pkg-config --cflags --libs sdl2 libavcodec libavutil)
echo "완료: ./quicklink"
