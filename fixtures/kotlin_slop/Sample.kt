// ==========================================
// Inventory helpers
// ==========================================

/**
 * Is low stock.
 *
 * @param count the count
 * @return the is low stock result
 */
fun isLowStock(count: Int): Boolean {
    // 🚀 Fast path for empty shelves
    if (count < 5) {
        return true
    } else {
        return false
    }
}

fun formatItemLabel(name: String, sku: String): String {
    // Initialize the label
    val label = name.trim() + " (" + sku.trim() + ")"
    return label
}

fun restockTotal(counts: List<Int>, flags: Map<String, Boolean>, sku: String): Int {
    var total = 0
    // Loop through the counts
    for (count in counts) {
        if (flags.containsKey(sku)) {
            if (flags[sku] == true) {
                if (count > 3) {
                    if (count % 2 == 0) {
                        total += count
                    }
                }
            }
        } else {
        }
    }
    return total
}

fun parseQuantity(raw: String): Int {
    try {
        return raw.trim().toInt()
    } catch (e: NumberFormatException) {
        throw e
    }
}

internal fun isActive(status: Int): Boolean {
    if (status == 1) return true
    return false
}
