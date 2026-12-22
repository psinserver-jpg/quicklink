//! Windows 실행 파일에 아이콘과 버전 정보를 넣는다.
#[path = "src/icon.rs"]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    #[cfg(windows)]
    {
        let p = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("icon.ico");
        let imgs: Vec<_> = [16usize, 32, 48, 256].iter().map(|n| (*n, icon::png(*n))).collect();
        let mut b = vec![0u8, 0, 1, 0, imgs.len() as u8, 0];
        let mut at = 6 + 16 * imgs.len();
        for (n, d) in &imgs {
            b.extend([*n as u8, *n as u8, 0, 0, 1, 0, 32, 0]); // 256은 0으로 적는다
            b.extend((d.len() as u32).to_le_bytes());
            b.extend((at as u32).to_le_bytes());
            at += d.len();
        }
        for (_, d) in &imgs { b.extend(d) }
        std::fs::write(&p, b).unwrap();
        let mut r = winresource::WindowsResource::new();
        r.set_icon(p.to_str().unwrap());
        r.set("ProductName", "QuickLink").set("FileDescription", "QuickLink");
        r.compile().unwrap();
    }
}
