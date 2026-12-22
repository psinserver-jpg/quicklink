// 앱 아이콘을 코드로 그린다. build.rs와 묶음 도구가 함께 쓴다.

/// n×n RGBA
#[allow(dead_code)]
pub fn rgba(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n * n * 4);
    // 모서리가 둥근 사각형까지의 거리
    let rect = |x: f32, y: f32, cx: f32, cy: f32, w: f32, h: f32, r: f32| {
        let (dx, dy) = ((x - cx).abs() - w + r, (y - cy).abs() - h + r);
        dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
    };
    let px = 1.0 / n as f32;
    let cover = |d: f32| (0.5 - d / px).clamp(0.0, 1.0);
    for j in 0..n {
        for i in 0..n {
            let (x, y) = ((i as f32 + 0.5) * px, (j as f32 + 0.5) * px);
            let mut c = [28.0 + 30.0 * (1.0 - y), 92.0 + 60.0 * (1.0 - y), 230.0];
            // 모니터 두 대: 뒤쪽은 옅게, 앞쪽은 하얗게
            let back = cover(rect(x, y, 0.42, 0.40, 0.23, 0.16, 0.035).abs() - 0.02) * 0.55;
            let front = cover(rect(x, y, 0.58, 0.58, 0.23, 0.16, 0.035));
            for v in c.iter_mut() { *v += (255.0 - *v) * back.max(front) }
            // 앞쪽 화면 안의 재생 삼각형
            let (u, v) = (x - 0.545, y - 0.58);
            let d = (-u).max(u * 0.5 + v.abs() * 0.866 - 0.05);
            let t = cover(d);
            for (k, v) in c.iter_mut().enumerate() { *v += ([40.0, 110.0, 235.0][k] - *v) * t }
            let a = cover(rect(x, y, 0.5, 0.5, 0.41, 0.41, 0.19));
            out.extend([c[0] as u8, c[1] as u8, c[2] as u8, (a * 255.0) as u8]);
        }
    }
    out
}

/// 압축하지 않은 PNG
#[allow(dead_code)]
pub fn png(n: usize) -> Vec<u8> {
    let px = rgba(n);
    let raw: Vec<u8> = px.chunks(n * 4).flat_map(|r| std::iter::once(0).chain(r.iter().copied())).collect();
    let mut z = vec![0x78, 0x01];
    let mut it = raw.chunks(65535).peekable();
    while let Some(c) = it.next() {
        z.push(it.peek().is_none() as u8);
        z.extend((c.len() as u16).to_le_bytes());
        z.extend((!(c.len() as u16)).to_le_bytes());
        z.extend(c);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for x in &raw { a = (a + *x as u32) % 65521; b = (b + a) % 65521 }
    z.extend((b << 16 | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |k: &[u8], d: &[u8]| {
        let body = [k, d].concat();
        let mut crc = !0u32;
        for x in &body { crc ^= *x as u32; for _ in 0..8 { crc = crc >> 1 ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 } } }
        out.extend((d.len() as u32).to_be_bytes());
        out.extend(&body);
        out.extend((!crc).to_be_bytes());
    };
    let s = (n as u32).to_be_bytes();
    chunk(b"IHDR", &[&s[..], &s[..], &[8, 6, 0, 0, 0]].concat());
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}
