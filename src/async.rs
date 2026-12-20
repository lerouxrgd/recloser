use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use pin_project::pin_project;

use crate::error::{AnyError, Error, ErrorPredicate};
use crate::recloser::Recloser;

/// Provides future aware method on top of a regular [`Recloser`].
#[derive(Debug, Clone)]
pub struct AsyncRecloser {
    inner: Arc<Recloser>,
}

impl AsyncRecloser {
    /// Same as [`Recloser::call`] but with [`Future`].
    pub fn call<F, T, E>(&self, f: F) -> RecloserFuture<F, AnyError>
    where
        F: Future<Output = Result<T, E>>,
    {
        self.call_with(AnyError, f)
    }

    /// Same as [`Recloser::call_with`] but with [`Future`].
    pub fn call_with<F, T, E, P>(&self, predicate: P, f: F) -> RecloserFuture<F, P>
    where
        F: Future<Output = Result<T, E>>,
        P: ErrorPredicate<E>,
    {
        let recloser = AsyncRecloser {
            inner: self.inner.clone(),
        };

        RecloserFuture {
            recloser,
            future: f,
            predicate,
            checked: false,
        }
    }
}

impl From<Recloser> for AsyncRecloser {
    fn from(recloser: Recloser) -> Self {
        AsyncRecloser {
            inner: Arc::new(recloser),
        }
    }
}

/// Custom [`Future`] returned by [`AsyncRecloser`] wrapped future calls.
#[pin_project]
pub struct RecloserFuture<F, P> {
    recloser: AsyncRecloser,
    #[pin]
    future: F,
    predicate: P,
    checked: bool,
}

/// Shows the recloser and whether the call was permitted yet, not the wrapped
/// future and predicate, which are often not `Debug` (e.g. async blocks, closures).
impl<F, P> core::fmt::Debug for RecloserFuture<F, P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RecloserFuture")
            .field("recloser", &self.recloser)
            .field("checked", &self.checked)
            .finish_non_exhaustive()
    }
}

impl<F, T, E, P> Future for RecloserFuture<F, P>
where
    F: Future<Output = Result<T, E>>,
    P: ErrorPredicate<E>,
{
    type Output = Result<T, Error<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let this = self.project();

        if !&*this.checked {
            *this.checked = true;
            if !this.recloser.inner.call_permitted() {
                return Poll::Ready(Err(Error::Rejected));
            }
        }

        match this.future.poll(cx) {
            Poll::Ready(Ok(ok)) => {
                this.recloser.inner.on_success();
                Poll::Ready(Ok(ok))
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                if this.predicate.is_err(&err) {
                    this.recloser.inner.on_error();
                } else {
                    this.recloser.inner.on_success();
                }
                Poll::Ready(Err(Error::Inner(err)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future;
    use std::time::Duration;

    use smol::Timer;

    /// Returned by [`timeout`] when the future did not complete in time.
    #[derive(Debug)]
    struct TimeoutError;

    /// Awaits `future`, or fails with [`TimeoutError`] after `duration`.
    async fn timeout<T>(
        duration: Duration,
        future: impl Future<Output = T>,
    ) -> Result<T, TimeoutError> {
        smol::future::or(async { Ok(future.await) }, async {
            Timer::after(duration).await;
            Err(TimeoutError)
        })
        .await
    }

    use super::*;

    #[test]
    fn multi_futures() {
        let recloser = Recloser::custom().closed_len(1).build();
        let recloser = AsyncRecloser::from(recloser);

        let future = future::ready::<Result<(), ()>>(Err(()));
        let future = recloser.call(future);

        assert!(matches!(smol::block_on(future), Err(Error::Inner(()))));
        assert!(recloser.inner.call_permitted());

        let future = future::ready::<Result<usize, usize>>(Err(12));
        let future = recloser.call(future);

        assert!(matches!(smol::block_on(future), Err(Error::Inner(12))));
        assert!(!recloser.inner.call_permitted());
    }

    #[test]
    fn custom_timeout() {
        let recloser = Recloser::custom().closed_len(1).build();
        let recloser = AsyncRecloser::from(recloser);

        let future = timeout(Duration::from_millis(5), future::pending::<()>());
        let future = recloser.call(future);

        assert!(matches!(
            smol::block_on(future),
            Err(Error::Inner(TimeoutError))
        ));
        assert!(recloser.inner.call_permitted());

        let future = timeout(Duration::from_millis(5), future::pending::<usize>());
        let future = recloser.call(future);

        assert!(matches!(
            smol::block_on(future),
            Err(Error::Inner(TimeoutError))
        ));
        assert!(!recloser.inner.call_permitted());

        let future = timeout(Duration::from_millis(5), future::pending::<usize>());
        let future = recloser.call(future);

        assert!(matches!(smol::block_on(future), Err(Error::Rejected)));
    }
}
