/// Returns the average of [nums] as a double.
/// Throws [ArgumentError] if [nums] is empty.
double average(List<int> nums) {
  if (nums.isEmpty) throw ArgumentError('empty list');
  final sum = nums.fold(0, (a, b) => a + b);
  // BUG: integer division truncates the result
  return (sum ~/ nums.length).toDouble();
}

/// Returns all elements strictly above the average.
List<int> aboveAverage(List<int> nums) {
  if (nums.isEmpty) return [];
  final avg = average(nums);
  return nums.where((n) => n > avg).toList();
}

/// Returns the minimum value, or null for an empty list.
int? minimum(List<int> nums) {
  if (nums.isEmpty) return null;
  return nums.reduce((a, b) => a < b ? a : b);
}

/// Returns the maximum value, or null for an empty list.
int? maximum(List<int> nums) {
  if (nums.isEmpty) return null;
  return nums.reduce((a, b) => a > b ? a : b);
}
