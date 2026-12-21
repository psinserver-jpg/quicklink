# QuickLink: LAN 게임용 저지연 원격 데스크톱 (Mac 호스트 → Windows 클라이언트)

```
[Mac] ScreenCaptureKit → VideoToolbox H.264 (하드웨어, 저지연 RC, B프레임 없음)
        → UDP (청크 분할, 키프레임은 손실 시에만)  ──LAN──▶
[Windows] 재조립 → D3D11VA 하드웨어 디코딩 → SDL2 D3D11 렌더 (VSync 끔)
        ◀── 마우스/키보드 UDP ── CGEvent 주입
[Mac] 시스템 오디오 (ScreenCaptureKit) → 무압축 PCM 5ms 패킷 ──▶ [Windows] 30ms 버퍼로 재생
```

## 지연을 줄이기 위해 한 것
- **버퍼 없음**: 캡처 큐 3, B프레임 없음, 디코더는 프레임 스레딩 대신 `LOW_DELAY` + 슬라이스 스레딩, 클라이언트는 쌓인 프레임 중 **마지막 것만** 화면에 그림
- **VSync 끔**: 화면이 약간 찢어지는 대신 최대 1프레임(16ms) 대기 제거
- **키프레임은 요청할 때만**: 주기적 I프레임이 만드는 순간 지연과 비트레이트 폭증 제거. 패킷 손실 시 클라이언트가 즉시 요청
- **VideoToolbox 저지연 레이트 컨트롤**(`EnableLowLatencyRateControl`)
- **DSCP EF 태그**: Wi‑Fi에서 음성/영상 우선 큐 사용
- **무압축 오디오**: LAN에서는 1.5Mbps면 충분하니 코덱 지연 없이 PCM 그대로 전송. 소리가 120ms 넘게 밀리면 버리고 최신 소리로 따라잡음
- **게임용 상대 마우스**: 원시 입력 델타를 그대로 전송하고 CGEvent 델타 필드에도 넣음 (FPS 게임 시점 회전)

## 연결하기

[Releases](https://github.com/psinserver-jpg/quicklink/releases/latest)에서 두 파일을 받습니다.

1. **Mac**: `QuickLink-mac.zip`을 풀고 `QuickLink.app`을 응용 프로그램 폴더로 옮겨 실행합니다. 안내에 따라 **화면 녹화**, **손쉬운 사용**, **로컬 네트워크** 권한을 허용합니다. 메뉴 막대의 화면 모양 아이콘에서 PIN을 볼 수 있습니다.
2. **Windows**: `quicklink-windows.zip`을 풀고 `quicklink.exe`를 더블클릭합니다. Mac을 자동으로 찾습니다.
3. 처음 한 번만 PIN 6자리를 입력합니다. 다음부터는 `quicklink.exe` 실행만으로 연결됩니다.

Mac이 여러 대면 고르는 창이 뜹니다. 연결이 끊기거나 Mac 앱을 다시 켜면 자동으로 재연결합니다. Mac 메뉴에서 **로그인할 때 자동 실행**을 켜 두면 Mac 쪽은 더 손댈 것이 없습니다.

**처음 실행할 때 막히면**
- Mac: 서명되지 않은 앱이라 막힐 수 있습니다. 시스템 설정 → 개인정보 보호 및 보안 아래쪽의 "그래도 열기"를 누르세요. 새 버전으로 바꾸면 권한을 다시 허용해야 할 수 있습니다.
- Windows: SmartScreen은 "추가 정보 → 실행", 방화벽 창은 "허용"을 누르세요.
- Mac을 못 찾으면: 두 컴퓨터가 같은 공유기에 있는지 확인하세요. 공유기가 기기 간 통신을 막는 경우(게스트 Wi‑Fi 등)에는 `quicklink.exe 192.168.x.x`로 주소를 직접 지정해도 연결되지 않습니다.

## 직접 빌드

Mac 앱 (`host/dist/QuickLink.app`):

```bash
./host/build-app.sh
```

터미널에서 옵션을 줘서 실행: `host/.build/release/QuickLinkHost [옵션]`

| 옵션 | 설명 |
|---|---|
| `--fps 120` | 120Hz 모니터/게임용 (기본 60) |
| `--bitrate 60` | 화질 올리기, Mbps (기본 40) |
| `--width 1920` | 송출 가로 해상도 |
| `--swap-ctrl-cmd` | Windows Ctrl ↔ Mac ⌘ 교체 (메뉴에서도 가능) |
| `--display 1` | 다른 모니터 |
| `--pin 123456` | 이번 실행에만 쓸 PIN |
| `--no-audio` | 소리 전송 끄기 |
| `--test-pattern` | 권한 없이 연결만 점검 |

Windows 클라이언트: [MSYS2](https://www.msys2.org) **UCRT64** 터미널에서 실행합니다.

```bash
pacman -S --needed mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-pkgconf mingw-w64-ucrt-x86_64-SDL2 mingw-w64-ucrt-x86_64-ffmpeg
```

```bash
./client/build-windows.sh
```

### 단축키 (Ctrl + Alt + Shift + …)
| 키 | 동작 |
|---|---|
| **M** | 게임용 마우스 잠금 켜기/끄기 (커서 숨김, 상대 이동, Win 키·Alt+Tab도 Mac으로 전달) |
| **F** | 전체화면 |
| **Q** | 종료 |

소리는 기본으로 켜져 있습니다. 끄려면 `--no-audio`를 붙이세요. Mac 스피커에서도 소리가 그대로 나니, 필요하면 Mac 쪽 볼륨을 줄이세요.

창 제목 표시줄에 fps, 비트레이트, 디코드 시간, 수신→화면 시간, RTT, 소리 버퍼(ms), 손실 수가 실시간으로 나옵니다.

### 키 매핑
Win 키 → ⌘, Alt → ⌥ Option, Ctrl → Control (`--swap-ctrl-cmd`로 교체 가능). 한/영 키는 Mac의 한/영 전환 키로 보냅니다. 전환이 안 되면 Mac 입력 소스 설정에서 Caps Lock 전환을 쓰세요.

## 최저 지연 팁
- **유선 LAN이 가장 중요합니다.** Wi‑Fi라면 5GHz/6GHz, 공유기와 가까이
- Mac과 Windows 모니터 모두 높은 주사율이면 `--fps 120`
- 체감이 끊기면 `--bitrate`를 낮추고, 뭉개지면 올리세요
- Windows 클라이언트는 전체화면(Ctrl+Alt+Shift+F)이 창 모드보다 DWM 합성 지연이 적습니다

## 현재 한계 (Parsec 대비)
- 패킷 손실 복구는 FEC 없이 키프레임 재요청 방식이라, 손실이 잦은 Wi‑Fi에서는 순간 끊김이 생깁니다
- 같은 LAN 전용 (인터넷 너머 연결 없음)
- **영상·소리·입력은 암호화되지 않습니다.** PIN은 모르는 사람의 접속을 막아 주지만, 같은 네트워크에서 통신을 엿보는 것까지 막지는 못합니다. 신뢰하는 집/사무실 네트워크에서만 사용하세요
- 게임패드 미지원

프로토콜 명세는 [PROTOCOL.md](PROTOCOL.md)에 있습니다.
