package stats

import (
	"math"
	"testing"
)

func TestMean(t *testing.T) {
	got, err := Mean([]float64{1, 2, 3, 4, 5})
	if err != nil {
		t.Fatal(err)
	}
	if math.Abs(got-3.0) > 1e-9 {
		t.Fatalf("got %v, want 3.0", got)
	}
	_, err = Mean(nil)
	if err == nil {
		t.Fatal("expected error for empty slice")
	}
}

func TestMedianOdd(t *testing.T) {
	got, _ := Median([]float64{3, 1, 2})
	if math.Abs(got-2.0) > 1e-9 {
		t.Fatalf("got %v, want 2.0", got)
	}
}

func TestMedianEven(t *testing.T) {
	got, _ := Median([]float64{1, 4, 2, 3})
	if math.Abs(got-2.5) > 1e-9 {
		t.Fatalf("got %v, want 2.5", got)
	}
}
