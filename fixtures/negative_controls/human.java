import java.time.Duration;
import java.util.ArrayDeque;
import java.util.Deque;
import java.util.Objects;

/**
 * Sliding-window rate limiter for the partner webhook endpoint.
 *
 * <p>Not thread-safe: each worker owns one instance, see {@link WorkerPool}.
 */
public final class RateLimiter {
    private final Deque<Long> recent = new ArrayDeque<>();
    private final int limit;
    private final long windowNanos;

    /**
     * @throws IllegalArgumentException if {@code limit} is not positive
     */
    public RateLimiter(int limit, Duration window) {
        if (limit <= 0) {
            throw new IllegalArgumentException("limit must be positive: " + limit);
        }
        this.limit = limit;
        this.windowNanos = Objects.requireNonNull(window).toNanos();
    }

    /** Records the call when it fits the window; rejected calls do not count against it. */
    public boolean tryAcquire(long nowNanos) {
        // Evict before counting, otherwise a burst right after an idle period is rejected.
        while (!recent.isEmpty() && nowNanos - recent.peekFirst() >= windowNanos) {
            recent.pollFirst();
        }
        if (recent.size() >= limit) {
            return false;
        }
        recent.addLast(nowNanos);
        return true;
    }

    // TODO: expose the retry-after hint once the partner API documents the header.
    public long retryAfterNanos(long nowNanos) {
        if (recent.size() < limit) {
            return 0L;
        }
        return Math.max(0L, recent.peekFirst() + windowNanos - nowNanos);
    }

    @SuppressWarnings("unused") // kept for the binary-compatible 1.x signature
    public int remaining() {
        return Math.max(0, limit - recent.size());
    }
}
