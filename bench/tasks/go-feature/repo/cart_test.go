package cart

import (
	"math"
	"testing"
)

func TestTotal(t *testing.T) {
	c := &Cart{}
	c.Add(Item{"apple", 1.50, 3})
	c.Add(Item{"banana", 0.75, 2})
	c.Add(Item{"apple", 1.50, 1}) // merges
	if math.Abs(c.Total()-7.50) > 1e-9 {
		t.Fatalf("Total() = %v, want 7.50", c.Total())
	}
}

func TestApplyDiscount(t *testing.T) {
	if math.Abs(ApplyDiscount(100, 20)-80) > 1e-9 {
		t.Fatalf("ApplyDiscount(100,20) = %v, want 80", ApplyDiscount(100, 20))
	}
}

func TestRemove(t *testing.T) {
	c := &Cart{}
	c.Add(Item{"apple", 1.50, 4})
	c.Add(Item{"banana", 0.75, 2})
	if err := c.Remove("apple"); err != nil {
		t.Fatal(err)
	}
	if len(c.Items) != 1 || c.Items[0].Name != "banana" {
		t.Fatalf("after Remove got %v", c.Items)
	}
	if err := c.Remove("cherry"); err == nil {
		t.Fatal("expected error removing absent item")
	}
}
