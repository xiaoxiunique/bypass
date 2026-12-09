// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "Scores",
    targets: [
        .target(name: "Scores"),
        .testTarget(name: "ScoresTests", dependencies: ["Scores"]),
    ]
)
