package io.github.gedgygedgy.rust.future;

import io.github.gedgygedgy.rust.task.PollResult;
import io.github.gedgygedgy.rust.task.Waker;

/**
 * Simple implementation of {@link Future} which can be woken with a result.
 * In general, methods which create a {@link SimpleFuture} should return it as
 * a {@link Future} to keep calling code from waking it.
 */
public class SimpleFuture<T> implements Future<T> {
    private Waker waker = null;
    private PollResult<T> result;
    private boolean cancelled = false;
    private final Object lock = new Object();

    /**
     * Creates a new {@link SimpleFuture} object.
     */
    public SimpleFuture() {}

    @Override
    public PollResult<T> poll(Waker waker) {
        PollResult<T> result = null;
        Waker oldWaker = null;
        synchronized (this.lock) {
            if (this.result != null) {
                result = this.result;
            } else {
                oldWaker = this.waker;
                this.waker = waker;
            }
        }
        if (oldWaker != null) {
            oldWaker.close();
        }
        if (result != null) {
            waker.close();
        }
        return result;
    }

    @Override
    public void cancel() {
        Waker waker;
        synchronized (this.lock) {
            this.cancelled = true;
            waker = this.waker;
            this.waker = null;
        }
        if (waker != null) {
            waker.close();
        }
    }

    /**
     * Returns whether {@link #cancel} has been called, i.e. whether nothing is
     * waiting for the result of this {@link SimpleFuture} any more.
     */
    public boolean isCancelled() {
        synchronized (this.lock) {
            return this.cancelled;
        }
    }

    private void wakeInternal(PollResult<T> result) {
        Waker waker = null;
        synchronized (this.lock) {
            assert this.result == null;
            this.result = result;
            waker = this.waker;
            this.waker = null;
        }
        if (waker != null) {
            try {
                waker.wake();
            } finally {
                waker.close();
            }
        }
    }

    /**
     * Wakes the {@link SimpleFuture} with a result.
     *
     * @param result Result to wake with. This can be {@code null}.
     */
    public void wake(T result) {
        this.wakeInternal(() -> {
            return result;
        });
    }

    /**
     * Wakes the {@link SimpleFuture} with an exception. When code calls
     * {@link PollResult#get} on the resulting {@link PollResult}, a
     * {@link FutureException} will be thrown with the given exception as the
     * cause.
     *
     * @param result Exception to wake with.
     */
    public void wakeWithThrowable(Throwable result) {
        this.wakeInternal(() -> {
            throw new FutureException(result);
        });
    }
}
