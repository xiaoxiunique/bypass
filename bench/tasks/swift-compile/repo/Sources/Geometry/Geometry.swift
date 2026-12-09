import Foundation

public struct Circle {
    public let radius: Double
    public init(radius: Double) { self.radius = radius }

    public func area() -> Double {
        return Double.pi * radius * radius
    }

    public func perimeter() -> Double {
        return 2 * Double.pi * radius
    }
}

/// Returns a new circle scaled by the given integer factor.
public func scale(_ circle: Circle, by factor: Int) -> Circle {
    return Circle(radius: circle.radius * factor)
}

/// Returns the total area of all circles.
public func totalArea(_ circles: [Circle]) -> Double {
    return circles.reduce(0.0) { $0 + $1.area() }
}
