package cart

// Item represents a product in the shopping cart.
type Item struct {
	Name     string
	Price    float64 // price in dollars
	Quantity int
}

// Cart holds a list of items.
type Cart struct {
	Items []Item
}

// Add adds an item to the cart, merging quantity if the name already exists.
func (c *Cart) Add(item Item) {
	for i, it := range c.Items {
		if it.Name == item.Name {
			c.Items[i].Quantity += item.Quantity
			return
		}
	}
	c.Items = append(c.Items, item)
}

// Total returns the sum of Price*Quantity for all items.
func (c *Cart) Total() float64 {
	var sum float64
	for _, it := range c.Items {
		sum += it.Price * float64(it.Quantity)
	}
	return sum
}
