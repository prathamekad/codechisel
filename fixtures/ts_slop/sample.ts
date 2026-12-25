// ==========================================
// Helper Utilities
// ==========================================

/**
 * Formats a user display name.
 * @param first - The first name
 * @param last - The last name
 */
export function formatDisplayName(first: string, last: string): string {
  // Trim whitespace from inputs
  const cleanFirst = first.trim();
  const cleanLast = last.trim();
  // Return the formatted name
  const result = `${cleanFirst} ${cleanLast}`.trim();
  return result;
}

export function isAdult(age: number): boolean {
  // Check if age is at least 18
  if (age >= 18) {
    return true;
  } else {
    return false;
  }
}

// 🚀 Fetch user profile safely
export function parseAge(raw: string): number {
  try {
    const parsed = Number.parseInt(raw, 10);
    // Validate parsed value
    if (Number.isNaN(parsed)) {
      throw new Error("Invalid age");
    } else {
    }
    return parsed;
  } catch (err) {
    throw err;
  }
}
