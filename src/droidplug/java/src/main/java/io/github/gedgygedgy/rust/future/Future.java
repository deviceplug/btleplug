package io.github.gedgygedgy.rust.future;

import io.github.gedgygedgy.rust.task.PollResult;
import io.github.gedgygedgy.rust.task.Waker;

/**
 * Interface for allowing Rust code to interact with Java code in an
 * asynchronous manner. The intention of this interface is for asynchronous
 * Rust code to directly call Java code that returns a {@link Future}, and
 * then poll the {@link Future} using a {@code jni_utils::future::JFuture}.
 * In this way, the complexities of interacting with asynchronous Java code can
 * be abstracted into a simple {@code jni_utils::future::JFuture} that Rust
 * code can {@code await} on.
 * <p>
 * In general, you will probably want to use {@link SimpleFuture} for most use
 * cases.
 */
public interface Future<T> {
    /**
     * Polls the {@link Future} for a result. You generally won't need to call
     * this directly, as {@code jni_utils::future::JFuture} takes care of this
     * for you.
     *
     * @param waker Waker to wake with when the {@link Future} has a result.
     * @return The future's result, or {@code null} if no result is available
     * yet.
     */
    PollResult<T> poll(Waker waker);

    /**
     * Tells the {@link Future} that its result is no longer wanted and that
     * it will not be polled again. {@code jni_utils::future::JSendFuture}
     * calls this when dropped before completion, so Java code can withdraw
     * unstarted work and release any stored {@link Waker}. The default
     * implementation does nothing.
     */
    default void cancel() {}
}
