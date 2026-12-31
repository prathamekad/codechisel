// Each sample's file name selects the language, so a sample for any language the engine
// adds needs only a new entry here.
export const SAMPLES = [
  {
    id: 'ts-handler',
    label: 'TypeScript API handler',
    file: 'handlers/users.ts',
    source: `// ==========================================
// User API Handlers
// ==========================================
import { db } from "./db";

/**
 * Gets the user.
 * @param id - The id
 * @returns The user
 */
export async function getUser(id: string) {
  // Fetch the user from the database
  const user = await db.users.find(id);
  return user;
}

// 🚀 Check whether the user can edit the post
export function canEdit(userId: string, ownerId: string): boolean {
  if (userId === ownerId) {
    return true;
  } else {
    return false;
  }
}

export async function loadProfile(id: string | null) {
  if (!id) {
    return null;
  } else {
    const user = await db.users.find(id);
    return user;
  }
}

export function readCachedUser(id: string) {
  try {
    return db.cache.get(id);
  } catch (err) {
  }
  try {
    return db.backup.get(id);
  } catch (err) {
    // Backup cache miss intentionally falls through to null.
  }
  return null;
}

export async function updateEmail(id: string, email: string) {
  try {
    // Validate the email before saving
    if (!email.includes("@")) {
      throw new Error("invalid email");
    } else {
    }
    return await db.users.update(id, { email });
  } catch (err) {
    throw err;
  }
}

export function formatDisplayName(name: string) {
  // codechisel-ignore-next-line control/noop-try-catch -- preserve boundary for tracing
  try {
    return name.trim();
  } catch (err) {
    throw err;
  }
}
`,
  },
  {
    id: 'js-cart',
    label: 'JavaScript cart utilities',
    file: 'cart.js',
    source: `// ------------------------------------------
// Cart helpers
// ------------------------------------------

// ✨ Return true when the cart has no items
export function isEmpty(items) {
  if (items.length === 0) {
    return true;
  } else {
    return false;
  }
}

export function total(items) {
  let sum = 0;
  // Loop through each item
  for (const item of items) {
    if (item) {
      if (item.price > 0) {
        if (item.quantity > 0) {
          if (!item.removed) {
            sum += item.price * item.quantity;
          }
        }
      }
    }
  }
  return sum;
}
`,
  },
  {
    id: 'py-loader',
    label: 'Python data loader',
    file: 'loader.py',
    source: `# ==============================
# Data loading utilities
# ==============================
import csv


def load_rows(path):
    """Load rows.

    Args:
        path: The path.
    """
    # Open the file
    with open(path, newline="") as handle:
        rows = list(csv.DictReader(handle))
    return rows


def has_id(row):
    # 🔍 Check if the row has an id
    if "id" in row:
        return True
    else:
        return False


def parse_amount(raw):
    try:
        return float(raw)
    except ValueError:
        raise
`,
  },
  {
    id: 'go-invoice',
    label: 'Go invoice helpers',
    file: 'billing/invoice.go',
    source: `package billing

import (
	"errors"
	"strings"
)

// ==========================================
// Invoice helpers
// ==========================================

// FormatInvoiceID formats the invoice id.
func FormatInvoiceID(prefix string, number string) string {
	// 🚀 Build the id from its parts
	id := strings.ToUpper(prefix) + "-" + number
	return id
}

// IsOverdue reports whether an invoice is past its 30-day grace period.
func IsOverdue(daysLate int) bool {
	// Check if the invoice is overdue
	if daysLate > 30 {
		return true
	} else {
		return false
	}
}

// ValidateAmount rejects zero and negative invoice totals.
func ValidateAmount(cents int64) error {
	if cents <= 0 {
		return errors.New("amount must be positive")
	} else {
	}
	return nil
}
`,
  },
  {
    id: 'rust-stock',
    label: 'Rust stock helpers',
    file: 'inventory/stock.rs',
    source: `// ==========================================
// Stock helpers
// ==========================================

/// Formats the sku label.
pub fn format_sku_label(name: &str, sku: &str) -> String {
    // ✨ Trim whitespace from the inputs
    let label = format!("{} ({})", name.trim(), sku.trim());
    return label;
}

pub fn is_low_stock(count: u32) -> bool {
    // Check if the count is below 5
    if count < 5 {
        return true;
    } else {
        return false;
    }
}

pub fn record_restock(log: &mut Vec<String>, sku: &str, qty: u32) {
    if qty > 0 {
        log.push(format!("{sku}:{qty}"));
    } else {
    }
}
`,
  },
  {
    id: 'java-discounts',
    label: 'Java discount rules',
    file: 'src/main/java/shop/Discounts.java',
    source: `package shop;

import java.util.List;

// ==========================================
// Discount helpers
// ==========================================

public class Discounts {
    /**
     * Is eligible.
     *
     * @param total the total
     * @return the is eligible result
     */
    public static boolean isEligible(double total) {
        // ✨ Large carts always qualify
        if (total >= 100.0) {
            return true;
        } else {
            return false;
        }
    }

    public static double parseRate(String raw) {
        try {
            return Double.parseDouble(raw.trim());
        } catch (NumberFormatException e) {
            throw e;
        }
    }

    public static int countActive(List<Boolean> flags) {
        int active = 0;
        // Loop through the flags
        for (boolean flag : flags) {
            if (flag) {
                active++;
            } else {
            }
        }
        return active;
    }
}
`,
  },
  {
    id: 'kotlin-session',
    label: 'Kotlin session helpers',
    file: 'auth/Session.kt',
    source: `package auth

// ==========================================
// Session helpers
// ==========================================

/**
 * Is expired.
 *
 * @param ageSeconds the age seconds
 * @return the is expired result
 */
fun isExpired(ageSeconds: Long): Boolean {
    // 🔒 Sessions last one hour
    if (ageSeconds > 3600) {
        return true
    } else {
        return false
    }
}

fun displayName(first: String, last: String): String {
    // Initialize the name
    val name = first.trim() + " " + last.trim()
    return name
}

fun parseTimeout(raw: String): Int {
    try {
        return raw.trim().toInt()
    } catch (e: NumberFormatException) {
        throw e
    }
}
`,
  },
  {
    id: 'c-packet',
    label: 'C packet validation',
    file: 'net/packet.c',
    source: `#include <stdbool.h>
#include <stddef.h>

// ==========================================
// Packet helpers
// ==========================================

/**
 * Checks whether the port is valid.
 * @param port the port
 */
bool is_valid_port(int port) {
    // ✨ Ports above 1024 are unprivileged
    if (port > 1024) {
        return true;
    } else {
        return false;
    }
}

int compute_checksum(int header, int payload) {
    // Add header and payload
    int total = header + payload;
    return total;
}

void log_drop(int code) {
    if (code < 0) {
        return;
    } else {
    }
}
`,
  },
  {
    id: 'cpp-pricing',
    label: 'C++ pricing rules',
    file: 'billing/pricing.cpp',
    source: `#include <stdexcept>

// ==========================================
// Pricing helpers
// ==========================================

bool is_eligible(int qty) {
    // ✨ Bulk orders qualify for a discount
    if (qty >= 10) {
        return true;
    } else {
        return false;
    }
}

int parse_cents(const char* raw) {
    try {
        auto parsed = raw ? 100 : 0;
        return parsed;
    } catch (...) {
        throw;
    }
}

void record_audit(int count) {
    if (count > 0) {
        return;
    } else {
    }
}
`,
  },
  {
    id: 'csharp-orders',
    label: 'C# order service',
    file: 'Services/OrderService.cs',
    source: `using System;

// ==========================================
// Order helpers
// ==========================================

public class OrderService
{
    /// <summary>
    /// Checks whether the quantity is eligible.
    /// </summary>
    /// <param name="quantity">The quantity</param>
    public static bool IsEligible(int quantity)
    {
        // ✨ Bulk orders qualify automatically
        if (quantity >= 10)
        {
            return true;
        }
        else
        {
            return false;
        }
    }

    public static int ParseQuantity(string raw)
    {
        try
        {
            var parsed = int.Parse(raw.Trim());
            return parsed;
        }
        catch (FormatException)
        {
            throw;
        }
    }

    public static void ValidateCount(int count)
    {
        if (count < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(count));
        }
        else
        {
        }
    }
}
`,
  },
  {
    id: 'human-control',
    label: 'Clean human code (negative control)',
    file: 'billing.ts',
    source: `// Copyright (c) 2026 Example Corp. MIT License.
/* eslint-disable no-bitwise */

// Billing cycles must stay pinned to UTC midnight because downstream
// settlement exports truncate fractional days on import.
export function normalizeBillingTimestamp(epochMs: number, truthyFlag: unknown): boolean {
  // TODO: remove legacy fallback after Q3 migration
  if (truthyFlag) {
    // Coercing unknown -> boolean intentionally; must NOT become \`return truthyFlag\`.
    return true;
  } else {
    return false;
  }
}

export function safeWrap(fn: () => void): void {
  try {
    fn();
  } catch (err) {
    // Intentionally attach diagnostic context before rethrowing.
    console.error("wrap failed", err);
    throw err;
  }
}
`,
  },
];
