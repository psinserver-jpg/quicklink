//! 회선 상태에 맞춰 화질(비트레이트)을 정한다.
//!
//! 회선보다 많이 보내면 공유기에 패킷이 쌓여 지연이 늘고 결국 버려진다. 왕복 시간이
//! 평소보다 늘거나 손실이 많으면 바로 낮추고, 깨끗하면 설정한 값까지 다시 올린다.
use std::collections::VecDeque;

const MIN: u32 = 1_500;
const START: u32 = 10_000;
pub const WINDOW_US: u64 = 250_000;

pub struct Rate {
    max: u32,
    pub kbps: u32,
    /// 아직 한 번도 막힌 적이 없으면 빠르게 올린다
    probing: bool,
    down_us: u64,
    /// 왕복 시간이 늘어난 채로 이어진 구간 수
    slow: u32,
    /// 구간별 가장 짧은 왕복 시간. 최근 값 중 최소를 쌓인 패킷이 없을 때의 값으로 본다.
    base: VecDeque<u64>,
}

pub struct Window { pub rtt_us: Option<u64>, pub kbps: u32, pub arrived: u64, pub missed: u64, pub gave_up: bool }

impl Rate {
    pub fn new(max: u32) -> Self { Self { max, kbps: START.min(max), probing: true, down_us: 0, slow: 0, base: VecDeque::new() } }

    pub fn update(&mut self, w: Window, now: u64) {
        let mut queue = 0;
        if let Some(r) = w.rtt_us {
            self.base.push_back(r);
            if self.base.len() > 120 { self.base.pop_front(); }
            queue = r - self.base.iter().min().unwrap();
        }
        self.slow = if queue > 20_000 { self.slow + 1 } else { 0 };
        // Wi-Fi가 한 번 멈춘 것과 회선이 계속 밀리는 것을 구분한다
        let congested = self.slow >= 2 || queue > 150_000;
        let total = w.arrived + w.missed;
        let lossy = total > 40 && w.missed * 100 > total * 6;
        if congested || lossy || w.gave_up {
            self.probing = false;
            if now - self.down_us < 500_000 && self.down_us != 0 { return }
            self.down_us = now;
            // 실제로 통과한 양보다 조금 낮춰 쌓인 패킷이 빠지게 한다
            let real = w.kbps.max(self.kbps / 2).min(self.kbps);
            self.kbps = (real / 5 * 4).max(MIN.min(self.max));
        } else if self.slow == 0 && w.kbps > self.kbps / 2 {
            // 화면이 멈춰 보낼 것이 적을 때는 회선의 여유를 알 수 없으므로 그대로 둔다
            if self.probing { self.kbps = (self.kbps / 2 * 3).min(self.max) }
            else if now - self.down_us > 2_000_000 { self.kbps = (self.kbps + self.kbps / 25).min(self.max) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 용량이 `link`인 회선을 흉내 낸다. 넘친 만큼 쌓여 왕복 시간이 는다.
    fn drive(r: &mut Rate, link: u32, secs: u64) -> u64 {
        let (mut queued, mut worst) = (0f64, 0);
        for i in 1..=secs * 4 {
            queued = (queued + (r.kbps as f64 - link as f64) / 4.0).max(0.0); // kbit
            let q = (queued / link as f64 * 1e6) as u64;
            if i > secs * 2 { worst = worst.max(q) }
            r.update(Window { rtt_us: Some(8_000 + q), kbps: r.kbps.min(link), arrived: 500, missed: 0, gave_up: false }, i * WINDOW_US);
        }
        worst
    }

    #[test]
    fn 빠른_회선에서는_설정값까지_금방_올라간다() {
        let mut r = Rate::new(40_000);
        drive(&mut r, 900_000, 2);
        assert_eq!(r.kbps, 40_000);
    }
    #[test]
    fn 느린_회선에서는_용량_근처에_머문다() {
        for link in [5_000, 12_000, 30_000] {
            let mut r = Rate::new(40_000);
            let worst = drive(&mut r, link, 40);
            assert!(r.kbps > link / 2 && r.kbps < link * 5 / 4, "{link}: {}", r.kbps);
            assert!(worst < 150_000, "{link}: 쌓인 지연 {worst}µs");
        }
    }
    #[test]
    fn 가끔_생기는_손실로는_낮추지_않는다() {
        let mut r = Rate::new(20_000);
        for i in 1..40 { let k = r.kbps; r.update(Window { rtt_us: Some(5_000), kbps: k, arrived: 485, missed: 15, gave_up: false }, i * WINDOW_US) }
        assert_eq!(r.kbps, 20_000);
    }
}
