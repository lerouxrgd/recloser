#[cfg(test)]
use mock_instant::thread_local::Instant;
#[cfg(feature = "tracing")]
use std::borrow::Cow;
#[cfg(feature = "tracing")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(not(test))]
use std::time::Instant;
#[cfg(feature = "tracing")]
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_epoch::{self as epoch, Atomic, Guard, Owned, Shared};

use crate::error::{AnyError, Error, ErrorPredicate};
use crate::ring_buffer::RingBuffer;

/// Pointer tags stored in the low alignment bits of `Recloser::state` so
/// `call_permitted` can identify `Closed` and `HalfOpen` without pinning an epoch guard.
const TAG_CLOSED: usize = 0;
const TAG_HALF_OPEN: usize = 1;
const TAG_OPEN: usize = 2;

/// Target of the [`tracing`](https://docs.rs/tracing) events emitted on state transitions
/// (requires the `tracing` feature).
pub const RECLOSER_EVENT: &str = "recloser_event";

/// A concurrent cirbuit breaker based on `RingBuffer`s that allows or rejects
/// calls depending on the state it is in.
pub struct Recloser {
    threshold_closed: f32,
    threshold_half_open: f32,
    /// Smallest clamped failure count in `Closed` with `failure_rate(card, closed_len) >= threshold_closed`.
    closed_open_min: usize,
    /// Smallest clamped failure count in `HalfOpen` with `failure_rate(card, half_open_len) >= threshold_half_open`.
    half_open_open_min: usize,
    /// Exclusive upper bound in `HalfOpen`: `failure_rate(card, half_open_len) <= threshold_half_open` iff `card < half_open_close_limit`.
    half_open_close_limit: usize,
    closed_len: usize,
    half_open_len: usize,
    open_wait: Duration,
    open_wait_strategy: Option<Box<dyn WaitStrategy>>,
    state: Atomic<State>,
    #[cfg(feature = "tracing")]
    name: Option<Cow<'static, str>>,
    #[cfg(feature = "tracing")]
    state_started_ts: AtomicU64,
}

impl Recloser {
    /// Returns a builder to create a customized [`Recloser`].
    pub fn custom() -> RecloserBuilder {
        RecloserBuilder::new()
    }

    /// Wraps a function that may fail, records the result as success or failure. Uses
    /// default [`AnyError`] predicate that considers any [`Err(_)`](Result::Err) as a
    /// failure. Based on the result, state transition may happen.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rejected`] without calling `f` when the circuit is open, or
    /// [`Error::Inner`] when `f` returns an error.
    pub fn call<F, T, E>(&self, f: F) -> Result<T, Error<E>>
    where
        F: FnOnce() -> Result<T, E>,
    {
        self.call_with(AnyError, f)
    }

    /// Wraps a function that may fail, the custom `predicate` will be used to
    /// determine whether the result was a success or failure.
    /// Based on the result, state transition may happen.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rejected`] without calling `f` when the circuit is open, or
    /// [`Error::Inner`] when `f` returns an error (whether or not `predicate` counts it
    /// as a failure).
    pub fn call_with<P, F, T, E>(&self, predicate: P, f: F) -> Result<T, Error<E>>
    where
        P: ErrorPredicate<E>,
        F: FnOnce() -> Result<T, E>,
    {
        if !self.call_permitted() {
            return Err(Error::Rejected);
        }

        match f() {
            Ok(ok) => {
                self.on_success();
                Ok(ok)
            }
            Err(err) => {
                if predicate.is_err(&err) {
                    self.on_error();
                } else {
                    self.on_success();
                }
                Err(Error::Inner(err))
            }
        }
    }

    #[inline]
    pub(crate) fn call_permitted(&self) -> bool {
        // Closed and HalfOpen always permit calls; inspect the state pointer's tag bits
        // without pinning an epoch guard or dereferencing the pointee.
        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe for unprotected load; the pointer is never dereferenced"
        )]
        // SAFETY: `unprotected()` is used solely to load the atomic pointer word and read
        // its inline tag bits; the returned `Shared` is never dereferenced.
        let unprotected = unsafe { epoch::unprotected() };
        if self.state.load(Ordering::Acquire, unprotected).tag() != TAG_OPEN {
            return true;
        }
        self.call_permitted_open()
    }

    #[cold]
    fn call_permitted_open(&self) -> bool {
        // Pin only for the duration of the state access, never across user code,
        // so that the global epoch can keep advancing and garbage can be reclaimed.
        let guard = &epoch::pin();
        let shared = self.state.load(Ordering::Acquire, guard);
        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe to deref a `Shared`"
        )]
        // SAFETY: `state` is never null (initialized with `Atomic::new` and only
        // ever swapped with `Owned` values), and the pointee cannot be destroyed
        // while `guard` is pinned (see `transition_state`).
        match unsafe { shared.deref() } {
            State::Closed(_) => true,
            State::HalfOpen(_, _) => true,
            old_state @ State::Open(until, fc) => {
                if until.is_some_and(|until| Instant::now() > until) {
                    self.transition_state(guard, old_state, shared, || {
                        State::HalfOpen(RingBuffer::new(self.half_open_len), *fc)
                    });
                    true
                } else {
                    false
                }
            }
        }
    }

    pub(crate) fn on_success(&self) {
        // Pin only for the duration of the state access, never across user code,
        // so that the global epoch can keep advancing and garbage can be reclaimed.
        let guard = &epoch::pin();
        let shared = self.state.load(Ordering::Acquire, guard);
        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe to deref a `Shared`"
        )]
        // SAFETY: `state` is never null (initialized with `Atomic::new` and only
        // ever swapped with `Owned` values), and the pointee cannot be destroyed
        // while `guard` is pinned (see `transition_state`).
        match unsafe { shared.deref() } {
            old_state @ State::Closed(rb) => {
                if rb
                    .record(false)
                    .is_some_and(|card| card >= self.closed_open_min)
                {
                    self.transition_state(guard, old_state, shared, || {
                        State::Open(deadline_after(self.open_wait), 1)
                    });
                }
            }
            old_state @ State::HalfOpen(rb, _) => {
                if rb
                    .record(false)
                    .is_some_and(|card| card < self.half_open_close_limit)
                {
                    self.transition_state(guard, old_state, shared, || {
                        State::Closed(RingBuffer::new(self.closed_len))
                    });
                }
            }
            State::Open(_, _) => (),
        };
    }

    pub(crate) fn on_error(&self) {
        // Pin only for the duration of the state access, never across user code,
        // so that the global epoch can keep advancing and garbage can be reclaimed.
        let guard = &epoch::pin();
        let shared = self.state.load(Ordering::Acquire, guard);
        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe to deref a `Shared`"
        )]
        // SAFETY: `state` is never null (initialized with `Atomic::new` and only
        // ever swapped with `Owned` values), and the pointee cannot be destroyed
        // while `guard` is pinned (see `transition_state`).
        match unsafe { shared.deref() } {
            old_state @ State::Closed(rb) => {
                if rb
                    .record(true)
                    .is_some_and(|card| card >= self.closed_open_min)
                {
                    self.transition_state(guard, old_state, shared, || {
                        State::Open(deadline_after(self.open_wait), 1)
                    });
                }
            }
            old_state @ State::HalfOpen(rb, fc) => {
                if rb
                    .record(true)
                    .is_some_and(|card| card >= self.half_open_open_min)
                {
                    self.transition_state(guard, old_state, shared, || {
                        let wait = match self.open_wait_strategy.as_ref() {
                            None => self.open_wait,
                            Some(strategy) => strategy.next_wait(*fc, self.open_wait),
                        };
                        State::Open(deadline_after(wait), fc.saturating_add(1))
                    });
                }
            }
            State::Open(_, _) => (),
        };
    }

    #[cold]
    fn transition_state<F>(
        &self,
        guard: &Guard,
        _old_state: &State,
        shared: Shared<State>,
        transition: F,
    ) where
        F: FnOnce() -> State,
    {
        // Skip allocating the next state when another thread already swapped `state`.
        if self.state.load(Ordering::Relaxed, guard) != shared {
            return;
        }

        let new_state = transition();

        #[cfg(feature = "tracing")]
        let new_state_name = new_state.name();

        let new_tag = new_state.tag();
        let swapped = self.state.compare_exchange(
            shared,
            Owned::new(new_state).with_tag(new_tag),
            Ordering::Release,
            Ordering::Relaxed,
            guard,
        );

        if swapped.is_ok() {
            #[expect(
                unsafe_code,
                reason = "crossbeam-epoch requires unsafe to retire a pointer"
            )]
            // SAFETY: `shared` has just been unlinked from `self.state` so no new
            // reference to it can be obtained. Threads that already loaded it are
            // pinned, and the destruction is deferred until they all unpin.
            unsafe {
                guard.defer_destroy(shared);
            }

            #[cfg(feature = "tracing")]
            self.emit_transition(_old_state.name(), new_state_name);
        }
    }

    /// Emit the exit/enter tracing event pair for a state transition.
    #[cfg(feature = "tracing")]
    fn emit_transition(&self, old_state_name: &'static str, new_state_name: &'static str) {
        let swap_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let old_state_ts = self.state_started_ts.swap(swap_ts, Ordering::Relaxed);
        let name = self.name.as_deref();
        emit_state_ended(
            name,
            old_state_name,
            swap_ts,
            swap_ts.saturating_sub(old_state_ts),
        );
        emit_state_started(name, new_state_name, swap_ts);
    }
}

/// Emit a state-entered tracing event, including `name` only when one is set.
#[cfg(feature = "tracing")]
fn emit_state_started(name: Option<&str>, state: &'static str, started_ts: u64) {
    match name {
        Some(name) => tracing::event!(
            target: RECLOSER_EVENT,
            tracing::Level::INFO,
            name,
            state,
            started_ts
        ),
        None => tracing::event!(
            target: RECLOSER_EVENT,
            tracing::Level::INFO,
            state,
            started_ts
        ),
    }
}

/// Emit a state-exited tracing event, including `name` only when one is set.
#[cfg(feature = "tracing")]
fn emit_state_ended(name: Option<&str>, state: &'static str, ended_ts: u64, duration_sec: u64) {
    match name {
        Some(name) => tracing::event!(
            target: RECLOSER_EVENT,
            tracing::Level::INFO,
            name,
            state,
            ended_ts,
            duration_sec
        ),
        None => tracing::event!(
            target: RECLOSER_EVENT,
            tracing::Level::INFO,
            state,
            ended_ts,
            duration_sec
        ),
    }
}

impl Drop for Recloser {
    fn drop(&mut self) {
        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe to free the last state"
        )]
        // SAFETY: `&mut self` guarantees no other thread can access `state`.
        let guard = unsafe { epoch::unprotected() };

        let shared = self.state.load(Ordering::Relaxed, guard);

        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe to free the last state"
        )]
        // SAFETY: `state` is never null, and no other reference to it can exist
        // since `&mut self` is held.
        drop(unsafe { shared.into_owned() });
    }
}

impl core::fmt::Debug for Recloser {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let Recloser {
            threshold_closed,
            threshold_half_open,
            closed_open_min: _,
            half_open_open_min: _,
            half_open_close_limit: _,
            closed_len,
            half_open_len,
            open_wait,
            open_wait_strategy,
            state,
            #[cfg(feature = "tracing")]
            name,
            #[cfg(feature = "tracing")]
            state_started_ts,
        } = self;

        let mut ds = f.debug_struct("Recloser");

        #[cfg(feature = "tracing")]
        ds.field("name", &name);

        ds.field("threshold_closed", &threshold_closed)
            .field("threshold_half_open", &threshold_half_open)
            .field("closed_len", &closed_len)
            .field("half_open_len", &half_open_len)
            .field("open_wait", &open_wait)
            .field(
                "open_wait_strategy",
                &open_wait_strategy
                    .as_ref()
                    .map(|_| "Some(Box<dyn WaitStrategy>)"),
            )
            .field("state", &state);

        #[cfg(feature = "tracing")]
        ds.field("state_started_ts", &state_started_ts);

        ds.finish()
    }
}

/// Failure rate `card as f32 / len as f32` for `card <= len`.
fn failure_rate(card: usize, len: usize) -> f32 {
    #[expect(
        clippy::as_conversions,
        reason = "no lossless usize to f32 conversion, precision loss is fine for a ratio"
    )]
    let rate = card as f32 / len as f32;
    rate
}

/// Smallest `card` in `0..=len` such that `failure_rate(card, len) >= threshold`,
/// or `len.saturating_add(1)` if none exists (e.g. `threshold` is `NaN` or `> 1.0`).
///
/// Valid because `card -> (card as f32) / (len as f32)` is monotonically non-decreasing
/// over `0..=len` under IEEE-754 round-to-nearest-even arithmetic.
fn min_failures_ge(len: usize, threshold: f32) -> usize {
    if threshold.is_nan() || failure_rate(len, len) < threshold {
        return len.saturating_add(1);
    }
    let mut lo = 0usize;
    let mut hi = len;
    while lo < hi {
        let mid = lo.midpoint(hi);
        if failure_rate(mid, len) >= threshold {
            hi = mid;
        } else {
            lo = mid.saturating_add(1);
        }
    }
    lo
}

/// Smallest `card` in `0..=len` such that `failure_rate(card, len) > threshold`,
/// `0` if `threshold` is `NaN` or `< 0.0`, or `len.saturating_add(1)` if every
/// `card <= len` satisfies `failure_rate(card, len) <= threshold`.
///
/// Thus `failure_rate(card, len) <= threshold` iff `card < max_failures_le_exclusive(len, threshold)`.
fn max_failures_le_exclusive(len: usize, threshold: f32) -> usize {
    if failure_rate(len, len) <= threshold {
        return len.saturating_add(1);
    }
    let mut lo = 0usize;
    let mut hi = len;
    while lo < hi {
        let mid = lo.midpoint(hi);
        if failure_rate(mid, len) <= threshold {
            lo = mid.saturating_add(1);
        } else {
            hi = mid;
        }
    }
    lo
}

/// Returns `Instant::now() + wait`, or `None` if that overflows [`Instant`].
fn deadline_after(wait: Duration) -> Option<Instant> {
    Instant::now().checked_add(wait)
}

/// The states a [`Recloser`] can be in.
#[derive(Debug)]
enum State {
    /// Allows calls until a failure_rate threshold is reached.
    Closed(RingBuffer),
    /// Rejects all calls until the deadline is reached. The deadline is `None` when the
    /// wait is too large to be represented as an [`Instant`] (e.g. `Duration::MAX`), in
    /// which case the circuit stays open forever. Carries the seed for flap count.
    Open(Option<Instant>, u32),
    /// Allows calls until the underlying [`RingBuffer`] is full,
    /// then calculates a failure_rate based on which the next transition will happen.
    /// Carries flap_count - number of times the circuit breaker transitioned between Open <-> HalfOpen
    HalfOpen(RingBuffer, u32),
}

impl State {
    fn tag(&self) -> usize {
        const {
            assert!(
                align_of::<State>() >= 4,
                "State alignment must provide at least 2 tag bits"
            );
        }
        match self {
            State::Closed(_) => TAG_CLOSED,
            State::HalfOpen(_, _) => TAG_HALF_OPEN,
            State::Open(_, _) => TAG_OPEN,
        }
    }

    #[cfg(feature = "tracing")]
    fn name(&self) -> &'static str {
        match self {
            State::Closed(_) => "Closed",
            State::Open(_, _) => "Open",
            State::HalfOpen(_, _) => "HalfOpen",
        }
    }
}

////////////////////////////////////////////////////////////////////////////////////////

/// A helper struct to build customized [`Recloser`].
pub struct RecloserBuilder {
    threshold_closed: f32,
    threshold_half_open: f32,
    closed_len: usize,
    half_open_len: usize,
    open_wait: Duration,
    open_wait_strategy: Option<Box<dyn WaitStrategy>>,
    #[cfg(feature = "tracing")]
    name: Option<Cow<'static, str>>,
}

impl RecloserBuilder {
    fn new() -> Self {
        RecloserBuilder {
            threshold_closed: 0.5,
            threshold_half_open: 0.5,
            closed_len: 100,
            half_open_len: 10,
            open_wait: Duration::from_secs(30),
            open_wait_strategy: None,
            #[cfg(feature = "tracing")]
            name: None,
        }
    }

    /// Set the name used to identify this circuit breaker in tracing events.
    ///
    /// Accepts both static strings (e.g. `"payments"`) and owned `String`s built
    /// from runtime configuration. When unset, the `name` field is omitted from
    /// the emitted events.
    #[cfg(feature = "tracing")]
    pub fn name(mut self, name: impl Into<Cow<'static, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the failure rate threshold, between `0.0` and `1.0`, for both the closed and
    /// half-open states. See [`error_rate_closed`](Self::error_rate_closed) and
    /// [`error_rate_half_open`](Self::error_rate_half_open). Defaults to `0.5`.
    pub fn error_rate(mut self, threshold: f32) -> Self {
        self.threshold_closed = threshold;
        self.threshold_half_open = threshold;
        self
    }

    /// Sets the failure rate at or above which a closed circuit opens. Defaults to `0.5`.
    pub fn error_rate_closed(mut self, threshold: f32) -> Self {
        self.threshold_closed = threshold;
        self
    }

    /// Sets the failure rate threshold of the half-open state: at or above it the circuit
    /// opens again, at or below it the circuit closes. Defaults to `0.5`.
    pub fn error_rate_half_open(mut self, threshold: f32) -> Self {
        self.threshold_half_open = threshold;
        self
    }

    /// Sets the number of calls recorded in the closed state before the failure rate is
    /// evaluated. Must be greater than 0. Defaults to `100`.
    pub fn closed_len(mut self, closed_len: usize) -> Self {
        self.closed_len = closed_len;
        self
    }

    /// Sets the number of calls recorded in the half-open state before the failure rate is
    /// evaluated. Must be greater than 0. Defaults to `10`.
    pub fn half_open_len(mut self, half_open_len: usize) -> Self {
        self.half_open_len = half_open_len;
        self
    }

    /// Sets how long the circuit stays open before going half-open. Defaults to 30 seconds.
    pub fn open_wait(mut self, open_wait: Duration) -> Self {
        self.open_wait = open_wait;
        self
    }

    /// Sets a [`WaitStrategy`] computing how long the circuit stays open when it goes from
    /// half-open back to open. Without one, [`open_wait`](Self::open_wait) is always used.
    ///
    /// The wait it returns is not bounded, so a growing strategy should cap it. See
    /// [`WaitStrategy`] for an example.
    pub fn open_wait_strategy<F: WaitStrategy>(mut self, open_wait_strategy: F) -> Self {
        self.open_wait_strategy = Some(Box::new(open_wait_strategy));
        self
    }

    /// Builds the [`Recloser`].
    ///
    /// # Panics
    ///
    /// Panics if `closed_len` or `half_open_len` is `0`.
    pub fn build(self) -> Recloser {
        assert!(self.closed_len > 0, "closed_len must be greater than 0");
        assert!(
            self.half_open_len > 0,
            "half_open_len must be greater than 0"
        );

        let closed_open_min = min_failures_ge(self.closed_len, self.threshold_closed);
        let half_open_open_min = min_failures_ge(self.half_open_len, self.threshold_half_open);
        let half_open_close_limit =
            max_failures_le_exclusive(self.half_open_len, self.threshold_half_open);

        let state = State::Closed(RingBuffer::new(self.closed_len));

        #[cfg(feature = "tracing")]
        let state_started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        #[cfg(feature = "tracing")]
        emit_state_started(self.name.as_deref(), state.name(), state_started);

        Recloser {
            threshold_closed: self.threshold_closed,
            threshold_half_open: self.threshold_half_open,
            closed_open_min,
            half_open_open_min,
            half_open_close_limit,
            closed_len: self.closed_len,
            half_open_len: self.half_open_len,
            open_wait: self.open_wait,
            open_wait_strategy: self.open_wait_strategy,
            state: Atomic::from(Owned::new(state).with_tag(TAG_CLOSED)),
            #[cfg(feature = "tracing")]
            name: self.name,
            #[cfg(feature = "tracing")]
            state_started_ts: AtomicU64::new(state_started),
        }
    }
}

impl Default for Recloser {
    fn default() -> Self {
        Recloser::custom().build()
    }
}

impl core::fmt::Debug for RecloserBuilder {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let RecloserBuilder {
            threshold_closed,
            threshold_half_open,
            closed_len,
            half_open_len,
            open_wait,
            open_wait_strategy,
            #[cfg(feature = "tracing")]
            name,
        } = self;
        let mut ds = f.debug_struct("RecloserBuilder");

        #[cfg(feature = "tracing")]
        ds.field("name", &name);

        ds.field("threshold_closed", &threshold_closed)
            .field("threshold_half_open", &threshold_half_open)
            .field("closed_len", &closed_len)
            .field("half_open_len", &half_open_len)
            .field("open_wait", &open_wait)
            .field(
                "open_wait_strategy",
                &open_wait_strategy
                    .as_ref()
                    .map(|_| "Some(Box<dyn WaitStrategy>)"),
            )
            .finish()
    }
}

/// Computes how long the circuit stays open when it goes from half-open back to open.
/// The first opening, from closed, always waits [`RecloserBuilder::open_wait`].
///
/// Implemented for any `Fn(u32, Duration) -> Duration`.
///
/// The returned wait is not bounded: while it lasts, every call is rejected. A strategy
/// that grows the wait (e.g. exponential backoff) should cap it, otherwise a flapping
/// service can keep the circuit open for hours or years. A wait too large to be
/// represented as an [`Instant`] (e.g. `Duration::MAX`) keeps the circuit open forever.
///
/// # Example
///
/// Exponential backoff, capped at 5 minutes:
///
/// ```
/// use std::time::Duration;
///
/// use recloser::Recloser;
///
/// let recloser = Recloser::custom()
///     .open_wait(Duration::from_secs(1))
///     .open_wait_strategy(|fail_count: u32, open_wait: Duration| {
///         open_wait
///             .saturating_mul(2u32.saturating_pow(fail_count))
///             .min(Duration::from_secs(300))
///     })
///     .build();
/// ```
pub trait WaitStrategy: Send + Sync + 'static {
    /// Returns the next open wait, given `fail_count`, the number of times the circuit
    /// has opened since it was last closed, and the configured `open_wait`.
    fn next_wait(&self, fail_count: u32, open_wait: Duration) -> Duration;
}

impl<F> WaitStrategy for F
where
    F: Fn(u32, Duration) -> Duration + Send + Sync + 'static,
{
    fn next_wait(&self, fail_count: u32, open_wait: Duration) -> Duration {
        self(fail_count, open_wait)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use mock_instant::thread_local::MockClock;
    use rand::prelude::*;

    use super::*;

    fn sleep(millis: u64) {
        MockClock::advance(Duration::from_millis(millis));
    }

    fn state<'g>(recl: &Recloser, guard: &'g Guard) -> &'g State {
        let shared = recl.state.load(Relaxed, guard);
        #[expect(
            unsafe_code,
            reason = "crossbeam-epoch requires unsafe to deref a `Shared`"
        )]
        // SAFETY: `state` is never null, and the pointee lives as long as `guard` is pinned.
        unsafe {
            shared.deref()
        }
    }

    #[test]
    fn multi_errors() {
        let recl = Recloser::custom().closed_len(1).build();

        let f = || Err::<(), ()>(());
        assert!(matches!(recl.call(f), Err(Error::Inner(()))));
        assert!(recl.call_permitted());

        let f = || Err::<(), usize>(12);
        assert!(matches!(recl.call(f), Err(Error::Inner(12))));
        assert!(!recl.call_permitted());
    }

    #[test]
    fn error_predicate() {
        let recl = Recloser::custom().closed_len(1).build();

        let f = || Err::<(), ()>(());
        let p = |_: &()| false;

        assert!(matches!(recl.call_with(p, f), Err(Error::Inner(()))));
        assert!(recl.call_permitted());

        assert!(matches!(recl.call_with(p, f), Err(Error::Inner(()))));
        assert!(recl.call_permitted());
    }

    #[test]
    fn recloser_correctness() {
        let recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(2)
            .half_open_len(2)
            .open_wait(Duration::from_secs(1))
            .build();

        let guard = &epoch::pin();

        assert_state_transitions(&recl, guard);
    }

    #[test]
    fn recloser_correctness_with_strategy() {
        let recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(2)
            .half_open_len(2)
            .open_wait(Duration::from_secs(1))
            .open_wait_strategy(|_, open_wait| open_wait)
            .build();

        let guard = &epoch::pin();

        assert_state_transitions(&recl, guard);
    }

    fn assert_state_transitions(recl: &Recloser, guard: &Guard) {
        //  result:  e e e x ____ ✓ e e x  ____ ✓ ✓ ✓
        //   state:  c c o o      h h o o       h h c
        //    flap:  - - 1 1      1 1 2 2       2 2 -

        // Fill the State::Closed ring buffer
        for _ in 0..2 {
            assert!(matches!(
                recl.call(|| Err::<(), ()>(())),
                Err(Error::Inner(()))
            ));
            assert!(matches!(state(recl, guard), State::Closed(_)));
        }

        // Transition to State::Open(1) on next call
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Inner(()))
        ));
        assert!(matches!(state(recl, guard), State::Open(_, 1)));
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Rejected)
        ));

        // Transition to State::HalfOpen(1) on first call after 1 sec (open_wait duration)
        sleep(1500);
        assert!(matches!(recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert!(matches!(state(recl, guard), State::HalfOpen(_, 1)));

        // Fill the State::HaflOpen ring buffer
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Inner(()))
        ));
        assert!(matches!(state(recl, guard), State::HalfOpen(_, 1)));

        // Transition to state State::Open(2) when failure rate above threshold
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Inner(()))
        ));
        assert!(matches!(state(recl, guard), State::Open(_, 2)));

        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Rejected)
        ));

        // Transition to State::HalfOpen(2) on first call after 1 sec (open_wait duration)
        sleep(1500);
        assert!(matches!(recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert!(matches!(state(recl, guard), State::HalfOpen(_, 2)));

        // Fill the State::HaflOpen ring buffer
        assert!(matches!(recl.call(|| Ok::<(), ()>(())), Ok(())));

        // Transition to State::Closed when failure rate below threshold
        assert!(matches!(recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert!(matches!(state(recl, guard), State::Closed(_)));
    }

    #[test]
    fn recloser_concurrent() {
        let recl = Arc::new(
            Recloser::custom()
                .error_rate(0.5)
                .closed_len(10)
                .half_open_len(5)
                .open_wait(Duration::from_secs(1))
                .build(),
        );

        let mut handles = Vec::with_capacity(8);
        let barrier = Arc::new(Barrier::new(8));

        for _ in 0..8 {
            let c = barrier.clone();
            let recl = recl.clone();
            handles.push(thread::spawn(move || {
                let mut rng = rand::rng();
                c.wait();
                for _ in 0..1000 {
                    let _ = recl.call(|| Ok::<(), ()>(()));
                    let _ = recl.call(|| Err::<(), ()>(()));
                    if rng.random::<f64>() < 0.5 {
                        let _ = recl.call(|| Err::<(), ()>(()));
                    } else {
                        let _ = recl.call(|| Ok::<(), ()>(()));
                    }
                    sleep(1500);
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_ring_buffer_filling_on_success() {
        let recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(10)
            .half_open_len(5)
            .open_wait(Duration::from_secs(1))
            .build();

        for _ in 0..10 {
            _ = recl.call(|| Err::<(), ()>(()));
        }
        // at this point, rng buffer is filled, the error rate is 1.0, regardless of the outcome
        // of next call, the cb has to trip
        _ = recl.call(|| Ok::<(), ()>(()));

        // cb tripped
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Rejected)
        ));
    }

    #[test]
    fn test_ring_buffer_filling_on_error() {
        let recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(10)
            .half_open_len(5)
            .open_wait(Duration::from_secs(1))
            .build();

        for i in 0..10 {
            if i < 5 {
                _ = recl.call(|| Ok::<(), ()>(()));
            } else {
                _ = recl.call(|| Err::<(), ()>(()));
            }
        }
        // at this point, rng buffer is filled, the error rate is 0.5, and it takes another error to trip
        _ = recl.call(|| Err::<(), ()>(()));
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Rejected)
        ));
    }

    #[test]
    fn test_custom_wait() {
        let open_wait = Duration::from_secs(1);
        let strategy = |fc, wait: Duration| {
            // simple exponential backoff
            let base: u64 = 2;
            let wait_ms = u64::try_from(wait.as_millis()).unwrap();
            let next_wait_ms = base.pow(fc) * wait_ms;

            Duration::from_millis(next_wait_ms).min(Duration::from_secs(5))
        };

        // 1, 2, 4, 5, ... 5, ..,
        assert_eq!(strategy.next_wait(0, open_wait), Duration::from_secs(1));
        assert_eq!(strategy.next_wait(1, open_wait), Duration::from_secs(2));
        assert_eq!(strategy.next_wait(2, open_wait), Duration::from_secs(4));
        assert_eq!(strategy.next_wait(4, open_wait), Duration::from_secs(5));
        assert_eq!(strategy.next_wait(10, open_wait), Duration::from_secs(5));
    }

    #[cfg(feature = "tracing")]
    #[test]
    fn tracing_name_present_only_when_set() {
        use std::sync::{Arc, Mutex};

        use tracing::field::{Field, Visit};
        use tracing::{Event, Subscriber};
        use tracing_subscriber::{Layer, layer::Context, prelude::*};

        /// Captured `(name, state)` per recloser event.
        type Records = Vec<(Option<String>, Option<String>)>;

        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Records>>);

        impl<S: Subscriber> Layer<S> for Captured {
            fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
                if event.metadata().target() != RECLOSER_EVENT {
                    return;
                }
                #[derive(Default)]
                struct V {
                    name: Option<String>,
                    state: Option<String>,
                }
                impl Visit for V {
                    fn record_str(&mut self, field: &Field, value: &str) {
                        match field.name() {
                            "name" => self.name = Some(value.to_owned()),
                            "state" => self.state = Some(value.to_owned()),
                            _ => {}
                        }
                    }
                    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
                }
                let mut v = V::default();
                event.record(&mut v);
                self.0.lock().unwrap().push((v.name, v.state));
            }
        }

        // Named breaker: every event carries the name.
        let cap = Captured::default();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(cap.clone()), || {
            Recloser::custom().name("payments").build();
        });
        let events = cap.0.lock().unwrap();
        assert!(!events.is_empty());
        assert!(
            events
                .iter()
                .all(|(name, _)| name.as_deref() == Some("payments"))
        );

        // Unnamed breaker: no name field is emitted.
        let cap = Captured::default();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(cap.clone()), || {
            Recloser::custom().build();
        });
        let events = cap.0.lock().unwrap();
        assert!(!events.is_empty());
        assert!(events.iter().all(|(name, _)| name.is_none()));

        // Owned (runtime) name is accepted too.
        let cap = Captured::default();
        let runtime_name = String::from("inventory");
        tracing::subscriber::with_default(tracing_subscriber::registry().with(cap.clone()), || {
            Recloser::custom().name(runtime_name).build();
        });
        let events = cap.0.lock().unwrap();
        assert!(
            events
                .iter()
                .all(|(name, _)| name.as_deref() == Some("inventory"))
        );
    }

    #[test]
    fn integer_thresholds_match_float_rate() {
        let thresholds = [
            -1.0f32,
            -0.0,
            0.0,
            f32::MIN_POSITIVE,
            0.001,
            0.01,
            0.1,
            0.25,
            1.0 / 3.0,
            0.5,
            2.0 / 3.0,
            0.75,
            0.99,
            0.999_999_94,
            1.0,
            1.000_000_1,
            2.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
        ];

        for len in [1usize, 2, 3, 4, 5, 7, 8, 10, 16, 31, 64, 100, 128, 257] {
            for thr in thresholds {
                let open_min = min_failures_ge(len, thr);
                let close_limit = max_failures_le_exclusive(len, thr);
                for card in 0..=len {
                    let rate = failure_rate(card, len);
                    assert_eq!(
                        card >= open_min,
                        rate >= thr,
                        "ge mismatch: len={len}, thr={thr:?}, card={card}, open_min={open_min}"
                    );
                    assert_eq!(
                        card < close_limit,
                        rate <= thr,
                        "le mismatch: len={len}, thr={thr:?}, card={card}, close_limit={close_limit}"
                    );
                }
            }
        }

        // Large lengths past 2^24 where `usize as f32` rounds.
        for len in [(1usize << 24) + 3, 1usize << 30] {
            for thr in thresholds {
                let open_min = min_failures_ge(len, thr);
                let close_limit = max_failures_le_exclusive(len, thr);
                let probes = [
                    0,
                    1,
                    open_min.saturating_sub(1),
                    open_min.min(len),
                    open_min.saturating_add(1).min(len),
                    close_limit.saturating_sub(1).min(len),
                    close_limit.min(len),
                    len.saturating_sub(1),
                    len,
                ];
                for card in probes {
                    let rate = failure_rate(card, len);
                    assert_eq!(
                        card >= open_min,
                        rate >= thr,
                        "large ge mismatch: len={len}, thr={thr:?}, card={card}"
                    );
                    assert_eq!(
                        card < close_limit,
                        rate <= thr,
                        "large le mismatch: len={len}, thr={thr:?}, card={card}"
                    );
                }
            }
        }
    }

    #[test]
    fn pointer_tag_tracks_state_and_drop() {
        let recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(1)
            .half_open_len(1)
            .open_wait(Duration::from_secs(1))
            .build();
        let guard = &epoch::pin();

        // Starts Closed.
        assert_eq!(recl.state.load(Relaxed, guard).tag(), TAG_CLOSED);

        // Fill and trip to Open.
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Inner(()))
        ));
        assert_eq!(recl.state.load(Relaxed, guard).tag(), TAG_CLOSED);
        assert!(matches!(
            recl.call(|| Err::<(), ()>(())),
            Err(Error::Inner(()))
        ));
        assert_eq!(recl.state.load(Relaxed, guard).tag(), TAG_OPEN);
        assert!(!recl.call_permitted());

        // Advance past open_wait -> HalfOpen.
        sleep(1500);
        assert!(matches!(recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert_eq!(recl.state.load(Relaxed, guard).tag(), TAG_HALF_OPEN);
        assert!(recl.call_permitted());

        // Succeed again -> back to Closed.
        assert!(matches!(recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert_eq!(recl.state.load(Relaxed, guard).tag(), TAG_CLOSED);

        // Drop separate instances in Open and HalfOpen states to exercise tagged Drop.
        let open_recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(1)
            .half_open_len(1)
            .open_wait(Duration::from_secs(1))
            .build();
        let _ = open_recl.call(|| Err::<(), ()>(()));
        let _ = open_recl.call(|| Err::<(), ()>(()));
        assert_eq!(open_recl.state.load(Relaxed, guard).tag(), TAG_OPEN);
        drop(open_recl);

        let half_open_recl = Recloser::custom()
            .error_rate(0.5)
            .closed_len(1)
            .half_open_len(2)
            .open_wait(Duration::from_secs(1))
            .build();
        let _ = half_open_recl.call(|| Err::<(), ()>(()));
        let _ = half_open_recl.call(|| Err::<(), ()>(()));
        sleep(1500);
        let _ = half_open_recl.call(|| Ok::<(), ()>(()));
        assert_eq!(
            half_open_recl.state.load(Relaxed, guard).tag(),
            TAG_HALF_OPEN
        );
        drop(half_open_recl);
    }

    #[test]
    fn edge_thresholds_nan_and_bounds() {
        // NaN threshold: never trips from Closed.
        let nan_recl = Recloser::custom()
            .error_rate(f32::NAN)
            .closed_len(2)
            .open_wait(Duration::from_secs(1))
            .build();
        for _ in 0..10 {
            assert!(matches!(
                nan_recl.call(|| Err::<(), ()>(())),
                Err(Error::Inner(()))
            ));
        }

        // Threshold > 1.0: never trips from Closed.
        let high_recl = Recloser::custom()
            .error_rate(1.1)
            .closed_len(2)
            .open_wait(Duration::from_secs(1))
            .build();
        for _ in 0..10 {
            assert!(matches!(
                high_recl.call(|| Err::<(), ()>(())),
                Err(Error::Inner(()))
            ));
        }

        // Threshold == 0.0: trips on the first full-ring call even with zero errors.
        let zero_recl = Recloser::custom()
            .error_rate(0.0)
            .closed_len(2)
            .open_wait(Duration::from_secs(10))
            .build();
        assert!(matches!(zero_recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert!(matches!(zero_recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert!(matches!(zero_recl.call(|| Ok::<(), ()>(())), Ok(())));
        assert!(matches!(
            zero_recl.call(|| Ok::<(), ()>(())),
            Err(Error::Rejected)
        ));

        // HalfOpen close boundary: with half_open_len=4 and error_rate_half_open=0.25,
        // 2/4 (0.5) on success must stay HalfOpen while 1/4 (0.25) closes.
        let half_recl = Recloser::custom()
            .error_rate_closed(0.5)
            .error_rate_half_open(0.25)
            .closed_len(1)
            .half_open_len(4)
            .open_wait(Duration::from_secs(1))
            .build();
        let guard = &epoch::pin();
        let _ = half_recl.call(|| Err::<(), ()>(()));
        let _ = half_recl.call(|| Err::<(), ()>(()));
        assert!(matches!(state(&half_recl, guard), State::Open(_, 1)));

        sleep(1500);
        // Enter HalfOpen and fill 4 slots: [Err, Err, Err, Ok] -> 3 failures.
        let _ = half_recl.call(|| Err::<(), ()>(()));
        let _ = half_recl.call(|| Err::<(), ()>(()));
        let _ = half_recl.call(|| Err::<(), ()>(()));
        let _ = half_recl.call(|| Ok::<(), ()>(()));
        assert!(matches!(state(&half_recl, guard), State::HalfOpen(_, 1)));

        // Next Ok overwrites slot 0 (Err -> Ok): 2 failures (0.5 > 0.25) -> stays HalfOpen.
        let _ = half_recl.call(|| Ok::<(), ()>(()));
        assert!(matches!(state(&half_recl, guard), State::HalfOpen(_, 1)));

        // Next Ok overwrites slot 1 (Err -> Ok): 1 failure (0.25 <= 0.25) -> closes.
        let _ = half_recl.call(|| Ok::<(), ()>(()));
        assert!(matches!(state(&half_recl, guard), State::Closed(_)));
    }
}
