//! Mac용 QuickLink.app을 만든다: cargo run --release --bin bundle -- <실행 파일>...
//! 실행 파일을 여러 개 주면 Apple Silicon과 Intel 겸용으로 합친다.
#[path = "../icon.rs"]
mod icon;

fn run(c: &str, a: &[&str]) {
    let ok = std::process::Command::new(c).args(a).status().is_ok_and(|s| s.success());
    if !ok { eprintln!("{c} 실행에 실패했습니다"); std::process::exit(1) }
}

fn main() -> std::io::Result<()> {
    let bins: Vec<String> = std::env::args().skip(1).collect();
    if bins.is_empty() { eprintln!("사용법: bundle <실행 파일>..."); std::process::exit(1) }
    let app = "dist/QuickLink.app";
    let _ = std::fs::remove_dir_all(app);
    std::fs::create_dir_all(format!("{app}/Contents/MacOS"))?;
    std::fs::create_dir_all(format!("{app}/Contents/Resources"))?;
    let exe = format!("{app}/Contents/MacOS/QuickLink");
    let mut a = vec!["-create", "-output", &exe];
    a.extend(bins.iter().map(String::as_str));
    run("lipo", &a);

    let mut body = vec![];
    for (kind, n) in [(b"ic11", 32), (b"ic07", 128), (b"ic08", 256), (b"ic09", 512)] {
        let p = icon::png(n);
        body.extend(kind);
        body.extend((p.len() as u32 + 8).to_be_bytes());
        body.extend(p);
    }
    let mut icns = b"icns".to_vec();
    icns.extend((body.len() as u32 + 8).to_be_bytes());
    icns.extend(body);
    std::fs::write(format!("{app}/Contents/Resources/icon.icns"), icns)?;

    let v = env!("CARGO_PKG_VERSION");
    std::fs::write(format!("{app}/Contents/Info.plist"), format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.github.psinserver-jpg.quicklink</string>
<key>CFBundleName</key><string>QuickLink</string>
<key>CFBundleExecutable</key><string>QuickLink</string>
<key>CFBundleIconFile</key><string>icon</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{v}</string>
<key>CFBundleVersion</key><string>{v}</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>같은 네트워크의 컴퓨터를 찾고 화면, 소리, 입력을 주고받습니다.</string>
</dict></plist>
"#))?;
    run("codesign", &["--force", "--sign", "-", app]);
    println!("완료: {app}");
    Ok(())
}
