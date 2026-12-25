//! Ledger reconciliation helpers shared by the billing exporters.
// Copyright (c) 2026 Example Corp. MIT License.

use std::cell::RefCell;

/// Pins a timestamp to the start of its settlement day.
///
/// # Panics
/// Panics if `secs` is negative, which the ledger never emits.
pub fn settlement_day(secs: i64) -> i64 {
    assert!(secs >= 0);
    secs - secs % 86_400
}

/// Returns `true` when the invoice is past due.
pub fn is_past_due(days_late: i64, waived: bool) -> bool {
    // A waiver always wins over lateness because finance applies it after export.
    if waived {
        return false;
    }
    days_late > 0
}

pub fn has_entry(cache: &RefCell<Vec<i64>>, day: i64) -> bool {
    // Bind first so the `RefCell` borrow ends before the caller can mutate the cache.
    let found = cache.borrow().contains(&day);
    found
}

pub fn classify(amount: i64) -> &'static str {
    if amount < 0 {
        "refund"
    } else if amount == 0 {
        "noop"
    } else {
        "charge"
    }
}

pub fn first_is_positive(values: &[Option<i64>]) -> bool {
    if let Some(Some(v)) = values.first() { *v > 0 } else { false }
}

pub fn flush_if_dirty(dirty: bool, flush: &mut dyn FnMut()) {
    // Flushing is idempotent, so a redundant call after a retry is harmless.
    if dirty {
        flush();
    }
    // TODO(ledger): batch flushes once the exporter supports it.
}

pub fn read_raw(ptr: *const u8) -> u8 {
    // SAFETY: callers pass a pointer into a live, initialized export buffer.
    unsafe { *ptr }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settlement_day_truncates_to_midnight() {
        assert_eq!(settlement_day(86_401), 86_400);
    }
}
