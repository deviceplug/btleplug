package io.github.gedgygedgy.rust.stream;

import io.github.gedgygedgy.rust.task.PollResult;
import io.github.gedgygedgy.rust.task.Waker;

import java.util.LinkedList;
import java.util.Queue;

/**
 * Simple implementation of {@link Stream} which can be woken with items.
 * In general, methods which create a {@link QueueStream} should return it as
 * a {@link Stream} to keep calling code from waking it.
 * <p>
 * The queue is bounded: the producer is never blocked, so when the consumer
 * falls behind by more than the capacity, the oldest items are dropped.
 */
public class QueueStream<T> implements Stream<T> {
    /**
     * Number of items held for the consumer when no capacity is given.
     */
    public static final int DEFAULT_CAPACITY = 1024;

    private final int capacity;
    private Waker waker = null;
    private final Queue<T> result = new LinkedList<>();
    private boolean finished = false;
    private final Object lock = new Object();

    /**
     * Creates a new {@link QueueStream} object which holds at most
     * {@link #DEFAULT_CAPACITY} items.
     */
    public QueueStream() {
        this(DEFAULT_CAPACITY);
    }

    /**
     * Creates a new {@link QueueStream} object.
     *
     * @param capacity Maximum number of items to hold. Must be positive.
     */
    public QueueStream(int capacity) {
        if (capacity <= 0) {
            throw new IllegalArgumentException("capacity must be positive");
        }
        this.capacity = capacity;
    }

    @Override
    public PollResult<StreamPoll<T>> pollNext(Waker waker) {
        PollResult<StreamPoll<T>> result = null;
        Waker oldWaker = null;
        synchronized (this.lock) {
            if (!this.result.isEmpty()) {
                T item = this.result.remove();
                result = () -> () -> item;
            } else if (this.finished) {
                result = () -> null;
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
            waker = this.waker;
            this.waker = null;
        }
        if (waker != null) {
            waker.close();
        }
    }

    private void doEvent(Runnable r) {
        Waker waker = null;
        synchronized (this.lock) {
            assert !this.finished;
            r.run();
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
     * Adds a new item to the queue of items to be returned by
     * {@link pollNext}. This can be anything, including {@code null}. If the
     * queue is full, the oldest item is dropped to make room.
     *
     * @param item Item to add to the queue.
     */
    public void add(T item) {
        this.doEvent(() -> {
            synchronized (this.lock) {
                if (this.result.size() >= this.capacity) {
                    this.result.remove();
                }
                this.result.add(item);
            }
        });
    }

    /**
     * Marks the queue as finished. After the queue is finished, no new items
     * can be added. Once all existing items have been drained from the queue,
     * the {@link PollResult} returned from {@link pollNext} will return
     * {@code null} from its own {@link PollResult#get}.
     */
    public void finish() {
        this.doEvent(() -> this.finished = true);
    }
}
