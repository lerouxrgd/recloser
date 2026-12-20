# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.6.0] - 2026-12-20

### Changed

- Recording a call result is lock-free instead of taking a spinlock: much faster with
  concurrent calls, slightly slower single-threaded.

## [1.5.1] - 2026-12-20

### Changed

- Development dependencies only, the dependencies of the library are unchanged:
  - Replace `async-std`, which is discontinued, with `smol` in tests.
  - Remove `doc-comment`, the README doctests already run through `include_str!`.
  - Remove `num_cpus` in benchmarks, in favor of `std::thread::available_parallelism`.
- Commit `Cargo.lock`.

## [1.5.0] - 2026-12-20

### Added

- `RecloserFuture` implements `Debug`.
- Minimum supported Rust version declared as 1.87 (`rust-version`).
- docs.rs documentation is built with all features, so `RecloserBuilder::name` is shown.
- Documentation for all public items, including a capped exponential backoff example for
  `WaitStrategy`.

### Changed

- `RecloserBuilder::build` panics if `closed_len` or `half_open_len` is 0. Previously the
  first call panicked while holding the ring buffer spinlock, deadlocking other callers.
- An open wait too large to be represented as an `Instant` (e.g. a `WaitStrategy` returning
  `Duration::MAX`) keeps the circuit open forever, instead of panicking inside `call`.
- An epoch guard is no longer pinned while the wrapped function or future runs, so a long
  call no longer delays memory reclamation for the whole process.
- Benchmarks perform and record every call, instead of mostly measuring rejections, and the
  README performance comparison with failsafe is corrected accordingly.

### Fixed

- Memory leak: every state transition leaked the previous state, and dropping a `Recloser`
  leaked its current state ([#15]).
- With the `tracing` feature, the state duration no longer underflows if the system clock
  goes backwards.

## [1.4.0] - 2026-06-20

### Added

- `RecloserBuilder::name`, an optional name included on tracing events ([#12]).

## [1.3.1] - 2025-11-30

### Fixed

- A success that fills the closed state ring buffer now trips the circuit when the failure
  rate is above the threshold. Previously only failures were checked ([#10]).

## [1.3.0] - 2025-11-01

### Added

- `RecloserBuilder::open_wait_strategy` and the `WaitStrategy` trait, to compute how long
  the circuit stays open each time it goes from half-open back to open ([#9]).

## [1.2.0] - 2025-08-19

### Added

- Optional `tracing` feature, emitting events on state transitions (target
  `RECLOSER_EVENT`), with an `observability` example.
- `RecloserBuilder::error_rate_closed` and `RecloserBuilder::error_rate_half_open`, to set
  different failure rate thresholds for the closed and half-open states.
- `impl From<Recloser> for AsyncRecloser`.

### Changed

- Rust edition 2024.

## [1.1.1] - 2024-02-11

### Changed

- Depend on `crossbeam-epoch` instead of the whole `crossbeam` crate.
- Lighter atomic orderings and a simpler spinlock in the ring buffer.

## [1.1.0] - 2022-07-27

### Added

- `AsyncRecloser` implements `Clone` ([#2]).

### Changed

- Rust edition 2021.
- Update `crossbeam` to 0.8 and `pin-project` to 1.

## [1.0.0] - 2021-08-10

### Changed

- Replace the deprecated `compare_and_swap` with `compare_exchange_weak` (requires Rust 1.50).
- Crate documentation is generated from the README.

## [0.3.0] - 2020-09-22

### Changed

- `AsyncRecloser` and `RecloserFuture` are exported at the crate root.

### Removed

- The public `recloser::r#async` module, use `recloser::{AsyncRecloser, RecloserFuture}`
  instead.

## [0.2.0] - 2019-11-20

### Changed

- `AsyncRecloser` works with `std::future::Future` instead of futures 0.1.

## [0.1.0] - 2019-07-04

### Added

- Initial release: `Recloser` circuit breaker with ring buffers for the closed and half-open
  states, configurable with `RecloserBuilder`, and an `AsyncRecloser` wrapper for futures.

[Unreleased]: https://github.com/lerouxrgd/recloser/compare/1.6.0...HEAD
[1.6.0]: https://github.com/lerouxrgd/recloser/compare/1.5.1...1.6.0
[1.5.1]: https://github.com/lerouxrgd/recloser/compare/1.5.0...1.5.1
[1.5.0]: https://github.com/lerouxrgd/recloser/compare/1.4.0...1.5.0
[1.4.0]: https://github.com/lerouxrgd/recloser/compare/1.3.1...1.4.0
[1.3.1]: https://github.com/lerouxrgd/recloser/compare/1.3.0...1.3.1
[1.3.0]: https://github.com/lerouxrgd/recloser/compare/1.2.0...1.3.0
[1.2.0]: https://github.com/lerouxrgd/recloser/compare/1.1.1...1.2.0
[1.1.1]: https://github.com/lerouxrgd/recloser/compare/1.1.0...1.1.1
[1.1.0]: https://github.com/lerouxrgd/recloser/compare/1.0.0...1.1.0
[1.0.0]: https://github.com/lerouxrgd/recloser/compare/0.3.0...1.0.0
[0.3.0]: https://github.com/lerouxrgd/recloser/compare/0.2.0...0.3.0
[0.2.0]: https://github.com/lerouxrgd/recloser/compare/0.1.0...0.2.0
[0.1.0]: https://github.com/lerouxrgd/recloser/releases/tag/0.1.0

[#2]: https://github.com/lerouxrgd/recloser/issues/2
[#9]: https://github.com/lerouxrgd/recloser/pull/9
[#10]: https://github.com/lerouxrgd/recloser/pull/10
[#12]: https://github.com/lerouxrgd/recloser/pull/12
[#15]: https://github.com/lerouxrgd/recloser/pull/15
