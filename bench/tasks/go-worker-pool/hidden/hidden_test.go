package pool

import (
	"context"
	"errors"
	"sync/atomic"
	"testing"
	"time"
)

func sleepy(i int, d time.Duration, started *int32) Job {
	return func(ctx context.Context) (int, error) {
		if started != nil {
			atomic.AddInt32(started, 1)
		}
		select {
		case <-time.After(d):
			return i, nil
		case <-ctx.Done():
			return 0, ctx.Err()
		}
	}
}

func TestManyWorkersKeepOrder(t *testing.T) {
	var jobs []Job
	for i := 0; i < 40; i++ {
		jobs = append(jobs, sleepy(i, time.Duration((i*7)%5)*time.Millisecond, nil))
	}
	got, err := Run(context.Background(), jobs, 8)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 40 {
		t.Fatalf("got %d results", len(got))
	}
	for i, v := range got {
		if v != i {
			t.Fatalf("result %d is %d: %v", i, v, got)
		}
	}
}

func TestRunsInParallel(t *testing.T) {
	var jobs []Job
	for i := 0; i < 8; i++ {
		jobs = append(jobs, sleepy(i, 100*time.Millisecond, nil))
	}
	start := time.Now()
	if _, err := Run(context.Background(), jobs, 8); err != nil {
		t.Fatal(err)
	}
	if d := time.Since(start); d > 400*time.Millisecond {
		t.Fatalf("8 jobs of 100ms on 8 workers took %v", d)
	}
}

func TestStopsOnFirstError(t *testing.T) {
	boom := errors.New("boom")
	var started int32
	var jobs []Job
	for i := 0; i < 100; i++ {
		if i == 3 {
			jobs = append(jobs, func(context.Context) (int, error) { atomic.AddInt32(&started, 1); return 0, boom })
			continue
		}
		jobs = append(jobs, sleepy(i, 50*time.Millisecond, &started))
	}
	start := time.Now()
	got, err := Run(context.Background(), jobs, 2)
	if !errors.Is(err, boom) {
		t.Fatalf("err = %v, want boom", err)
	}
	if got != nil {
		t.Fatalf("results on error should be nil, got %v", got)
	}
	if d := time.Since(start); d > 500*time.Millisecond {
		t.Fatalf("took %v: kept running jobs after the error", d)
	}
	if n := atomic.LoadInt32(&started); n > 10 {
		t.Fatalf("%d jobs started after an early error", n)
	}
}

func TestCancelReturnsPromptly(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	time.AfterFunc(60*time.Millisecond, cancel)
	var jobs []Job
	for i := 0; i < 50; i++ {
		jobs = append(jobs, sleepy(i, time.Second, nil))
	}
	start := time.Now()
	_, err := Run(ctx, jobs, 4)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("err = %v, want context.Canceled", err)
	}
	if d := time.Since(start); d > 400*time.Millisecond {
		t.Fatalf("took %v after cancel", d)
	}
}

func TestZeroWorkersMeansOne(t *testing.T) {
	got, err := Run(context.Background(), []Job{sleepy(7, 0, nil)}, 0)
	if err != nil || len(got) != 1 || got[0] != 7 {
		t.Fatalf("got %v, %v", got, err)
	}
}

func TestNoJobs(t *testing.T) {
	got, err := Run(context.Background(), nil, 3)
	if err != nil || len(got) != 0 {
		t.Fatalf("got %v, %v", got, err)
	}
}
