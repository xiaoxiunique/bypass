package stats

import "errors"

// Mean returns the arithmetic mean of the slice.
func Mean(nums []float64) (float64, error) {
	if len(nums) == 0 {
		return 0, errors.New("empty slice")
	}
	var sum float64
	for _, v := range nums {
		sum += v
	}
	return sum / len(nums), nil
}

// Median returns the median of the slice (sorted copy).
func Median(nums []float64) (float64, error) {
	if len(nums) == 0 {
		return 0, errors.New("empty slice")
	}
	cp := make([]float64, len(nums))
	copy(cp, nums)
	sortFloats(cp)
	mid := len(cp) / 2
	if len(cp)%2 == 0 {
		return (cp[mid-1] + cp[mid]) / 2, nil
	}
	return cp[mid], nil
}

func sortFloats(s []float64) {
	for i := 0; i < len(s); i++ {
		for j := i + 1; j < len(s); j++ {
			if s[j] < s[i] {
				s[i], s[j] = s[j], s[i]
			}
		}
	}
}
