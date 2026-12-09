// Package pool runs jobs on a fixed number of goroutines.
package pool

import (
	"context"
	"sync"
)

// Job is one unit of work. It should return early when ctx is done.
type Job func(ctx context.Context) (int, error)

// Run runs jobs on `workers` goroutines and returns their results in the
// order of jobs.
func Run(ctx context.Context, jobs []Job, workers int) ([]int, error) {
	var results []int
	var firstErr error
	ch := make(chan Job)
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for j := range ch {
				v, err := j(ctx)
				if err != nil && firstErr == nil {
					firstErr = err
				}
				results = append(results, v)
			}
		}()
	}
	for _, j := range jobs {
		ch <- j
	}
	close(ch)
	wg.Wait()
	return results, firstErr
}
