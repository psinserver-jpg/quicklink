/*
 * QuickLink 클라이언트 — macOS 호스트를 저지연으로 원격 조종 (Windows / macOS)
 * SDL2 (창·입력·렌더링) + FFmpeg libavcodec (H.264 디코딩, 가능하면 하드웨어)
 */
#define SDL_MAIN_HANDLED
#include <SDL.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hmac.h>
#include <libavutil/mem.h>
#include <libavutil/pixdesc.h>
#include <libavutil/random_seed.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
typedef SOCKET sock_t;
#define CLOSESOCK closesocket
#else
#include <arpa/inet.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netdb.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>
typedef int sock_t;
#define CLOSESOCK close
#endif

#define VERSION "0.3.0"
#define CHUNK_PAYLOAD 1180
#define HDR_SIZE 14
#define MAX_FRAME (8 * 1024 * 1024)
#define MAX_CHUNKS (MAX_FRAME / CHUNK_PAYLOAD + 1)
#define QUEUE_LEN 16

/* ---------- 설정 ---------- */
static const char *g_host = NULL;
static int g_port = 47800;
static int g_bitrate_mbps = 0; /* 0 = 호스트 기본값 */
static int g_hw = 1;
static int g_audio = 1;
static SDL_AudioDeviceID g_adev = 0;
static int g_audio_paused = 1;
#define AUDIO_BPS (48000 * 4)                   /* 48kHz 스테레오 s16 = 초당 바이트 */
#define AUDIO_START_BYTES (AUDIO_BPS * 30 / 1000) /* 30ms 쌓이면 재생 시작 */
#define AUDIO_MAX_BYTES (AUDIO_BPS * 120 / 1000)  /* 120ms 넘게 밀리면 버리고 따라잡기 */
static int g_test_frames = 0; /* >0 이면 N 프레임 디코드 후 종료 (자동 테스트용) */

static sock_t g_sock;
static volatile int g_running = 1;
static Uint32 g_ev_frame;

/* ---------- 연결 상태 (네트워크 스레드 ↔ 메인 스레드) ---------- */
enum { ST_AUTH, ST_NEED_PIN, ST_OK, ST_ENDED, ST_LOCKED };
static SDL_atomic_t g_state, g_pin_wrong, g_silent; /* g_silent: 3초 넘게 응답 없음 */
static char g_pin[7] = "";                          /* ST_NEED_PIN 동안만 메인이 쓴다 */
static int g_pin_from_arg = 0;
static char *g_pref_dir = NULL;

/* ---------- 통계 ---------- */
static SDL_atomic_t st_bytes, st_lost, st_rtt_us, st_audio_pkts;

static uint64_t now_us(void) {
    return SDL_GetPerformanceCounter() * 1000000ULL / SDL_GetPerformanceFrequency();
}
static void put16(uint8_t *b, uint16_t v) { b[0] = v & 0xff; b[1] = v >> 8; }
static uint16_t get16(const uint8_t *b) { return (uint16_t)(b[0] | (b[1] << 8)); }
static uint32_t get32(const uint8_t *b) {
    return (uint32_t)b[0] | ((uint32_t)b[1] << 8) | ((uint32_t)b[2] << 16) | ((uint32_t)b[3] << 24);
}

static void net_send(const uint8_t *b, int n) { send(g_sock, (const char *)b, n, 0); }
static void input_send(const uint8_t *b, int n) {
    if (SDL_AtomicGet(&g_state) == ST_OK) net_send(b, n);
}

/* 오류를 창으로 보여 준다 (더블클릭 실행 시에는 콘솔이 없다) */
static void show_msg(Uint32 flags, const char *title, const char *msg) {
    fprintf(stderr, "%s: %s\n", title, msg);
    fflush(stderr);
    if (!g_test_frames) SDL_ShowSimpleMessageBox(flags, title, msg, NULL);
}

/* ---------- 저장된 PIN: "<호스트ID 16진수> <PIN>" 줄 목록 ---------- */
static void id_hex(const uint8_t *id, char out[17]) {
    for (int i = 0; i < 8; i++) snprintf(out + i * 2, 3, "%02x", id[i]);
}
static FILE *pin_file(const char *name, const char *mode) {
    char path[1024];
    if (!g_pref_dir) return NULL;
    snprintf(path, sizeof(path), "%s%s", g_pref_dir, name);
#ifdef _WIN32
    WCHAR wpath[1024], wmode[8]; /* 한글 사용자 폴더에서도 열리도록 */
    MultiByteToWideChar(CP_UTF8, 0, path, -1, wpath, 1024);
    MultiByteToWideChar(CP_UTF8, 0, mode, -1, wmode, 8);
    return _wfopen(wpath, wmode);
#else
    return fopen(path, mode);
#endif
}
static int load_pin(const char *hex, char pin[7]) {
    FILE *f = pin_file("pins.txt", "r");
    char h[17], p[7];
    int found = 0;
    if (!f) return 0;
    while (fscanf(f, "%16s %6s", h, p) == 2)
        if (!strcmp(h, hex)) { memcpy(pin, p, 7); found = 1; }
    fclose(f);
    return found;
}
/* pin이 NULL이면 지운다 */
static void store_pin(const char *hex, const char *pin) {
    char hs[64][17], ps[64][7];
    int n = 0;
    FILE *f = pin_file("pins.txt", "r");
    if (f) {
        while (n < 63 && fscanf(f, "%16s %6s", hs[n], ps[n]) == 2)
            if (strcmp(hs[n], hex)) n++;
        fclose(f);
    }
    if (!(f = pin_file("pins.txt", "w"))) return;
    for (int i = 0; i < n; i++) fprintf(f, "%s %s\n", hs[i], ps[i]);
    if (pin) fprintf(f, "%s %s\n", hex, pin);
    fclose(f);
}

static void make_proof(const uint8_t *host_nonce, const uint8_t *client_nonce, const uint8_t *host_id, uint8_t out[32]) {
    AVHMAC *h = av_hmac_alloc(AV_HMAC_SHA256);
    av_hmac_init(h, (const uint8_t *)g_pin, (unsigned)strlen(g_pin));
    av_hmac_update(h, (const uint8_t *)"QL1", 3);
    av_hmac_update(h, host_nonce, 16);
    av_hmac_update(h, client_nonce, 16);
    av_hmac_update(h, host_id, 8);
    av_hmac_final(h, out, 32);
    av_hmac_free(h);
}

static uint64_t g_last_idr_req = 0;
static void request_idr(void) {
    uint64_t t = now_us();
    if (t - g_last_idr_req < 50000) return; /* 50ms 내 중복 요청 방지 */
    g_last_idr_req = t;
    uint8_t p = 0x02;
    net_send(&p, 1);
}

/* ---------- 완성된 프레임 큐 (네트워크 스레드 → 메인 스레드) ---------- */
typedef struct {
    uint8_t *data;
    int size;
    int keyframe;
    int w, h;
    uint64_t t_complete;
} Frame;

static Frame g_q[QUEUE_LEN];
static int g_q_head = 0, g_q_count = 0;
static SDL_mutex *g_q_mutex;

/* ---------- 네트워크 스레드: 수신 + 재조립 ---------- */
static int net_thread(void *arg) {
    (void)arg;
    static uint8_t pkt[2048];
    uint8_t *asm_buf = malloc(MAX_FRAME + AV_INPUT_BUFFER_PADDING_SIZE);
    uint8_t *got = calloc(MAX_CHUNKS, 1);
    uint32_t cur_id = 0;
    int cur_count = 0, cur_recv = 0, cur_size = 0, cur_key = 0, cur_w = 0, cur_h = 0;
    int have_cur = 0, cur_done = 0;
    int waiting_key = 1;
    uint64_t last_hello = 0, last_ping = 0, last_auth = 0, last_rx = now_us();
    uint8_t nonce[16];
    char host_hex[17] = "";
    av_random_bytes(nonce, 16);

    while (g_running) {
        uint64_t t = now_us();
        int state = SDL_AtomicGet(&g_state);
        SDL_AtomicSet(&g_silent, t - last_rx > 3000000);
        if (state == ST_AUTH && t - last_auth > 300000) {
            uint8_t a[17] = {0x05};
            memcpy(a + 1, nonce, 16);
            net_send(a, 17);
            last_auth = t;
        }
        if (state == ST_OK && t - last_hello > 1000000) {
            uint8_t h[5] = {0x01};
            uint32_t kbps = (uint32_t)g_bitrate_mbps * 1000;
            h[1] = kbps & 0xff; h[2] = (kbps >> 8) & 0xff; h[3] = (kbps >> 16) & 0xff; h[4] = kbps >> 24;
            net_send(h, 5);
            last_hello = t;
        }
        if (state == ST_OK && t - last_ping > 500000) {
            uint8_t p[9] = {0x03};
            memcpy(p + 1, &t, 8);
            net_send(p, 9);
            last_ping = t;
        }

        int n = recv(g_sock, (char *)pkt, sizeof(pkt), 0);
        if (n <= 0) {
            if (state != ST_OK && state != ST_AUTH) last_rx = now_us();
            continue;
        }
        last_rx = now_us();

        if (pkt[0] == 0x85 && n >= 41 && state == ST_AUTH && !memcmp(pkt + 1, nonce, 16)) { /* 인증 요청 */
            id_hex(pkt + 33, host_hex);
            if (!g_pin[0] && !load_pin(host_hex, g_pin)) {
                SDL_AtomicSet(&g_state, ST_NEED_PIN);
                continue;
            }
            uint8_t a[49] = {0x06};
            memcpy(a + 1, nonce, 16);
            make_proof(pkt + 17, nonce, pkt + 33, a + 17);
            net_send(a, 49);
            continue;
        }
        if (pkt[0] == 0x86 && n >= 18 && state == ST_AUTH && !memcmp(pkt + 2, nonce, 16)) { /* 인증 결과 */
            av_random_bytes(nonce, 16);
            if (pkt[1] == 0) {
                if (!g_pin_from_arg) store_pin(host_hex, g_pin);
                have_cur = 0; cur_done = 0; waiting_key = 1; /* 호스트가 재시작했으면 프레임 번호도 처음부터 */
                last_hello = last_ping = 0;
                SDL_AtomicSet(&g_state, ST_OK);
                printf("연결됨\n"); fflush(stdout);
            } else if (pkt[1] == 1) {
                store_pin(host_hex, NULL);
                g_pin[0] = 0;
                SDL_AtomicSet(&g_pin_wrong, 1);
                SDL_AtomicSet(&g_state, ST_NEED_PIN);
            } else {
                SDL_AtomicSet(&g_state, ST_LOCKED);
            }
            continue;
        }
        if (pkt[0] == 0x87 && n >= 2 && state == ST_OK) { /* 세션 종료: 1=호스트 재시작, 2=끊김 */
            SDL_AtomicSet(&g_state, pkt[1] == 1 ? ST_AUTH : ST_ENDED);
            continue;
        }

        if (pkt[0] == 0x83 && n >= 9) { /* PONG */
            uint64_t sent;
            memcpy(&sent, pkt + 1, 8);
            SDL_AtomicSet(&st_rtt_us, (int)(now_us() - sent));
            continue;
        }
        if (pkt[0] == 0x81 && n > 5) { /* AUDIO: s16 스테레오 PCM */
            SDL_AtomicAdd(&st_bytes, n);
            SDL_AtomicAdd(&st_audio_pkts, 1);
            if (!g_adev) continue;
            Uint32 q = SDL_GetQueuedAudioSize(g_adev);
            if (!g_audio_paused && q == 0) { /* 끊김 발생 → 다시 조금 쌓고 시작 */
                SDL_PauseAudioDevice(g_adev, 1);
                g_audio_paused = 1;
            }
            if (q > AUDIO_MAX_BYTES) { /* 지연이 쌓였음 → 비우고 최신 소리부터 */
                SDL_ClearQueuedAudio(g_adev);
                SDL_PauseAudioDevice(g_adev, 1);
                g_audio_paused = 1;
            }
            SDL_QueueAudio(g_adev, pkt + 5, (Uint32)((n - 5) & ~3));
            if (g_audio_paused && SDL_GetQueuedAudioSize(g_adev) >= AUDIO_START_BYTES) {
                SDL_PauseAudioDevice(g_adev, 0);
                g_audio_paused = 0;
            }
            continue;
        }
        if (pkt[0] != 0x80 || n < HDR_SIZE) continue;

        uint32_t fid = get32(pkt + 1);
        int idx = get16(pkt + 5), count = get16(pkt + 7);
        int key = pkt[9] & 1;
        int len = n - HDR_SIZE;
        SDL_AtomicAdd(&st_bytes, n);
        if (count == 0 || count > MAX_CHUNKS || idx >= count) continue;

        if (have_cur && (int32_t)(fid - cur_id) < 0) continue; /* 지난 프레임 */
        if (!have_cur || fid != cur_id) {
            /* 새 프레임 시작: 이전 프레임이 미완성이었거나 프레임 번호가 건너뛰었으면 손실 */
            if (have_cur && (!cur_done || fid != cur_id + 1)) {
                SDL_AtomicAdd(&st_lost, 1);
                if (!key) { waiting_key = 1; request_idr(); }
            }
            have_cur = 1; cur_done = 0;
            cur_id = fid; cur_count = count; cur_recv = 0; cur_size = 0; cur_key = key;
            cur_w = get16(pkt + 10); cur_h = get16(pkt + 12);
            memset(got, 0, (size_t)count);
        }
        if (cur_done || got[idx]) continue;
        got[idx] = 1;
        cur_recv++;
        memcpy(asm_buf + (size_t)idx * CHUNK_PAYLOAD, pkt + HDR_SIZE, (size_t)len);
        if (idx == count - 1) cur_size = (count - 1) * CHUNK_PAYLOAD + len;

        if (cur_recv == cur_count) {
            cur_done = 1;
            if (waiting_key && !cur_key) { request_idr(); continue; }
            waiting_key = 0;

            SDL_LockMutex(g_q_mutex);
            if (g_q_count == QUEUE_LEN) {
                /* 메인 스레드가 못 따라옴 → 큐 비우고 키프레임부터 다시 */
                g_q_count = 0;
                waiting_key = 1;
                SDL_UnlockMutex(g_q_mutex);
                request_idr();
                continue;
            }
            Frame *f = &g_q[(g_q_head + g_q_count) % QUEUE_LEN];
            memcpy(f->data, asm_buf, (size_t)cur_size);
            memset(f->data + cur_size, 0, AV_INPUT_BUFFER_PADDING_SIZE);
            f->size = cur_size; f->keyframe = cur_key; f->w = cur_w; f->h = cur_h;
            f->t_complete = now_us();
            g_q_count++;
            SDL_UnlockMutex(g_q_mutex);

            SDL_Event ev; SDL_zero(ev); ev.type = g_ev_frame;
            SDL_PushEvent(&ev);
        }
    }
    free(asm_buf); free(got);
    return 0;
}

/* ---------- 디코더 ---------- */
static AVCodecContext *g_dec;
static enum AVPixelFormat g_hw_fmt = AV_PIX_FMT_NONE;

static enum AVPixelFormat get_hw_format(AVCodecContext *ctx, const enum AVPixelFormat *fmts) {
    (void)ctx;
    for (const enum AVPixelFormat *p = fmts; *p != AV_PIX_FMT_NONE; p++)
        if (*p == g_hw_fmt) return *p;
    fprintf(stderr, "하드웨어 디코딩 불가 → 소프트웨어 디코딩\n");
    for (const enum AVPixelFormat *p = fmts; *p != AV_PIX_FMT_NONE; p++)
        if (!(av_pix_fmt_desc_get(*p)->flags & AV_PIX_FMT_FLAG_HWACCEL)) return *p;
    return AV_PIX_FMT_NONE;
}

static int open_decoder(void) {
    const AVCodec *codec = avcodec_find_decoder(AV_CODEC_ID_H264);
    if (!codec) return -1;
    g_dec = avcodec_alloc_context3(codec);
    g_dec->flags |= AV_CODEC_FLAG_LOW_DELAY;
    g_dec->flags2 |= AV_CODEC_FLAG2_FAST;
    /* 프레임 스레딩은 스레드 수만큼 지연을 만든다 → 슬라이스 스레딩만 */
    g_dec->thread_type = FF_THREAD_SLICE;
    g_dec->thread_count = 4;

    if (g_hw) {
#ifdef _WIN32
        enum AVHWDeviceType type = AV_HWDEVICE_TYPE_D3D11VA;
#elif defined(__APPLE__)
        enum AVHWDeviceType type = AV_HWDEVICE_TYPE_VIDEOTOOLBOX;
#else
        enum AVHWDeviceType type = AV_HWDEVICE_TYPE_VAAPI;
#endif
        AVBufferRef *dev = NULL;
        for (int i = 0;; i++) {
            const AVCodecHWConfig *c = avcodec_get_hw_config(codec, i);
            if (!c) break;
            if ((c->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) && c->device_type == type) {
                g_hw_fmt = c->pix_fmt;
                break;
            }
        }
        if (g_hw_fmt != AV_PIX_FMT_NONE && av_hwdevice_ctx_create(&dev, type, NULL, NULL, 0) == 0) {
            g_dec->hw_device_ctx = dev;
            g_dec->get_format = get_hw_format;
            printf("하드웨어 디코딩: %s\n", av_hwdevice_get_type_name(type));
        } else {
            g_hw_fmt = AV_PIX_FMT_NONE;
            printf("하드웨어 디코더 없음 → 소프트웨어 디코딩\n");
        }
    }
    return avcodec_open2(g_dec, codec, NULL);
}

/* ---------- 입력 전송 ---------- */
static int g_relative = 0;
static SDL_Rect g_video_rect;
static Uint8 g_keys_down[SDL_NUM_SCANCODES];

static void send_key(int sc, int down) {
    uint8_t p[4] = {0x14};
    put16(p + 1, (uint16_t)sc);
    p[3] = (uint8_t)down;
    input_send(p, 4);
}
static void release_all_keys(void) {
    for (int i = 0; i < SDL_NUM_SCANCODES; i++)
        if (g_keys_down[i]) { send_key(i, 0); g_keys_down[i] = 0; }
}
static void set_relative(SDL_Window *win, int on) {
    g_relative = on;
    SDL_SetRelativeMouseMode(on ? SDL_TRUE : SDL_FALSE);
    SDL_SetWindowKeyboardGrab(win, on ? SDL_TRUE : SDL_FALSE);
}

static void update_title(SDL_Window *win, int vw, int vh, double fps, double mbps, double dec_ms,
                         double lat_ms, int lost) {
    char t[256];
    snprintf(t, sizeof(t),
             "QuickLink — %dx%d | %.0f fps | %.1f Mbps | 디코드 %.1fms | 수신→화면 %.1fms | RTT %.1fms | 소리 %dms | 손실 %d | %s",
             vw, vh, fps, mbps, dec_ms, lat_ms, SDL_AtomicGet(&st_rtt_us) / 1000.0,
             g_adev ? (int)(SDL_GetQueuedAudioSize(g_adev) * 1000 / AUDIO_BPS) : 0, lost,
             g_relative ? "마우스 잠금 (Ctrl+Alt+Shift+M 해제)" : "Ctrl+Alt+Shift+M: 게임용 마우스 잠금");
    SDL_SetWindowTitle(win, t);
}

static void usage(void) {
    printf("사용법: quicklink [맥 IP 주소] [--pin NNNNNN] [--port N] [--bitrate Mbps] [--no-hw] [--no-audio]\n"
           "주소를 생략하면 같은 네트워크의 Mac을 자동으로 찾습니다.\n\n"
           "단축키 (Ctrl+Alt+Shift + …)\n"
           "  M  게임용 마우스 잠금 (상대 이동, 커서 숨김) 켜기/끄기\n"
           "  F  전체화면 켜기/끄기\n"
           "  Q  종료\n");
}

/* ---------- 같은 네트워크의 Mac 찾기 ---------- */
typedef struct { uint8_t id[8]; char name[80]; struct sockaddr_in addr; } Host;
#define MAX_HOSTS 6

static int broadcast_targets(uint32_t *out, int max) { /* 네트워크 바이트 순서 */
    int n = 0;
    out[n++] = htonl(INADDR_LOOPBACK);
    out[n++] = INADDR_BROADCAST;
#ifdef _WIN32
    /* VPN·가상 어댑터가 있어도 모든 네트워크로 보낸다 */
    INTERFACE_INFO info[32];
    DWORD got = 0;
    SOCKET q = socket(AF_INET, SOCK_DGRAM, 0);
    if (WSAIoctl(q, SIO_GET_INTERFACE_LIST, NULL, 0, info, sizeof(info), &got, NULL, NULL) == 0)
        for (DWORD i = 0; i < got / sizeof(info[0]) && n < max; i++) {
            if (!(info[i].iiFlags & IFF_UP) || (info[i].iiFlags & IFF_LOOPBACK)) continue;
            uint32_t ip = info[i].iiAddress.AddressIn.sin_addr.s_addr;
            uint32_t mask = info[i].iiNetmask.AddressIn.sin_addr.s_addr;
            out[n++] = ip | ~mask;
        }
    closesocket(q);
#else
    struct ifaddrs *ifa = NULL;
    if (getifaddrs(&ifa) == 0) {
        for (struct ifaddrs *p = ifa; p && n < max; p = p->ifa_next)
            if (p->ifa_addr && p->ifa_addr->sa_family == AF_INET && (p->ifa_flags & IFF_BROADCAST) && p->ifa_broadaddr)
                out[n++] = ((struct sockaddr_in *)p->ifa_broadaddr)->sin_addr.s_addr;
        freeifaddrs(ifa);
    }
#endif
    return n;
}

static void draw_waiting(SDL_Renderer *ren) { /* 점 세 개가 차례로 밝아진다 */
    int w, h;
    SDL_GetRendererOutputSize(ren, &w, &h);
    SDL_SetRenderDrawColor(ren, 18, 20, 24, 255);
    SDL_RenderClear(ren);
    int on = (SDL_GetTicks() / 300) % 3, d = SDL_max(h / 50, 8);
    for (int i = 0; i < 3; i++) {
        int c = i == on ? 230 : 80;
        SDL_SetRenderDrawColor(ren, c, c, c, 255);
        SDL_Rect r = {w / 2 + (i - 1) * d * 3 - d / 2, h / 2 - d / 2, d, d};
        SDL_RenderFillRect(ren, &r);
    }
    SDL_RenderPresent(ren);
}

/* 0 = 선택됨, -1 = 사용자가 취소 */
static int discover(SDL_Window *win, SDL_Renderer *ren, struct sockaddr_in *out) {
    sock_t s = socket(AF_INET, SOCK_DGRAM, 0);
    int one = 1, result = -1;
    setsockopt(s, SOL_SOCKET, SO_BROADCAST, (const char *)&one, sizeof(one));
    SDL_SetWindowTitle(win, "QuickLink: Mac을 찾는 중…");
    for (;;) {
        Host hosts[MAX_HOSTS];
        int n = 0;
        Uint32 start = SDL_GetTicks(), first = 0, sent = 0;
        while (SDL_GetTicks() - start < 5000 && !(n && SDL_GetTicks() - first > 600)) {
            SDL_Event ev;
            while (SDL_PollEvent(&ev))
                if (ev.type == SDL_QUIT) goto done;
            draw_waiting(ren);
            if (!sent || SDL_GetTicks() - sent > 500) {
                uint32_t targets[34];
                int tn = broadcast_targets(targets, 34);
                const uint8_t q[6] = {0x04, 'Q', 'L', 'N', 'K', 1};
                for (int i = 0; i < tn; i++) {
                    struct sockaddr_in a = {0};
                    a.sin_family = AF_INET;
                    a.sin_port = htons((uint16_t)g_port);
                    a.sin_addr.s_addr = targets[i];
                    sendto(s, (const char *)q, 6, 0, (struct sockaddr *)&a, sizeof(a));
                }
                sent = SDL_GetTicks();
            }
            fd_set fds;
            struct timeval tv = {0, 30000};
            FD_ZERO(&fds);
            FD_SET(s, &fds);
            if (select((int)s + 1, &fds, NULL, NULL, &tv) <= 0) continue;
            uint8_t b[256];
            struct sockaddr_in from;
            socklen_t fl = sizeof(from);
            int len = recvfrom(s, (char *)b, sizeof(b), 0, (struct sockaddr *)&from, &fl);
            if (len < 14 || b[0] != 0x84 || memcmp(b + 1, "QLNK", 4)) continue;
            int dup = 0;
            for (int i = 0; i < n; i++) dup |= !memcmp(hosts[i].id, b + 6, 8);
            if (dup || n == MAX_HOSTS) continue;
            if (!n) first = SDL_GetTicks();
            memcpy(hosts[n].id, b + 6, 8);
            snprintf(hosts[n].name, sizeof(hosts[n].name), "%.*s", len - 14, (const char *)b + 14);
            hosts[n].addr = from;
            printf("찾음: %s (%s)\n", hosts[n].name, inet_ntoa(from.sin_addr));
            fflush(stdout);
            n++;
        }
        if (n == 1) { *out = hosts[0].addr; result = 0; break; }
        if (g_test_frames) break; /* 자동 테스트에서는 묻지 않는다 */

        SDL_MessageBoxButtonData btn[MAX_HOSTS + 1];
        SDL_zeroa(btn);
        SDL_MessageBoxData box = {SDL_MESSAGEBOX_INFORMATION, win, "QuickLink", NULL, 0, btn, NULL};
        int hit = -1;
        if (n > 1) {
            box.message = "어느 Mac에 연결할까요?";
            for (int i = 0; i < n; i++) { btn[i].buttonid = i; btn[i].text = hosts[i].name; }
            box.numbuttons = n;
        } else {
            box.message = "Mac을 찾지 못했습니다.\n\n"
                          "• Mac에서 QuickLink가 켜져 있고 화면 녹화 권한이 허용됐는지 확인하세요.\n"
                          "• 두 컴퓨터가 같은 공유기에 연결돼 있어야 합니다.\n"
                          "• Windows 방화벽 창이 뜨면 '허용'을 누르세요.";
            btn[0].buttonid = 100; btn[0].text = "다시 찾기"; btn[0].flags = SDL_MESSAGEBOX_BUTTON_RETURNKEY_DEFAULT;
            btn[1].buttonid = 101; btn[1].text = "종료"; btn[1].flags = SDL_MESSAGEBOX_BUTTON_ESCAPEKEY_DEFAULT;
            box.numbuttons = 2;
        }
        if (SDL_ShowMessageBox(&box, &hit) != 0) break;
        if (hit >= 0 && hit < n) { *out = hosts[hit].addr; result = 0; break; }
        if (hit != 100) break;
    }
done:
    CLOSESOCK(s);
    return result;
}

/* ---------- PIN 입력 화면 (7세그먼트 숫자) ---------- */
static void draw_pin(SDL_Renderer *ren, const char *pin, int wrong) {
    static const uint8_t seg[10] = {0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f, 0x6f};
    int w, h, n = (int)strlen(pin);
    SDL_GetRendererOutputSize(ren, &w, &h);
    SDL_SetRenderDrawColor(ren, 18, 20, 24, 255);
    SDL_RenderClear(ren);
    int bw = w / 12, bh = bw * 3 / 2, gap = bw / 4;
    int x = (w - 6 * bw - 5 * gap) / 2, y = (h - bh) / 2;
    for (int i = 0; i < 6; i++, x += bw + gap) {
        SDL_Rect box = {x, y, bw, bh};
        SDL_SetRenderDrawColor(ren, 38, 42, 50, 255);
        SDL_RenderFillRect(ren, &box);
        if (wrong) SDL_SetRenderDrawColor(ren, 230, 80, 80, 255);
        else if (i == n) SDL_SetRenderDrawColor(ren, 90, 160, 255, 255);
        else SDL_SetRenderDrawColor(ren, 80, 86, 98, 255);
        SDL_RenderDrawRect(ren, &box);
        if (i >= n) continue;
        int m = bw / 4, t = SDL_max(bw / 12, 2), dw = bw - 2 * m, dh = bh - 2 * m, dx = x + m, dy = y + m, hh = dh / 2;
        SDL_Rect r[7] = {{dx, dy, dw, t}, {dx + dw - t, dy, t, hh}, {dx + dw - t, dy + hh, t, hh}, {dx, dy + dh - t, dw, t},
                         {dx, dy + hh, t, hh}, {dx, dy, t, hh}, {dx, dy + hh - t / 2, dw, t}};
        SDL_SetRenderDrawColor(ren, 240, 240, 240, 255);
        for (int k = 0; k < 7; k++)
            if (seg[pin[i] - '0'] & (1 << k)) SDL_RenderFillRect(ren, &r[k]);
    }
    SDL_RenderPresent(ren);
}
static int digit_of(int sc) {
    if (sc >= SDL_SCANCODE_1 && sc <= SDL_SCANCODE_9) return sc - SDL_SCANCODE_1 + 1;
    if (sc >= SDL_SCANCODE_KP_1 && sc <= SDL_SCANCODE_KP_9) return sc - SDL_SCANCODE_KP_1 + 1;
    return sc == SDL_SCANCODE_0 || sc == SDL_SCANCODE_KP_0 ? 0 : -1;
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--port") && i + 1 < argc) g_port = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--bitrate") && i + 1 < argc) g_bitrate_mbps = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--no-hw")) g_hw = 0;
        else if (!strcmp(argv[i], "--no-audio")) g_audio = 0;
        else if (!strcmp(argv[i], "--test-frames") && i + 1 < argc) g_test_frames = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--pin") && i + 1 < argc) {
            snprintf(g_pin, sizeof(g_pin), "%s", argv[++i]);
            g_pin_from_arg = 1;
        }
        else if (!strcmp(argv[i], "--version")) { printf("QuickLink " VERSION "\n"); return 0; }
        else if (!strcmp(argv[i], "--help")) { usage(); return 0; }
        else if (argv[i][0] != '-') g_host = argv[i];
        else { usage(); return 1; }
    }

#ifdef _WIN32
    SetConsoleOutputCP(CP_UTF8);
    timeBeginPeriod(1);
    WSADATA wsa;
    WSAStartup(MAKEWORD(2, 2), &wsa);
#endif

    /* SDL */
    SDL_SetHint(SDL_HINT_RENDER_VSYNC, "0"); /* 수직동기 끔: 티어링 대신 최저 지연 */
#ifdef _WIN32
    SDL_SetHint(SDL_HINT_RENDER_DRIVER, "direct3d11");
#endif
    SDL_SetHint(SDL_HINT_MOUSE_RELATIVE_MODE_WARP, "0");
    SDL_SetHint(SDL_HINT_VIDEO_MINIMIZE_ON_FOCUS_LOSS, "0");
    SDL_SetHint(SDL_HINT_WINDOWS_DPI_AWARENESS, "permonitorv2");
    if (SDL_Init(SDL_INIT_VIDEO) != 0) {
        show_msg(SDL_MESSAGEBOX_ERROR, "SDL 초기화 실패", SDL_GetError());
        return 1;
    }
    g_ev_frame = SDL_RegisterEvents(1);
    if (g_audio && SDL_InitSubSystem(SDL_INIT_AUDIO) == 0) {
        SDL_AudioSpec want, have;
        SDL_zero(want);
        want.freq = 48000;
        want.format = AUDIO_S16LSB;
        want.channels = 2;
        want.samples = 256; /* 5.3ms 장치 버퍼 */
        g_adev = SDL_OpenAudioDevice(NULL, 0, &want, &have, 0);
        if (g_adev) printf("오디오: %s, 버퍼 %d샘플\n", SDL_GetCurrentAudioDriver(), have.samples);
        else fprintf(stderr, "오디오 장치를 열 수 없습니다: %s\n", SDL_GetError());
    }
    SDL_Window *win = SDL_CreateWindow("QuickLink — 연결 중…", SDL_WINDOWPOS_CENTERED, SDL_WINDOWPOS_CENTERED,
                                       1280, 800, SDL_WINDOW_RESIZABLE | SDL_WINDOW_ALLOW_HIGHDPI);
    SDL_Renderer *ren = SDL_CreateRenderer(win, -1, SDL_RENDERER_ACCELERATED);
    if (!ren) ren = SDL_CreateRenderer(win, -1, 0);
    if (!win || !ren) {
        show_msg(SDL_MESSAGEBOX_ERROR, "창 생성 실패", SDL_GetError());
        return 1;
    }
    SDL_RendererInfo ri;
    SDL_GetRendererInfo(ren, &ri);
    printf("렌더러: %s\n", ri.name);

    if (open_decoder() < 0) {
        show_msg(SDL_MESSAGEBOX_ERROR, "QuickLink", "H.264 디코더를 열 수 없습니다.");
        return 1;
    }
    g_pref_dir = SDL_GetPrefPath("QuickLink", "Client");

    /* 연결할 Mac 정하기: 주소를 주지 않으면 자동으로 찾는다 */
    struct sockaddr_in addr = {0};
    if (g_host) {
        struct addrinfo hints = {0}, *ai = NULL;
        hints.ai_family = AF_INET;
        hints.ai_socktype = SOCK_DGRAM;
        if (getaddrinfo(g_host, NULL, &hints, &ai) != 0 || !ai) {
            show_msg(SDL_MESSAGEBOX_ERROR, "주소를 찾을 수 없습니다", g_host);
            return 1;
        }
        memcpy(&addr, ai->ai_addr, sizeof(addr));
        addr.sin_port = htons((uint16_t)g_port);
        freeaddrinfo(ai);
    } else if (discover(win, ren, &addr) != 0) {
        SDL_Quit();
        return g_test_frames ? 2 : 0;
    }
    g_sock = socket(AF_INET, SOCK_DGRAM, 0);
    int rcvbuf = 8 * 1024 * 1024;
    setsockopt(g_sock, SOL_SOCKET, SO_RCVBUF, (const char *)&rcvbuf, sizeof(rcvbuf));
    int tos = 0xB8;
    setsockopt(g_sock, IPPROTO_IP, IP_TOS, (const char *)&tos, sizeof(tos));
#ifdef _WIN32
    DWORD tmo = 100;
#else
    struct timeval tmo = {0, 100000};
#endif
    setsockopt(g_sock, SOL_SOCKET, SO_RCVTIMEO, (const char *)&tmo, sizeof(tmo));
    if (connect(g_sock, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        show_msg(SDL_MESSAGEBOX_ERROR, "QuickLink", "네트워크 연결에 실패했습니다.");
        return 1;
    }

    g_q_mutex = SDL_CreateMutex();
    for (int i = 0; i < QUEUE_LEN; i++) g_q[i].data = malloc(MAX_FRAME + AV_INPUT_BUFFER_PADDING_SIZE);
    uint8_t *dec_buf = malloc(MAX_FRAME + AV_INPUT_BUFFER_PADDING_SIZE);
    SDL_Thread *nt = SDL_CreateThread(net_thread, "net", NULL);
    SDL_SetThreadPriority(SDL_THREAD_PRIORITY_HIGH);

    printf("%s:%d 에 연결 중…\n", inet_ntoa(addr.sin_addr), g_port);
    fflush(stdout);

    AVPacket *pkt = av_packet_alloc();
    AVFrame *frm = av_frame_alloc(), *sw = av_frame_alloc();
    SDL_Texture *tex = NULL;
    int tex_w = 0, tex_h = 0;
    Uint32 tex_fmt = 0;
    int vid_w = 0, vid_h = 0;
    int decoded_total = 0;
    int fs = 0, exit_code = 0;

    double dec_acc = 0, lat_acc = 0;
    int stat_frames = 0;
    uint64_t stat_t0 = now_us();
    char typed[7] = "";
    int pin_intro = 0, last_state = -1;

    while (g_running) {
        SDL_Event ev;
        int have = SDL_WaitEventTimeout(&ev, 50);
        while (have) {
            if (ev.type == SDL_QUIT) g_running = 0;
            else if (ev.type == SDL_KEYDOWN && SDL_AtomicGet(&g_state) == ST_NEED_PIN) {
                int d = digit_of(ev.key.keysym.scancode), n = (int)strlen(typed);
                if (d >= 0 && n < 6 && !ev.key.repeat) {
                    typed[n] = (char)('0' + d);
                    typed[n + 1] = 0;
                    SDL_AtomicSet(&g_pin_wrong, 0);
                    if (n == 5) { /* 6자리가 되면 바로 연결 */
                        memcpy(g_pin, typed, 7);
                        typed[0] = 0;
                        SDL_AtomicSet(&g_state, ST_AUTH);
                    }
                } else if (ev.key.keysym.scancode == SDL_SCANCODE_BACKSPACE && n) typed[n - 1] = 0;
            }
            else if (ev.type == SDL_KEYDOWN || ev.type == SDL_KEYUP) {
                SDL_Keymod m = SDL_GetModState();
                int combo = (m & KMOD_CTRL) && (m & KMOD_ALT) && (m & KMOD_SHIFT);
                int sc = ev.key.keysym.scancode;
                if (combo && ev.type == SDL_KEYDOWN && !ev.key.repeat &&
                    (sc == SDL_SCANCODE_M || sc == SDL_SCANCODE_F || sc == SDL_SCANCODE_Q)) {
                    release_all_keys();
                    if (sc == SDL_SCANCODE_M) set_relative(win, !g_relative);
                    if (sc == SDL_SCANCODE_F) {
                        fs = !fs;
                        SDL_SetWindowFullscreen(win, fs ? SDL_WINDOW_FULLSCREEN_DESKTOP : 0);
                    }
                    if (sc == SDL_SCANCODE_Q) g_running = 0;
                } else if (sc > 0 && sc < SDL_NUM_SCANCODES) {
                    int down = ev.type == SDL_KEYDOWN;
                    g_keys_down[sc] = (Uint8)down;
                    send_key(sc, down);
                }
            } else if (ev.type == SDL_MOUSEMOTION) {
                if (g_relative) {
                    uint8_t p[5] = {0x11};
                    put16(p + 1, (uint16_t)(int16_t)ev.motion.xrel);
                    put16(p + 3, (uint16_t)(int16_t)ev.motion.yrel);
                    input_send(p, 5);
                } else if (g_video_rect.w > 0) {
                    /* 창 좌표 → 렌더 좌표(HiDPI 보정) → 영상 영역 내 정규화 좌표 */
                    int ww, wh, rw, rh;
                    SDL_GetWindowSize(win, &ww, &wh);
                    SDL_GetRendererOutputSize(ren, &rw, &rh);
                    double x = ev.motion.x * (double)rw / ww - g_video_rect.x;
                    double y = ev.motion.y * (double)rh / wh - g_video_rect.y;
                    if (x < 0) x = 0;
                    if (y < 0) y = 0;
                    if (x > g_video_rect.w) x = g_video_rect.w;
                    if (y > g_video_rect.h) y = g_video_rect.h;
                    uint8_t p[5] = {0x10};
                    put16(p + 1, (uint16_t)(x / g_video_rect.w * 65535.0));
                    put16(p + 3, (uint16_t)(y / g_video_rect.h * 65535.0));
                    input_send(p, 5);
                }
            } else if (ev.type == SDL_MOUSEBUTTONDOWN || ev.type == SDL_MOUSEBUTTONUP) {
                uint8_t p[3] = {0x12, ev.button.button, ev.type == SDL_MOUSEBUTTONDOWN};
                if (ev.button.button <= 3) input_send(p, 3);
            } else if (ev.type == SDL_MOUSEWHEEL) {
                uint8_t p[5] = {0x13};
                int dir = ev.wheel.direction == SDL_MOUSEWHEEL_FLIPPED ? -1 : 1;
                put16(p + 1, (uint16_t)(int16_t)(ev.wheel.x * dir));
                put16(p + 3, (uint16_t)(int16_t)(ev.wheel.y * dir));
                input_send(p, 5);
            } else if (ev.type == SDL_WINDOWEVENT && ev.window.event == SDL_WINDOWEVENT_FOCUS_LOST) {
                release_all_keys();
                if (g_relative) set_relative(win, 0);
            }
            have = SDL_PollEvent(&ev);
        }

        /* 연결 상태에 따른 화면 */
        int state = SDL_AtomicGet(&g_state);
        if (state != ST_OK) {
            if (last_state == ST_OK) {
                memset(g_keys_down, 0, sizeof(g_keys_down));
                if (g_relative) set_relative(win, 0);
            }
            if (state == ST_NEED_PIN) {
                if (g_test_frames) { printf("PIN 필요\n"); fflush(stdout); g_running = 0; exit_code = 3; break; }
                SDL_SetWindowTitle(win, SDL_AtomicGet(&g_pin_wrong)
                                            ? "QuickLink: PIN이 틀렸습니다. Mac 메뉴 막대에서 확인해 다시 입력하세요"
                                            : "QuickLink: Mac에 표시된 6자리 PIN을 입력하세요");
                draw_pin(ren, typed, SDL_AtomicGet(&g_pin_wrong));
                if (!pin_intro) {
                    pin_intro = 1;
                    show_msg(SDL_MESSAGEBOX_INFORMATION, "처음 연결하는 Mac입니다",
                             "Mac 화면 위 메뉴 막대의 QuickLink(화면 모양) 아이콘을 누르면 6자리 PIN이 보입니다.\n"
                             "확인을 누르고 숫자를 입력하세요. 다음부터는 묻지 않습니다.");
                }
            } else if (state == ST_AUTH) {
                SDL_SetWindowTitle(win, SDL_AtomicGet(&g_silent) ? "QuickLink: Mac이 응답하지 않습니다. 계속 시도하는 중…"
                                                                 : "QuickLink: 연결 중…");
                draw_waiting(ren);
            } else {
                show_msg(SDL_MESSAGEBOX_INFORMATION, "QuickLink",
                         state == ST_LOCKED ? "PIN을 여러 번 틀려 잠겼습니다. 1분 뒤에 다시 실행하세요."
                                            : "Mac에서 연결을 끊었거나 다른 기기가 연결했습니다.");
                exit_code = 4;
                break;
            }
        }
        last_state = state;

        /* 쌓인 프레임을 모두 디코드하고 마지막 것만 화면에 표시 */
        int shown = 0;
        uint64_t last_complete = 0;
        for (;;) {
            SDL_LockMutex(g_q_mutex);
            if (g_q_count == 0) { SDL_UnlockMutex(g_q_mutex); break; }
            Frame *f = &g_q[g_q_head];
            memcpy(dec_buf, f->data, (size_t)f->size + AV_INPUT_BUFFER_PADDING_SIZE);
            int size = f->size;
            last_complete = f->t_complete;
            vid_w = f->w; vid_h = f->h;
            g_q_head = (g_q_head + 1) % QUEUE_LEN;
            g_q_count--;
            SDL_UnlockMutex(g_q_mutex);

            uint64_t t0 = now_us();
            pkt->data = dec_buf;
            pkt->size = size;
            if (avcodec_send_packet(g_dec, pkt) < 0) { request_idr(); continue; }
            while (avcodec_receive_frame(g_dec, frm) == 0) {
                AVFrame *out = frm;
                if (frm->format == g_hw_fmt && g_hw_fmt != AV_PIX_FMT_NONE) {
                    av_frame_unref(sw);
                    if (av_hwframe_transfer_data(sw, frm, 0) < 0) continue;
                    out = sw;
                }
                Uint32 fmt = out->format == AV_PIX_FMT_NV12 ? SDL_PIXELFORMAT_NV12 : SDL_PIXELFORMAT_IYUV;
                if (!tex || tex_w != out->width || tex_h != out->height || tex_fmt != fmt) {
                    if (tex) SDL_DestroyTexture(tex);
                    tex = SDL_CreateTexture(ren, fmt, SDL_TEXTUREACCESS_STREAMING, out->width, out->height);
                    tex_w = out->width; tex_h = out->height; tex_fmt = fmt;
                    printf("영상 %dx%d (%s)\n", tex_w, tex_h, fmt == SDL_PIXELFORMAT_NV12 ? "NV12" : "YUV420P");
                }
                if (fmt == SDL_PIXELFORMAT_NV12)
                    SDL_UpdateNVTexture(tex, NULL, out->data[0], out->linesize[0], out->data[1], out->linesize[1]);
                else
                    SDL_UpdateYUVTexture(tex, NULL, out->data[0], out->linesize[0], out->data[1], out->linesize[1],
                                         out->data[2], out->linesize[2]);
                shown = 1;
                decoded_total++;
            }
            dec_acc += (now_us() - t0) / 1000.0;
        }

        if (shown && tex) {
            int rw, rh;
            SDL_GetRendererOutputSize(ren, &rw, &rh);
            double s = SDL_min((double)rw / tex_w, (double)rh / tex_h);
            g_video_rect.w = (int)(tex_w * s);
            g_video_rect.h = (int)(tex_h * s);
            g_video_rect.x = (rw - g_video_rect.w) / 2;
            g_video_rect.y = (rh - g_video_rect.h) / 2;
            SDL_SetRenderDrawColor(ren, 0, 0, 0, 255);
            SDL_RenderClear(ren);
            SDL_RenderCopy(ren, tex, NULL, &g_video_rect);
            SDL_RenderPresent(ren);
            lat_acc += (now_us() - last_complete) / 1000.0;
            stat_frames++;
        }

        uint64_t t = now_us();
        if (t - stat_t0 >= 1000000) {
            double secs = (t - stat_t0) / 1e6;
            double fps = stat_frames / secs;
            double mbps = SDL_AtomicSet(&st_bytes, 0) * 8 / secs / 1e6;
            int lost = SDL_AtomicGet(&st_lost);
            double dec_ms = stat_frames ? dec_acc / stat_frames : 0;
            double lat_ms = stat_frames ? lat_acc / stat_frames : 0;
            if (state == ST_OK) {
                if (SDL_AtomicGet(&g_silent)) SDL_SetWindowTitle(win, "QuickLink: 연결이 끊겼습니다. 다시 연결하는 중…");
                else update_title(win, vid_w, vid_h, fps, mbps, dec_ms, lat_ms, lost);
            }
            if (g_test_frames)
                printf("[통계] %.0f fps, %.1f Mbps, 디코드 %.2fms, 수신→화면 %.2fms, RTT %.2fms, 오디오 %d패킷/s, 손실 %d\n",
                       fps, mbps, dec_ms, lat_ms, SDL_AtomicGet(&st_rtt_us) / 1000.0, SDL_AtomicSet(&st_audio_pkts, 0),
                       lost), fflush(stdout);
            dec_acc = lat_acc = 0;
            stat_frames = 0;
            stat_t0 = t;
        }
        if (g_test_frames && decoded_total >= g_test_frames) {
            printf("테스트 완료: %d 프레임 디코드\n", decoded_total);
            g_running = 0;
        }
    }

    release_all_keys();
    uint8_t bye = 0x07;
    input_send(&bye, 1);
    g_running = 0;
    SDL_WaitThread(nt, NULL);
    if (g_adev) SDL_CloseAudioDevice(g_adev);
    CLOSESOCK(g_sock);
    SDL_Quit();
    return exit_code;
}
