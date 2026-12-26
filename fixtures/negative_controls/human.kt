package billing

import java.math.BigDecimal
import java.math.RoundingMode

/**
 * Splits [total] into [parts] shares whose sum is exactly [total].
 *
 * @throws IllegalArgumentException if [parts] is not positive
 */
fun splitEvenly(total: BigDecimal, parts: Int): List<BigDecimal> {
    require(parts > 0) { "parts must be positive: $parts" }
    val base = total.divide(BigDecimal(parts), 2, RoundingMode.DOWN)
    // The rounding remainder goes to the first share so invoices still add up to the cent.
    val remainder = total - base * BigDecimal(parts)
    return List(parts) { index -> if (index == 0) base + remainder else base }
}

@Suppress("MagicNumber") // VAT rates come from the 2024 tax table, not configuration.
enum class VatRate(val percent: Int) {
    STANDARD(20),
    REDUCED(5),
    ZERO(0),
}

class Ledger(private val currency: String) {
    private val entries = mutableListOf<BigDecimal>()

    fun record(amount: BigDecimal) {
        // Refunds arrive as negative amounts and must stay in the ledger for audits.
        entries += amount.setScale(2, RoundingMode.HALF_EVEN)
    }

    fun balance(): BigDecimal = entries.fold(BigDecimal.ZERO, BigDecimal::add)

    override fun toString(): String = "Ledger($currency, ${entries.size} entries)"
}
