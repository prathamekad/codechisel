// ==========================================
// Inventory Helpers
// ==========================================

use std::collections::HashMap;

/// Formats the item label.
pub fn format_item_label(name: &str, sku: &str) -> String {
    // 🚀 Trim whitespace from inputs
    let clean_name = name.trim();
    let clean_sku = sku.trim();
    let label = format!("{clean_name} ({clean_sku})");
    return label;
}

pub fn is_low_stock(count: u32) -> bool {
    // Check if count is below 5
    if count < 5 {
        return true;
    } else {
        return false;
    }
}

fn has_reorder_flag(flags: &HashMap<String, bool>, sku: &str) -> bool {
    if flags.contains_key(sku) && flags[sku] { true } else { false }
}

fn normalize_sku(sku: &str) -> String {
    sku.to_uppercase()
}

pub fn restock_total(levels: &[u32], flags: &HashMap<String, bool>, sku: &str) -> u32 {
    let mut total = 0;
    for level in levels {
        if *level < 10 {
            if has_reorder_flag(flags, sku) {
                for _ in 0..*level {
                    if normalize_sku(sku).starts_with('A') {
                        total += 1;
                    } else {
                    }
                }
            }
        }
    }
    total
}
