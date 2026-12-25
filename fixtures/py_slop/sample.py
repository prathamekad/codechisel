# ==========================================
# User Order Processing
# ==========================================


def calculate_total(items: list[dict]) -> float:
    """Calculate total for items."""
    # Initialize total to zero
    total = 0.0
    # Loop through items
    for item in items:
        # Add item price to total
        total += float(item["price"])
    # Return the result
    return total


def has_token(token: str | None) -> bool:
    # Check if token is present
    if token is not None:
        return True
    else:
        return False


def is_eligible(score: int) -> bool:
    if score >= 75:
        return True
    else:
        return False


# ✅ Safe wrapper around parsing
def parse_count(raw: str) -> int:
    try:
        value = int(raw)
        return value
    except Exception:
        raise
