"""CI용 가짜 Mac 호스트: 검색 응답, PIN 인증, H.264 파일 송출.
사용법: fake_host.py <video.h264 (AUD 포함)> <PIN> [port]"""
import hashlib, hmac, os, re, socket, struct, sys, time

data, pin = open(sys.argv[1], "rb").read(), sys.argv[2].encode()
port = int(sys.argv[3]) if len(sys.argv) > 3 else 47800
starts = [m.start() for m in re.finditer(rb"\x00\x00\x00\x01\x09", data)] + [len(data)]
frames = [data[a:b] for a, b in zip(starts, starts[1:])]
assert len(frames) > 60, "프레임이 부족합니다"

s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("0.0.0.0", port))
host_id, nonces, client, idx, fid, last = b"FAKEHOST", {}, None, 0, 0, 0.0
end = time.time() + 90
while time.time() < end:
    s.settimeout(0.005)
    try:
        p, a = s.recvfrom(2048)
        if p[:5] == b"\x04QLNK":
            s.sendto(b"\x84QLNK\x01" + host_id + "테스트 Mac".encode(), a)
        elif p[0] == 5:
            hn = nonces.setdefault((a, p[1:17]), os.urandom(16))
            s.sendto(b"\x85" + p[1:17] + hn + host_id, a)
        elif p[0] == 6:
            hn = nonces.pop((a, p[1:17]), None)
            if hn:
                ok = hmac.compare_digest(p[17:49], hmac.new(pin, b"QL1" + hn + p[1:17] + host_id, hashlib.sha256).digest())
                s.sendto(bytes([0x86, 0 if ok else 1]) + p[1:17], a)
                if ok:
                    client, idx = a, 0
        elif a == client and p[0] == 3:
            s.sendto(b"\x83" + p[1:9], a)
        elif a == client and p[0] == 7:
            client = None
    except (socket.timeout, ConnectionResetError):
        pass
    if client and time.time() - last >= 1 / 60:
        last = time.time()
        f, key = frames[idx], int(idx == 0)
        idx, fid = (idx + 1) % len(frames), fid + 1
        n = (len(f) + 1179) // 1180
        for i in range(n):
            s.sendto(struct.pack("<BIHHBHH", 0x80, fid, i, n, key, 640, 360) + f[i * 1180:(i + 1) * 1180], client)
        s.sendto(struct.pack("<BI", 0x81, fid) + bytes(960), client)
