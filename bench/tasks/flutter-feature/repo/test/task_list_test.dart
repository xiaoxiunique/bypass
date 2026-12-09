import 'package:flutter_test/flutter_test.dart';
import 'package:tasklist/task_list.dart';

void main() {
  test('add and length', () {
    final list = TaskList();
    list.add('buy milk');
    list.add('write tests');
    expect(list.length, 2);
  });

  test('remove existing', () {
    final list = TaskList();
    list.add('task a');
    list.add('task b');
    expect(list.remove('task a'), isTrue);
    expect(list.length, 1);
    expect(list.pending.first.title, 'task b');
  });

  test('remove missing returns false', () {
    final list = TaskList();
    list.add('task a');
    expect(list.remove('missing'), isFalse);
  });

  test('complete moves to completed', () {
    final list = TaskList();
    list.add('write code');
    list.add('review pr');
    list.complete('write code');
    expect(list.pending.length, 1);
    expect(list.completed.length, 1);
    expect(list.completed.first.title, 'write code');
  });

  test('clear removes all tasks', () {
    final list = TaskList();
    list.add('a');
    list.add('b');
    list.add('c');
    list.clear();
    expect(list.length, 0);
  });

  test('clear resets completed tasks', () {
    final list = TaskList();
    list.add('done task');
    list.complete('done task');
    list.clear();
    expect(list.completed, isEmpty);
    expect(list.pending, isEmpty);
  });
}
