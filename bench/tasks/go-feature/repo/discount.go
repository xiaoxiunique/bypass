package cart

// ApplyDiscount returns the total after subtracting a percentage discount
// (e.g. pct=10 removes 10%).
func ApplyDiscount(total float64, pct float64) float64 {
	return total * (1 - pct/100)
}
