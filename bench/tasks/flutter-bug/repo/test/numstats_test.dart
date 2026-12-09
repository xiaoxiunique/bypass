import 'package:flutter_test/flutter_test.dart';
import 'package:numstats/numstats.dart';

void main() {
  test('average exact', () {
    // 80 + 90 + 70 = 240 / 3 = 80.0
    expect(average([80, 90, 70]), closeTo(80.0, 1e-9));
  });

  test('average fractional', () {
    // 1 + 2 + 3 + 4 = 10 / 4 = 2.5
    expect(average([1, 2, 3, 4]), closeTo(2.5, 1e-9));
  });

  test('average empty throws', () {
    expect(() => average([]), throwsArgumentError);
  });

  test('aboveAverage basic', () {
    // avg([70, 80, 90]) = 80.0; above: [90]
    expect(aboveAverage([70, 80, 90]), [90]);
  });

  test('aboveAverage fractional', () {
    // avg([1,2,3,4]) = 2.5; above: [3,4]
    expect(aboveAverage([1, 2, 3, 4]), [3, 4]);
  });

  test('minimum', () {
    expect(minimum([3, 1, 4, 1, 5]), 1);
    expect(minimum([]), isNull);
  });

  test('maximum', () {
    expect(maximum([3, 1, 4, 1, 5]), 5);
    expect(maximum([]), isNull);
  });
}
