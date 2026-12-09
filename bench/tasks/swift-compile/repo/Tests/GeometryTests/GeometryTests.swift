import Testing
@testable import Geometry

@Test func circleArea() {
    let c = Circle(radius: 2.0)
    #expect(abs(c.area() - Double.pi * 4.0) < 1e-9)
}

@Test func circlePerimeter() {
    let c = Circle(radius: 1.0)
    #expect(abs(c.perimeter() - 2 * Double.pi) < 1e-9)
}

@Test func circleScale() {
    let c = Circle(radius: 3.0)
    let c2 = scale(c, by: 2)
    #expect(abs(c2.radius - 6.0) < 1e-9)
}

@Test func totalAreaTest() {
    let circles = [Circle(radius: 1.0), Circle(radius: 2.0)]
    let expected = Double.pi * (1.0 + 4.0)
    #expect(abs(totalArea(circles) - expected) < 1e-9)
}
