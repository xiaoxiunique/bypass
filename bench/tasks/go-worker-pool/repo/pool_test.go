package pool

import (
	"context"
	"testing"
)

func TestSingleWorkerKeepsOrder(t *testing.T) {
	var jobs []Job
	for i := 0; i < 5; i++ {
		i := i
		jobs = append(jobs, func(context.Context) (int, error) { return i * i, nil })
	}
	got, err := Run(context.Background(), jobs, 1)
	if err != nil {
		t.Fatal(err)
	}
	want := []int{0, 1, 4, 9, 16}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("got %v, want %v", got, want)
		}
	}
}
