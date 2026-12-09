import Testing
@testable import Scores

@Test func gradeA() { #expect(letterGrade(95) == "A") }
@Test func gradeB() { #expect(letterGrade(85) == "B") }
@Test func gradeF() { #expect(letterGrade(50) == "F") }

@Test func averageExact() {
    // 80 + 90 + 70 = 240 / 3 = 80.0 exactly
    #expect(average([80, 90, 70]) == 80.0)
}

@Test func averageFractional() {
    // 1 + 2 + 3 + 4 = 10 / 4 = 2.5
    #expect(average([1, 2, 3, 4]) == 2.5)
}

@Test func averageEmpty() {
    #expect(average([]) == nil)
}

@Test func aboveAverageBasic() {
    // avg([70, 80, 90]) = 80.0; above: [90]
    let result = aboveAverage([70, 80, 90])
    #expect(result == [90])
}

@Test func aboveAverageFractional() {
    // avg([1,2,3,4]) = 2.5; above: [3,4]
    let result = aboveAverage([1, 2, 3, 4])
    #expect(result == [3, 4])
}
