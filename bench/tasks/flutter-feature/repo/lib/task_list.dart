/// A single task with a title and completion state.
class Task {
  final String title;
  bool done;

  Task(this.title, {this.done = false});
}

/// A simple in-memory task list.
class TaskList {
  final List<Task> _tasks = [];

  /// Adds a new task with the given title.
  void add(String title) => _tasks.add(Task(title));

  /// Removes the task with the given title.
  /// Returns true if removed, false if not found.
  bool remove(String title) {
    final idx = _tasks.indexWhere((t) => t.title == title);
    if (idx == -1) return false;
    _tasks.removeAt(idx);
    return true;
  }

  /// Marks the task with the given title as done.
  void complete(String title) {
    for (final t in _tasks) {
      if (t.title == title) {
        t.done = true;
        return;
      }
    }
  }

  /// Returns all tasks that are not yet done.
  List<Task> get pending => _tasks.where((t) => !t.done).toList();

  /// Returns all tasks that are done.
  List<Task> get completed => _tasks.where((t) => t.done).toList();

  /// Returns the total number of tasks.
  int get length => _tasks.length;
}
