package freq

import (
	"reflect"
	"testing"
)

func TestWordCount(t *testing.T) {
	got := WordCount("the cat sat on the mat the cat")
	want := map[string]int{"the": 3, "cat": 2, "sat": 1, "on": 1, "mat": 1}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v, want %v", got, want)
	}
}

func TestTopN(t *testing.T) {
	s := "the cat sat on the mat the cat"
	got := TopN(s, 2)
	want := []string{"the", "cat"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v, want %v", got, want)
	}
}

func TestTopNTie(t *testing.T) {
	// "apple" and "banana" both appear twice; alpha order: apple < banana
	got := TopN("apple banana apple banana grape", 2)
	want := []string{"apple", "banana"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v, want %v", got, want)
	}
}
