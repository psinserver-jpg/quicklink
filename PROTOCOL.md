# QuickLink 프로토콜 v2 (UDP, 기본 포트 47800)

모든 정수는 little-endian. 모든 패킷의 첫 바이트는 type.

## 조종하는 쪽 → 조종받는 쪽
| type | 이름 | 내용 |
|---|---|---|
| 0x01 | HELLO | `u32 maxBitrateKbps, u16 fps, u8 audio`. 주기적으로 전송(keep-alive). 끊기면 송출 중단 |
| 0x02 | REQ_IDR | 없음. 프레임 손실 시 키프레임 요청 |
| 0x03 | PING | `u64 clientTimeUs` → 호스트가 PONG(0x83)으로 응답 |
| 0x04 | DISCOVER | `"QLNK", u8 version`. 브로드캐스트로 전송 |
| 0x05 | AUTH_REQ | `clientNonce[16]` |
| 0x06 | AUTH | `clientNonce[16], proof[32]` |
| 0x07 | BYE | 없음. 연결 종료 |
| 0x08 | NACK | `u32 frameId, u16 chunkIdx...`. 못 받은 조각을 다시 요청. 0xffff는 프레임 전체 |
| 0x10 | MOUSE_ABS | `u16 x, u16 y` (0..65535, 화면 기준 정규화) |
| 0x11 | MOUSE_REL | `i16 dx, i16 dy` (픽셀) |
| 0x12 | MOUSE_BTN | `u8 button(1=L,2=M,3=R, 4·5=옆 버튼), u8 down` |
| 0x13 | WHEEL | `i16 dx, i16 dy` (한 칸 = 120) |
| 0x14 | KEY | `u16 usbHidScancode, u8 down` (USB HID usage) |
| 0x15 | LANG | `u8 korean` Mac 클라이언트가 자기 한/영 상태를 알린다. Mac 호스트만 따라 바꾸고 Windows는 무시한다 |

## 조종받는 쪽 → 조종하는 쪽
| type | 이름 | 내용 |
|---|---|---|
| 0x80 | VIDEO | `u32 frameId, u16 chunkIdx, u16 chunkCount, u8 flags(1=keyframe), u16 width, u16 height, u64 captureUs` + payload(≤1340B). captureUs는 화면이 만들어진 시각, 0이면 지연 계산에서 제외 |
| 0x81 | AUDIO | `u32 seq` + 48kHz 스테레오 s16 인터리브 PCM (패킷당 최대 240프레임 = 5ms) |
| 0x83 | PONG | PING의 `u64`, `u64 hostTimeUs`. 두 시계의 차이를 구해 지연을 잰다 |
| 0x84 | HERE | `"QLNK", u8 version, hostId[8], u8 isWindows, 이름(UTF-8)` |
| 0x85 | CHALLENGE | `clientNonce[16], hostNonce[16], hostId[8]` |
| 0x86 | AUTH_RESULT | `u8 결과(0=성공, 1=PIN 틀림, 2=잠김), clientNonce[16]` |
| 0x87 | SESSION_END | `u8 이유(1=다시 인증 필요, 2=끊김/다른 기기가 연결)` |

`proof = HMAC-SHA256(key=PIN, "QL2" + hostNonce + clientNonce + hostId)`. PIN 자체는 전송하지 않는다.
5번 틀리면 60초 동안 모든 인증을 거부한다. HELLO와 입력 패킷은 인증된 주소에서 온 것만 받는다.

비디오 payload를 프레임별로 이어 붙이면 H.264 Annex-B 액세스 유닛이 된다(키프레임에는 SPS/PPS 포함).
