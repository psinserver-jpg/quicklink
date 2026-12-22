//! 화면 권한 없이 전체 경로를 점검하는 움직이는 테스트 화면(NV12, BT.709 제한 범위)
pub const W: usize = 1280;
pub const H: usize = 720;
/// 왼쪽 위부터 빨강, 초록, 파랑, 회색 사분면의 (Y, U, V)
pub const COLORS: [(u8, u8, u8); 4] = [(63, 102, 240), (173, 42, 26), (32, 240, 118), (126, 128, 128)];
const CELL: usize = 32;

pub fn draw(n: u32, out: &mut Vec<u8>) {
    out.resize(W * H * 3 / 2, 0);
    let (y, uv) = out.split_at_mut(W * H);
    let bar = (n as usize * 8) % W;
    let mut seed = n.wrapping_mul(0x9e37_79b9) | 1;
    for r in 0..H {
        for c in 0..W {
            y[r * W + c] = if r < CELL && c < CELL * 32 { if n >> (c / CELL) & 1 == 1 { 235 } else { 16 } }
                else if r >= H / 2 - 20 && r < H / 2 + 20 && c >= bar && c < bar + 40 { 235 }
                // 게임 화면처럼 용량이 크도록 매 프레임 바뀌는 잡음 띠를 넣는다
                else if (H * 11 / 20..H * 13 / 20).contains(&r) { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; 90 + (seed & 63) as u8 }
                else { COLORS[(r >= H / 2) as usize * 2 + (c >= W / 2) as usize].0 };
        }
    }
    for r in 0..H / 2 {
        for c in 0..W / 2 {
            let q = COLORS[(r >= H / 4) as usize * 2 + (c >= W / 4) as usize];
            let gray = (r * 2 < CELL && c * 2 < CELL * 32) || (r * 2 >= H / 2 - 20 && r * 2 < H / 2 + 20 && c * 2 >= bar && c * 2 < bar + 40);
            (uv[r * W + c * 2], uv[r * W + c * 2 + 1]) = if gray { (128, 128) } else { (q.1, q.2) };
        }
    }
}

/// 해독한 NV12가 패턴과 맞는지 확인하고 프레임 번호를 돌려준다.
pub fn check(y: &[u8], ys: usize, uv: &[u8], uvs: usize) -> Result<u32, String> {
    let mut n = 0;
    for i in 0..32 { if y[CELL / 2 * ys + i * CELL + CELL / 2] > 125 { n |= 1 << i } }
    for (i, want) in COLORS.iter().enumerate() {
        let (r, c) = (if i < 2 { H / 4 } else { H * 3 / 4 }, if i % 2 == 0 { W / 4 } else { W * 3 / 4 });
        let (r, c) = (r & !1, c & !1);
        let got = (y[r * ys + c], uv[r / 2 * uvs + c], uv[r / 2 * uvs + c + 1]);
        let far = |a: u8, b: u8| a.abs_diff(b) > 12;
        if far(got.0, want.0) || far(got.1, want.1) || far(got.2, want.2) {
            return Err(format!("사분면 {i}의 색이 다릅니다: {got:?}, 기대 {want:?}"));
        }
    }
    Ok(n)
}

#[test]
fn 그린_대로_읽힌다() {
    let mut b = vec![];
    for n in [0, 1, 77, 0x8000_0001] {
        draw(n, &mut b);
        assert_eq!(check(&b[..W * H], W, &b[W * H..], W), Ok(n));
    }
}
