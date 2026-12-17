use std::time::Duration;
use tokio::time::{error::Elapsed, timeout};

struct PendingQuery<C: FnOnce()>(Option<C>);

impl<C: FnOnce()> Drop for PendingQuery<C> {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel();
        }
    }
}

// A completed query (including an error) no longer needs cancellation.
pub(crate) async fn wait_for_query<F: Future>(
    limit: Duration,
    query: F,
    cancel: impl FnOnce(),
) -> Result<F::Output, Elapsed> {
    let mut pending = PendingQuery(Some(cancel));
    let result = timeout(limit, query).await?;
    pending.0 = None;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        future::{pending, ready},
    };

    #[tokio::test]
    async fn completed_queries_are_not_cancelled() {
        for result in [Ok(42), Err("failed")] {
            assert_eq!(
                wait_for_query(Duration::from_secs(1), ready(result), || panic!(
                    "unexpected cancellation"
                ))
                .await
                .unwrap(),
                result
            );
        }
    }

    #[tokio::test]
    async fn timeout_and_caller_drop_each_cancel_once() {
        let calls = Cell::new(0);
        let cancel = || calls.set(calls.get() + 1);
        assert!(
            wait_for_query(Duration::ZERO, pending::<()>(), cancel)
                .await
                .is_err()
        );
        assert_eq!(calls.get(), 1);
        let mut query = Box::pin(wait_for_query(
            Duration::from_secs(60),
            pending::<()>(),
            cancel,
        ));
        assert!(futures::poll!(&mut query).is_pending());
        assert_eq!(calls.get(), 1);
        drop(query);
        assert_eq!(calls.get(), 2);
    }
}
