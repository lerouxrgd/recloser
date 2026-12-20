# recloser &emsp; [![latest]][crates.io] [![doc]][docs.rs]

[latest]: https://img.shields.io/crates/v/recloser.svg
[crates.io]: https://crates.io/crates/recloser
[doc]: https://docs.rs/recloser/badge.svg
[docs.rs]: https://docs.rs/recloser

A concurrent [circuit breaker][cb] implemented with ring buffers.

`Recloser::call` wraps a call that may fail. When the failure rate gets too high, calls
are rejected without being performed, then allowed again after some time.
`AsyncRecloser` does the same for futures.

The API is largely based on [failsafe][] and the ring buffer approach on
[resilience4j][].

[cb]: https://martinfowler.com/bliki/CircuitBreaker.html
[failsafe]: https://github.com/dmexe/failsafe-rs
[resilience4j]: https://resilience4j.readme.io/docs/circuitbreaker

## Usage

```rust
use recloser::{Error, Recloser};

// Computes the failure rate over the last call
let recloser = Recloser::custom().closed_len(1).build();

let f = || Err::<(), usize>(1);

// The first call fills the ring buffer, the second one opens the circuit
assert!(matches!(recloser.call(f), Err(Error::Inner(1))));
assert!(matches!(recloser.call(f), Err(Error::Inner(1))));

// Calls are now rejected without being performed
assert!(matches!(recloser.call(f), Err(Error::Rejected)));
```

A `Recloser` is in one of three states:
- **Closed**: calls are performed and their results recorded in a ring buffer of
  `closed_len` calls. Once it is full, the circuit opens if the failure rate reaches
  `error_rate_closed`.
- **Open**: calls are rejected with `Error::Rejected`. After `open_wait`, the next call
  goes half-open.
- **Half-open**: calls are recorded in a ring buffer of `half_open_len` calls. Once it is
  full, a success closes the circuit if the failure rate is at most
  `error_rate_half_open`, and a failure opens it again if the rate reaches it.

## Configuration

```rust
use std::time::Duration;
use recloser::Recloser;

let recloser = Recloser::custom()
    .error_rate(0.5) // Sets both error_rate_closed and error_rate_half_open
    .closed_len(100)
    .half_open_len(10)
    .open_wait(Duration::from_secs(30))
    // Optional: wait longer each time the circuit opens again, capped at 5 minutes
    .open_wait_strategy(|fail_count: u32, open_wait: Duration| {
        open_wait
            .saturating_mul(2u32.saturating_pow(fail_count))
            .min(Duration::from_secs(300))
    })
    .build();
```

`Recloser::default()` uses the same settings, without wait strategy.

By default any `Err` is recorded as a failure. `call_with` takes an `ErrorPredicate`,
implemented for any `Fn(&E) -> bool`, to decide which errors count:

```rust
use recloser::{Error, Recloser};

let recloser = Recloser::default();

// Not recorded as a failure
let res = recloser.call_with(|_: &usize| false, || Err::<(), usize>(1));
assert!(matches!(res, Err(Error::Inner(1))));
```

## Async

```rust
use recloser::{AsyncRecloser, Error, Recloser};

async fn fetch() -> Result<String, std::io::Error> {
    Ok("data".to_owned())
}

async fn guarded_fetch(recloser: &AsyncRecloser) -> Result<String, Error<std::io::Error>> {
    recloser.call(fetch()).await
}

let recloser = AsyncRecloser::from(Recloser::default());
```

`AsyncRecloser` is cheap to clone and shares the state of the wrapped `Recloser`.

## Observability

With the `tracing` feature, a `Recloser` emits an event each time it enters or leaves a
state, with target `recloser::RECLOSER_EVENT`. An optional name identifies the circuit
breaker:

```rust,ignore
let recloser = Recloser::custom().name("payments").build();
```

Output of the [observability](./examples/observability.rs) example
(`cargo run --features tracing --example observability`):

```text
INFO recloser_event: name="payments" state="Closed" started_ts=1797782635
INFO recloser_event: name="payments" state="Closed" ended_ts=1797782638 duration_sec=3
INFO recloser_event: name="payments" state="Open" started_ts=1797782638
INFO recloser_event: name="payments" state="Open" ended_ts=1797782639 duration_sec=1
```

## Performance

Benchmarks for `Recloser` and `failsafe::CircuitBreaker`, with a workload where every call
is performed and recorded: 1 call in 5 fails, and an open circuit goes half-open on the
next call, so both circuit breakers keep cycling through their states.
- Single threaded workload: `Recloser` is about 1.6x slower (~50 ns per call)
- Multi threaded workload: `Recloser` is about 2.3x faster

```sh
recloser_simple         time:   [501.91 µs 503.45 µs 504.93 µs]
failsafe_simple         time:   [320.71 µs 322.60 µs 324.67 µs]
recloser_concurrent     time:   [5.5421 ms 5.6118 ms 5.6918 ms]
failsafe_concurrent     time:   [12.948 ms 13.023 ms 13.089 ms]
```

These benchmarks were run on an `Intel Core i5-8365U @ 8x 1.6GHz` CPU.
