// Copyright 2026 Example Corp. All rights reserved.
// SPDX-License-Identifier: MIT

//go:build linux || darwin

// Package billing settles invoices against the partner ledger.
package billing

import (
	"errors"
	"time"
)

//go:generate stringer -type=Status

// Status is the settlement state reported to the partner API.
type Status int

const (
	// Pending invoices have not been exported yet.
	Pending Status = iota
	// Settled invoices were acknowledged by the ledger.
	Settled
)

// Flag marks an invoice for manual review.
type Flag bool

// ErrClosedPeriod is returned when an invoice falls in a locked accounting period.
var ErrClosedPeriod = errors.New("billing: accounting period is closed")

// Normalize pins a timestamp to UTC midnight because the ledger truncates
// fractional days on import.
func Normalize(t time.Time) time.Time {
	y, m, d := t.UTC().Date()
	return time.Date(y, m, d, 0, 0, 0, 0, time.UTC)
}

// NeedsReview converts the review flag into a plain bool for the JSON encoder.
func NeedsReview(flagged Flag) bool {
	// Flag is a named bool type, so `return flagged` would not compile.
	if flagged {
		return true
	} else {
		return false
	}
}

func isLargeAdjustment(amount int) bool {
	if amount < 0 {
		return false
	} else if amount > 1000 {
		return true
	} else {
		return false
	}
}

func withinPeriod(due time.Time, closes map[int]time.Time) bool {
	if end, ok := closes[due.Year()]; ok {
		return due.Before(end)
	}
	//nolint:gosimple // Explicit fallthrough documents the open-period default.
	return true
}

// Settle marks the invoice settled unless its accounting period is already closed.
func Settle(due time.Time, closes map[int]time.Time, adjustment int) (Status, error) {
	if !withinPeriod(due, closes) || isLargeAdjustment(adjustment) {
		return Pending, ErrClosedPeriod
	}
	// TODO(ledger): report partial settlements once the partner API supports them.
	return Settled, nil
}
