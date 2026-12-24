//! 패킷 형식(PROTOCOL.md 참고)과 영상 프레임 재조립.
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Instant;

pub const PORT: u16 = 47800;
pub const VERSION: u8 = 2;
pub const MAGIC: &[u8; 4] = b"QLNK";

// 조종하는 쪽 → 조종받는 쪽
pub const HELLO: u8 = 0x01;
pub const REQ_IDR: u8 = 0x02;
pub const PING: u8 = 0x03;
pub const DISCOVER: u8 = 0x04;
pub const AUTH_REQ: u8 = 0x05;
pub const AUTH: u8 = 0x06;
pub const BYE: u8 = 0x07;
pub const NACK: u8 = 0x08;
pub const MOUSE_ABS: u8 = 0x10;
pub const MOUSE_REL: u8 = 0x11;
pub const MOUSE_BTN: u8 = 0x12;
pub const WHEEL: u8 = 0x13;
pub const KEY: u8 = 0x14;
pub const LANG: u8 = 0x15;
// 조종받는 쪽 → 조종하는 쪽
pub const VIDEO: u8 = 0x80;
pub const AUDIO: u8 = 0x81;
pub const PONG: u8 = 0x83;
pub const HERE: u8 = 0x84;
pub const CHALLENGE: u8 = 0x85;
pub const AUTH_RESULT: u8 = 0x86;
pub const SESSION_END: u8 = 0x87;

pub const VIDEO_HDR: usize = 22;
pub const CHUNK: usize = 1340;
/// 프레임 전체를 다시 보내 달라는 뜻의 조각 번호
pub const ALL_CHUNKS: u16 = 0xffff;
const MAX_CHUNKS: usize = 12_000; // 약 16MB

/// 프로세스 시작 기준 단조 시계(µs)
pub fn now_us() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1_000_000
}

pub fn u16_at(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
pub fn i16_at(b: &[u8], o: usize) -> i16 { i16::from_le_bytes([b[o], b[o + 1]]) }
pub fn u32_at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
pub fn u64_at(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("운영체제 난수를 읽을 수 없습니다");
    b
}

fn mac(pin: &str, host_nonce: &[u8], client_nonce: &[u8], host_id: &[u8]) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(pin.as_bytes()).unwrap();
    m.update(b"QL2");
    m.update(host_nonce);
    m.update(client_nonce);
    m.update(host_id);
    m
}
pub fn proof(pin: &str, host_nonce: &[u8], client_nonce: &[u8], host_id: &[u8]) -> [u8; 32] {
    mac(pin, host_nonce, client_nonce, host_id).finalize().into_bytes().into()
}
pub fn check_proof(pin: &str, host_nonce: &[u8], client_nonce: &[u8], host_id: &[u8], p: &[u8]) -> bool {
    mac(pin, host_nonce, client_nonce, host_id).verify_slice(p).is_ok() // 상수 시간 비교
}

/// 인코딩된 프레임 하나. 재전송에 대비해 호스트가 잠시 보관한다.
#[derive(Clone)]
pub struct Encoded {
    pub data: Vec<u8>,
    pub key: bool,
    pub width: u16,
    pub height: u16,
    /// 화면을 잡은 시각(호스트 시계). 0이면 지연 통계에서 뺀다.
    pub capture_us: u64,
}

impl Encoded {
    pub fn chunks(&self) -> usize { self.data.len().div_ceil(CHUNK) }
    pub fn packet(&self, id: u32, idx: usize, out: &mut Vec<u8>) {
        out.clear();
        out.push(VIDEO);
        out.extend(id.to_le_bytes());
        out.extend((idx as u16).to_le_bytes());
        out.extend((self.chunks() as u16).to_le_bytes());
        out.push(self.key as u8);
        out.extend(self.width.to_le_bytes());
        out.extend(self.height.to_le_bytes());
        out.extend(self.capture_us.to_le_bytes());
        let start = idx * CHUNK;
        out.extend(&self.data[start..(start + CHUNK).min(self.data.len())]);
    }
}

struct Partial {
    data: Vec<u8>,
    got: Vec<bool>,
    left: usize,
    len: usize,
    highest: usize,
    key: bool,
    capture_us: u64,
    first_us: u64,
    last_us: u64,
    nack_us: u64,
}

#[derive(Debug)]
pub struct Frame {
    pub data: Vec<u8>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub key: bool,
    pub capture_us: u64,
    /// 마지막 조각이 도착한 시각
    pub done_us: u64,
}

/// 조각을 모아 순서대로 프레임을 내보낸다. 빠진 조각은 바로 다시 요청한다.
#[derive(Default)]
pub struct Assembler {
    parts: BTreeMap<u32, Partial>,
    next: Option<u32>,
    /// 다음 프레임이 빠져 기다리기 시작한 시각
    stalled_us: u64,
    /// 통째로 빠진 프레임을 마지막으로 요청한 시각
    asked: BTreeMap<u32, u64>,
    pub lost: u64,
    pub recovered: u64,
    /// 왕복 시간. 재요청과 포기 시점을 여기에 맞춘다.
    pub rtt_us: u64,
    /// 받은 조각 수와 빠져서 처음 요청한 조각 수(회선 상태 판단용)
    pub arrived: u64,
    pub missed: u64,
    /// 마지막으로 조각이 온 시각과, 끊겼다가 다시 오기 시작한 시각
    heard_us: u64,
    resumed_us: u64,
}

/// 이만큼 아무 조각도 오지 않으면 손실이 아니라 회선이 멈춘 것으로 본다
const SILENT_US: u64 = 35_000;
const NACK_AGAIN_US: u64 = 6_000;
const TAIL_US: u64 = 3_000;
const GIVE_UP_US: u64 = 60_000;
/// 조각이 계속 오고 있어도 이보다 오래 걸리면 새로 시작한다
const GIVE_UP_MAX_US: u64 = 1_500_000;

impl Assembler {
    /// 요청에 대한 답이 올 수 있는 시간
    fn again(&self) -> u64 { NACK_AGAIN_US.max(self.rtt_us * 5 / 4 + 3_000) }
    fn tail(&self) -> u64 { TAIL_US.max(self.rtt_us / 2) }
    /// `since`부터 기다린 프레임을 포기할지. 조각이 들어오는 동안은 기다린다.
    fn hopeless(&self, since: u64, last: u64, now: u64) -> bool {
        // Wi-Fi가 잠깐 멈춘 동안에는 아무것도 오지 않는다. 버리고 새로 받는 것보다 기다리는 편이 빠르다.
        if now.saturating_sub(self.heard_us) > SILENT_US { return now - since > GIVE_UP_MAX_US }
        let since = since.max(self.resumed_us).min(now);
        let quiet = GIVE_UP_US / 2 + self.rtt_us * 2;
        now - since > GIVE_UP_MAX_US || now - since > GIVE_UP_US + self.rtt_us * 3 && now.saturating_sub(last) > quiet
    }
    /// VIDEO 패킷 하나를 넣는다.
    pub fn push(&mut self, p: &[u8], now: u64) {
        if p.len() <= VIDEO_HDR { return }
        let (id, idx, count) = (u32_at(p, 1), u16_at(p, 5) as usize, u16_at(p, 7) as usize);
        let body = &p[VIDEO_HDR..];
        if count == 0 || count > MAX_CHUNKS || idx >= count || body.len() > CHUNK { return }
        if idx + 1 < count && body.len() != CHUNK { return }
        if now.saturating_sub(self.heard_us) > SILENT_US { self.resumed_us = now }
        self.heard_us = now;
        match self.next {
            // 호스트가 다시 시작해 번호가 처음으로 돌아갔으면 새로 맞춘다
            Some(n) if id < n => {
                if n - id < 1000 { return }
                self.reset();
            }
            Some(n) if id - n > 1000 => self.reset(),
            _ => {}
        }
        let e = self.parts.entry(id).or_insert_with(|| Partial {
            data: vec![0; count * CHUNK],
            got: vec![false; count],
            left: count,
            len: 0,
            highest: 0,
            key: p[9] & 1 != 0,
            capture_us: u64_at(p, 14),
            first_us: now,
            last_us: now,
            nack_us: 0,
        });
        if e.got.len() != count || e.got[idx] { return }
        e.got[idx] = true;
        self.arrived += 1;
        e.left -= 1;
        e.last_us = now;
        if idx < e.highest { self.recovered += 1 }
        e.highest = e.highest.max(idx);
        e.data[idx * CHUNK..idx * CHUNK + body.len()].copy_from_slice(body);
        if idx + 1 == count { e.len = idx * CHUNK + body.len() }
    }

    pub fn reset(&mut self) {
        self.parts.clear();
        self.asked.clear();
        self.next = None;
        self.stalled_us = 0;
    }

    /// 해독할 수 있는 다음 프레임
    pub fn pop(&mut self, now: u64) -> Option<Frame> {
        // 완성된 키프레임이 있으면 그 앞의 빠진 프레임은 기다리지 않는다
        let key = self.parts.iter().rev().find(|(_, p)| p.key && p.left == 0).map(|(id, _)| *id);
        let id = match (self.next, key) {
            (None, k) => k?,
            (Some(n), k) => {
                if self.parts.get(&n).is_some_and(|p| p.left == 0) { n } else { k.filter(|k| *k > n)? }
            }
        };
        self.parts = self.parts.split_off(&id);
        let mut p = self.parts.remove(&id)?;
        self.asked = self.asked.split_off(&id);
        self.next = Some(id.wrapping_add(1));
        self.stalled_us = 0;
        p.data.truncate(p.len);
        Some(Frame { data: p.data, key: p.key, capture_us: p.capture_us,
                     done_us: p.last_us.min(now) })
    }

    /// (다시 요청할 조각들, 키프레임이 필요한지)
    pub fn missing(&mut self, now: u64) -> (Vec<(u32, Vec<u16>)>, bool) {
        let mut out = vec![];
        let (again, tail) = (self.again(), self.tail());
        let Some((&newest, _)) = self.parts.last_key_value() else { return (out, false) };
        let Some(next) = self.next else {
            // 시작 직후: 첫 키프레임이 다 모이기를 기다리되, 오래 걸리면 새로 요청
            let stuck = self.parts.values().all(|p| self.hopeless(p.first_us, p.last_us, now));
            if stuck { self.parts.clear() }
            for (id, p) in self.parts.iter_mut().filter(|(_, p)| p.key) { self.missed += nack_part(*id, p, newest, now, again, tail, &mut out) }
            return (out, stuck);
        };
        if self.stalled_us == 0 { self.stalled_us = now }
        let last = self.parts.get(&next).map_or(0, |p| p.last_us);
        if self.hopeless(self.stalled_us, last, now) {
            self.lost += 1;
            self.reset();
            return (vec![], true);
        }
        for id in next..=newest {
            match self.parts.get_mut(&id) {
                Some(p) => self.missed += nack_part(id, p, newest, now, again, tail, &mut out),
                None => {
                    // 조각이 하나도 오지 않은 프레임: 자리를 만들지 않고 전체를 요청
                    let at = self.asked.entry(id).or_insert(0);
                    if *at == 0 { self.missed += 1 }
                    if *at == 0 || now - *at >= again { *at = now; out.push((id, vec![ALL_CHUNKS])) }
                }
            }
        }
        (out, false)
    }
}

/// 빠진 조각을 요청 목록에 넣고, 처음 요청한 조각 수를 돌려준다.
fn nack_part(id: u32, p: &mut Partial, newest: u32, now: u64, again: u64, tail: u64, out: &mut Vec<(u32, Vec<u16>)>) -> u64 {
    if p.left == 0 || p.nack_us != 0 && now - p.nack_us < again { return 0 }
    // 뒤쪽 조각이 이미 왔거나, 다음 프레임이 왔거나, 잠시 조용하면 빠진 것으로 본다
    let end = if id < newest || now - p.last_us > tail { p.got.len() } else { p.highest };
    let v: Vec<u16> = p.got[..end].iter().enumerate().filter(|(_, g)| !**g).map(|(i, _)| i as u16).take(600).collect();
    if v.is_empty() { return 0 }
    let first = if p.nack_us == 0 { v.len() as u64 } else { 0 };
    p.nack_us = now;
    out.push((id, v));
    first
}

pub fn nack_packet(id: u32, idx: &[u16]) -> Vec<u8> {
    let mut p = vec![NACK];
    p.extend(id.to_le_bytes());
    for i in idx { p.extend(i.to_le_bytes()) }
    p
}

/// Annex-B 스트림을 NAL 단위로 나눈다(시작 코드 제외).
pub fn nals(b: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i + 2] > 1 { i += 3 }
        else if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 { starts.push(i); i += 3 }
        else { i += 1 }
    }
    let mut out = vec![];
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).copied().unwrap_or(b.len());
        while e > s + 3 && b[e - 1] == 0 { e -= 1 } // 4바이트 시작 코드의 앞쪽 0과 끝 채움
        if e > s + 3 { out.push(&b[s + 3..e]) }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(n: usize, key: bool, seed: u8) -> Encoded {
        Encoded { data: (0..n).map(|i| (i as u8) ^ seed).collect(), key, width: 64, height: 32, capture_us: 5 }
    }
    fn packets(e: &Encoded, id: u32) -> Vec<Vec<u8>> {
        (0..e.chunks()).map(|i| { let mut v = vec![]; e.packet(id, i, &mut v); v }).collect()
    }

    #[test]
    fn 순서가_섞여도_조립된다() {
        let e = enc(5000, true, 3);
        let mut a = Assembler::default();
        for p in packets(&e, 1).iter().rev() { a.push(p, 10) }
        let f = a.pop(10).unwrap();
        assert_eq!(f.data, e.data);
        assert!(f.key && f.capture_us == 5);
        assert!(a.pop(10).is_none());
    }

    #[test]
    fn 조각_크기에_딱_맞는_프레임() {
        for n in [1, CHUNK, CHUNK * 2, CHUNK * 2 + 1] {
            let e = enc(n, true, 1);
            let mut a = Assembler::default();
            for p in packets(&e, 7) { a.push(&p, 1) }
            assert_eq!(a.pop(1).unwrap().data, e.data);
        }
    }

    #[test]
    fn 빠진_조각만_다시_요청하고_복구한다() {
        let (k, d) = (enc(100, true, 0), enc(6000, false, 9));
        let mut a = Assembler::default();
        a.push(&packets(&k, 1)[0], 0);
        a.pop(0).unwrap();
        let ps = packets(&d, 2);
        for (i, p) in ps.iter().enumerate() { if i != 2 { a.push(p, 10_000) } }
        assert!(a.pop(10_000).is_none());
        let (m, idr) = a.missing(10_000);
        assert_eq!(m, vec![(2, vec![2])]);
        assert!(!idr);
        assert!(a.missing(11_000).0.is_empty(), "바로 반복해서 요청하지 않는다");
        a.push(&ps[2], 11_000);
        assert_eq!(a.pop(11_000).unwrap().data, d.data);
    }

    #[test]
    fn 통째로_빠진_프레임과_마지막_조각() {
        let mut a = Assembler::default();
        a.push(&packets(&enc(10, true, 0), 1)[0], 0);
        a.pop(0).unwrap();
        a.push(&packets(&enc(10, false, 0), 3)[0], 10_000);
        assert!(a.pop(10_000).is_none(), "순서를 건너뛰지 않는다");
        assert_eq!(a.missing(10_000).0, vec![(2, vec![ALL_CHUNKS])]);

        let mut a = Assembler::default();
        a.push(&packets(&enc(10, true, 0), 1)[0], 0);
        a.pop(0).unwrap();
        a.push(&packets(&enc(CHUNK + 1, false, 0), 2)[0], 10_000);
        assert!(a.missing(10_500).0.is_empty());
        assert_eq!(a.missing(14_000).0, vec![(2, vec![1])]);
    }

    #[test]
    fn 복구가_안_되면_키프레임을_요청하고_이어간다() {
        let mut a = Assembler::default();
        a.push(&packets(&enc(10, true, 0), 1)[0], 0);
        a.pop(0).unwrap();
        a.push(&packets(&enc(10, false, 0), 3)[0], 1_000);
        a.missing(1_000);
        // 다른 조각은 계속 오는데 빠진 것만 오지 않는다
        for i in 1..10 { a.push(&packets(&enc(10, false, 0), 3)[0], i * 10_000); }
        assert!(a.missing(100_000).1);
        a.push(&packets(&enc(10, false, 0), 4)[0], 100_100);
        assert!(a.pop(100_100).is_none(), "키프레임 전에는 해독하지 않는다");
        a.push(&packets(&enc(10, true, 0), 5)[0], 100_200);
        assert!(a.pop(100_200).unwrap().key);
    }

    #[test]
    fn 느린_회선에서는_천천히_오는_키프레임을_버리지_않는다() {
        let k = enc(CHUNK * 60, true, 0);
        let mut a = Assembler { rtt_us: 10_000, ..Default::default() };
        for (i, p) in packets(&k, 1).iter().enumerate() {
            let now = 1_000 + i as u64 * 4_000; // 다 오는 데 240ms
            a.push(p, now);
            let (m, idr) = a.missing(now);
            assert!(m.is_empty() && !idr, "{i}: {m:?} {idr}");
        }
        assert_eq!(a.pop(300_000).unwrap().data, k.data);
    }

    #[test]
    fn 답이_올_시간이_지나기_전에는_다시_요청하지_않는다() {
        let mut a = Assembler { rtt_us: 40_000, ..Default::default() };
        a.push(&packets(&enc(10, true, 0), 1)[0], 0);
        a.pop(0).unwrap();
        a.push(&packets(&enc(10, false, 0), 3)[0], 10_000);
        assert_eq!(a.missing(10_000).0.len(), 1);
        assert!(a.missing(45_000).0.is_empty());
        assert_eq!(a.missing(70_000).0.len(), 1);
    }

    #[test]
    fn 회선이_잠깐_멈춰도_버리지_않고_이어_받는다() {
        let mut a = Assembler { rtt_us: 10_000, ..Default::default() };
        a.push(&packets(&enc(10, true, 0), 1)[0], 0);
        a.pop(0).unwrap();
        let d = enc(CHUNK * 4, false, 1);
        let ps = packets(&d, 2);
        a.push(&ps[0], 10_000);
        a.missing(10_000);
        for t in [60_000, 120_000, 180_000, 240_000] { assert!(!a.missing(t).1, "{t}") } // 230ms 동안 아무것도 안 옴
        a.push(&ps[1], 241_000);
        assert!(!a.missing(241_000).1);
        for p in &ps[2..] { a.push(p, 241_500) }
        assert_eq!(a.pop(241_500).unwrap().data, d.data);
        assert_eq!(a.lost, 0);
    }

    #[test]
    fn 이상한_패킷은_무시한다() {
        let mut a = Assembler::default();
        a.push(&[VIDEO; 5], 0);
        a.push(&[0xff; 60], 0);
        let mut p = packets(&enc(CHUNK * 2, true, 0), 1).remove(0);
        p.truncate(100);
        a.push(&p, 0);
        assert!(a.pop(0).is_none() && a.parts.is_empty());
    }

    #[test]
    fn 핀_증명() {
        let p = proof("123456", &[1; 16], &[2; 16], &[3; 8]);
        assert!(check_proof("123456", &[1; 16], &[2; 16], &[3; 8], &p));
        assert!(!check_proof("123457", &[1; 16], &[2; 16], &[3; 8], &p));
        assert!(!check_proof("123456", &[9; 16], &[2; 16], &[3; 8], &p));
    }

    #[test]
    fn nal_나누기() {
        let s = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 0, 0, 3, 1];
        assert_eq!(nals(&s), vec![&[0x67u8, 1, 2][..], &[0x68, 3], &[0x65, 9, 0, 0, 3, 1]]);
    }
}
