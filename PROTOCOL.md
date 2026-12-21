# QuickLink 프로토콜 (UDP, 기본 포트 47800)

모든 정수는 little-endian. 모든 패킷의 첫 바이트는 type.

## 클라이언트 → 호스트
| type | 이름 | 내용 |
|---|---|---|
| 0x01 | HELLO | `u32 maxBitrateKbps`. 1초마다 전송(keep-alive). 3초간 없으면 호스트가 송출 중단 |
| 0x02 | REQ_IDR | 없음. 프레임 손실 시 키프레임 요청 |
| 0x03 | PING | `u64 clientTimeUs` → 호스트가 PONG(0x83)으로 그대로 돌려줌 |
| 0x10 | MOUSE_ABS | `u16 x, u16 y` (0..65535, 화면 기준 정규화) |
| 0x11 | MOUSE_REL | `i16 dx, i16 dy` (픽셀) |
| 0x12 | MOUSE_BTN | `u8 button(1=L,2=M,3=R), u8 down` |
| 0x13 | WHEEL | `i16 dx, i16 dy` |
| 0x14 | KEY | `u16 usbHidScancode, u8 down` (SDL scancode = USB HID usage) |

## 호스트 → 클라이언트
| type | 이름 | 내용 |
|---|---|---|
| 0x80 | VIDEO | `u32 frameId, u16 chunkIdx, u16 chunkCount, u8 flags(1=keyframe), u16 width, u16 height` + payload(≤1180B) |
| 0x81 | AUDIO | `u32 seq` + 48kHz 스테레오 s16 인터리브 PCM (패킷당 최대 240프레임 = 5ms) |
| 0x83 | PONG | PING의 `u64` 그대로 |

비디오 payload를 프레임별로 이어 붙이면 H.264 Annex-B 액세스 유닛이 된다(키프레임에는 SPS/PPS 포함).
