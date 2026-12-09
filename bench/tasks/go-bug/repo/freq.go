package freq

import "strings"

// WordCount returns how many times each word appears in s (case-insensitive).
func WordCount(s string) map[string]int {
	counts := make(map[string]int)
	for _, w := range strings.Fields(s) {
		counts[strings.ToLower(w)]++
	}
	return counts
}

// TopN returns the n most-frequent words in descending order.
// Ties are broken alphabetically.
func TopN(s string, n int) []string {
	counts := WordCount(s)
	type pair struct {
		word  string
		count int
	}
	var pairs []pair
	for w, c := range counts {
		pairs = append(pairs, pair{w, c})
	}
	// sort: higher count first, alpha second
	for i := 0; i < len(pairs); i++ {
		for j := i + 1; j < len(pairs); j++ {
			if pairs[j].count > pairs[i].count ||
				(pairs[j].count == pairs[i].count && pairs[j].word < pairs[i].word) {
				pairs[i], pairs[j] = pairs[j], pairs[i]
			}
		}
	}
	// BUG: should return first n, but iterates incorrectly
	var out []string
	for i := 0; i <= n && i < len(pairs); i++ {
		out = append(out, pairs[i].word)
	}
	return out
}
