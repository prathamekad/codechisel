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
