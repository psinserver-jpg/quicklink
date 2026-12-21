// swift-tools-version:5.10
import PackageDescription

let package = Package(
    name: "QuickLinkHost",
    platforms: [.macOS(.v14)],
    targets: [
        .executableTarget(
            name: "QuickLinkHost",
            path: "Sources/QuickLinkHost",
            swiftSettings: [.unsafeFlags(["-Ounchecked"])],
            linkerSettings: [
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("ApplicationServices"),
                .linkedFramework("IOKit"),
            ]
        )
    ]
)
