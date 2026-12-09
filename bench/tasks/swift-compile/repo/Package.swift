// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "Geometry",
    targets: [
        .target(name: "Geometry"),
        .testTarget(name: "GeometryTests", dependencies: ["Geometry"]),
    ]
)
