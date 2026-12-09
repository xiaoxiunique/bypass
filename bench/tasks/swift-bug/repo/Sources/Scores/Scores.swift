/// Returns the letter grade for a numeric score (0-100).
/// A: 90-100, B: 80-89, C: 70-79, D: 60-69, F: below 60
public func letterGrade(_ score: Int) -> String {
    switch score {
    case 90...100: return "A"
    case 80...89:  return "B"
    case 70...79:  return "C"
    case 60...69:  return "D"
    default:       return "F"
    }
}

/// Returns the average of the scores, rounded to two decimal places.
/// Returns nil for an empty array.
public func average(_ scores: [Int]) -> Double? {
    guard !scores.isEmpty else { return nil }
    // BUG: integer division truncates before converting to Double
    let sum = scores.reduce(0, +)
    return Double(sum / scores.count)
}

/// Returns the scores that are strictly above the average.
public func aboveAverage(_ scores: [Int]) -> [Int] {
    guard let avg = average(scores) else { return [] }
    return scores.filter { Double($0) > avg }
}
