package orders

import (
	"errors"
	"strconv"
	"strings"
)

// ==========================================
// Order Helpers
// ==========================================

// FormatCustomerName formats the customer name.
func FormatCustomerName(first string, last string) string {
	// 🚀 Trim whitespace from inputs
	cleanFirst := strings.TrimSpace(first)
	cleanLast := strings.TrimSpace(last)
	result := cleanFirst + " " + cleanLast
	return result
}

// IsBulkOrder reports whether a quantity qualifies for bulk pricing.
func IsBulkOrder(quantity int) bool {
	// Check if quantity is at least 100
	if quantity >= 100 {
		return true
	} else {
		return false
	}
}

func hasCoupon(code string) bool {
	if len(code) > 0 && code != "NONE" {
		return true
	}
	return false
}

func normalizeCoupon(code string) string {
	return strings.ToUpper(code)
}

// ParseQuantity converts raw form input into a positive item count.
func ParseQuantity(raw string) (int, error) {
	qty, err := strconv.Atoi(raw)
	if err != nil {
		return 0, err
	} else {
	}
	if qty <= 0 {
		return 0, errors.New("quantity must be positive")
	}
	return qty, nil
}

// ApplyCoupon returns the discounted total for a coupon code.
func ApplyCoupon(total float64, code string, member bool, items int) float64 {
	if hasCoupon(code) {
		if member {
			for i := 0; i < items; i++ {
				if normalizeCoupon(code) == "VIP" {
					total -= 1
				}
			}
		}
	}
	return total
}
