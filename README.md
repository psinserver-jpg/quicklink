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

## 빌드된 파일 받기
GitHub Actions가 자동으로 빌드합니다. 저장소의 **Releases**에서 받으세요.
- `quicklink-windows.zip`: 압축을 풀고 `quicklink.exe 192.168.x.x` 실행 (DLL 포함)
- `quicklink-mac-host.zip`: Mac 호스트 (직접 빌드해도 됩니다. 아래 참고)

새 버전 배포: `git tag v0.2.0 && git push --tags`

## 1. Mac (조종당하는 쪽)

```bash
cd host
swift build -c release
./.build/release/QuickLinkHost
```

처음 실행하면 **시스템 설정 → 개인정보 보호 및 보안**에서 실행한 터미널 앱(터미널/iTerm 등)에 두 권한을 주고 다시 실행하세요.
- **화면 및 시스템 오디오 녹화**: 화면 캡처
- **손쉬운 사용**: 마우스/키보드 제어

실행하면 `Windows에서 접속할 주소: 192.168.x.x`가 표시됩니다.

옵션:

| 옵션 | 설명 |
|---|---|
| `--fps 120` | 120Hz 모니터/게임용 (기본 60) |
| `--bitrate 60` | 화질 올리기, Mbps (기본 40, 유선 LAN이면 60~100도 가능) |
| `--width 1920` | 송출 해상도 낮추기 (지연·대역폭 감소) |
| `--swap-ctrl-cmd` | Windows Ctrl ↔ Mac ⌘ 교체 (Ctrl+C/V가 복사/붙여넣기로 동작) |
| `--display 1` | 두 번째 모니터 |
| `--no-audio` | 소리 전송 끄기 |
| `--test-pattern` | 권한 없이 연결만 점검 (테스트 패턴 + 440Hz 음) |

## 2. Windows (조종하는 쪽)

1. [MSYS2](https://www.msys2.org)를 설치하고 **MSYS2 UCRT64** 터미널을 엽니다.
2. 이 `client` 폴더를 Windows로 복사하고 다음을 실행합니다.

```bash
pacman -S --needed mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-pkgconf mingw-w64-ucrt-x86_64-SDL2 mingw-w64-ucrt-x86_64-ffmpeg
```

```bash
./build-windows.sh
```

3. 실행합니다 (`dist` 폴더에 필요한 DLL이 함께 모여 있습니다).

```bash
dist/quicklink.exe 192.168.x.x
```

처음 실행할 때 Windows 방화벽 창이 뜨면 **개인 네트워크 허용**을 누르세요.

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
- 같은 LAN 전용 (인터넷 너머 연결, NAT 통과, 암호화 없음): **신뢰하는 집/사무실 네트워크에서만 사용하세요**
- 게임패드 미지원

프로토콜 명세는 [PROTOCOL.md](PROTOCOL.md)에 있습니다.
