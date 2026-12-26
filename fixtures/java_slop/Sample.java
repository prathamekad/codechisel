import java.util.List;
import java.util.Map;

// ==========================================
// Inventory helpers
// ==========================================

public class Sample {
    /**
     * Is low stock.
     *
     * @param count the count
     * @return the is low stock result
     */
    public static boolean isLowStock(int count) {
        // 🚀 Fast path for empty shelves
        if (count < 5) {
            return true;
        } else {
            return false;
        }
    }

    public static String formatItemLabel(String name, String sku) {
        // Initialize the label
        String label = name.trim() + " (" + sku.trim() + ")";
        return label;
    }

    public static int restockTotal(List<Integer> counts, Map<String, Boolean> flags, String sku) {
        int total = 0;
        // Loop through the counts
        for (int count : counts) {
            if (flags.containsKey(sku)) {
                if (flags.get(sku)) {
                    if (count > 3) {
                        if (count % 2 == 0) {
                            total += count;
                        }
                    }
                }
            } else {
            }
        }
        return total;
    }

    public static int parseQuantity(String raw) {
        try {
            return Integer.parseInt(raw.trim());
        } catch (NumberFormatException e) {
            throw e;
        }
    }

    static boolean isActive(int status) {
        if (status == 1) return true;
        return false;
    }
}
