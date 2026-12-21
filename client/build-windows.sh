#!/usr/bin/env bash
# Windows에서 MSYS2 "UCRT64" 터미널로 실행:
#   pacman -S --needed mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-pkgconf \
#                      mingw-w64-ucrt-x86_64-SDL2 mingw-w64-ucrt-x86_64-ffmpeg
#   ./build-windows.sh
set -e
cd "$(dirname "$0")"
gcc -O2 -Wall -std=gnu11 -o quicklink.exe quicklink.c \
    $(pkg-config --cflags --libs sdl2 libavcodec libavutil) -lws2_32 -lwinmm
mkdir -p dist
cp quicklink.exe dist/
# 실행에 필요한 DLL을 함께 모은다 (dist 폴더째 다른 PC로 복사 가능)
ldd quicklink.exe | awk '/ucrt64/ {print $3}' | xargs -I{} cp {} dist/
echo "완료: dist/quicklink.exe"
