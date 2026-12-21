#!/usr/bin/env bash
# 클라이언트 연결 테스트: 자동 검색 → PIN 인증 → 영상 디코딩, 틀린 PIN 거부
# 사용법: tests/run.sh <quicklink 실행 파일>
set -u
cd "$(dirname "$0")"
BIN="$1"; TMP=$(mktemp -d); PORT=47999
ffmpeg -v error -f lavfi -i testsrc=size=640x360:rate=60 -t 2 -pix_fmt yuv420p \
    -c:v libx264 -tune zerolatency -g 999 -x264-params aud=1:scenecut=0 -f h264 "$TMP/v.h264" || exit 1
python3 fake_host.py "$TMP/v.h264" 123456 $PORT & HOST=$!
trap 'kill $HOST 2>/dev/null; rm -rf "$TMP"' EXIT
sleep 1
"$BIN" --port $PORT --pin 123456 --test-frames 200 > "$TMP/ok.txt" 2>&1; ok=$?
cat "$TMP/ok.txt"
"$BIN" --port $PORT --pin 000000 --test-frames 200 > "$TMP/bad.txt" 2>&1; bad=$?
cat "$TMP/bad.txt"
echo "맞는 PIN: $ok (0 기대), 틀린 PIN: $bad (3 기대)"
[ $ok -eq 0 ] && [ $bad -eq 3 ] && grep -q "테스트 완료" "$TMP/ok.txt"
