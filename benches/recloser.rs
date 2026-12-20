//! Compares recloser with failsafe, single-threaded and across all CPUs.

use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, criterion_group, criterion_main};
use rayon::prelude::*;

use failsafe::{CircuitBreaker, Config, backoff, failure_policy};
use recloser::Recloser;

const ITER_C: u64 = 10_000;

/// Zero so that an open circuit goes half-open on the next call. With a real wait, the
/// circuit trips within a few calls and the rest of the run only measures rejections.
const OPEN_WAIT: Duration = Duration::ZERO;

fn concurrent_iters() -> u64 {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let cpus = u64::try_from(cpus).unwrap_or(1);
    ITER_C.saturating_mul(cpus)
}

fn dangerous_call(n: u64) -> Result<u64, u64> {
    if n.is_multiple_of(5) {
        black_box(Err(n))
    } else {
        black_box(Ok(n))
    }
}

fn make_recloser() -> Recloser {
    Recloser::custom()
        .error_rate(0.01)
        .closed_len(10)
        .half_open_len(5)
        .open_wait(OPEN_WAIT)
        .build()
}

fn make_recloser_with_strategy() -> Recloser {
    Recloser::custom()
        .error_rate(0.01)
        .closed_len(10)
        .half_open_len(5)
        .open_wait(OPEN_WAIT)
        .open_wait_strategy(|_, open_wait| open_wait)
        .build()
}

fn make_failsafe() -> impl CircuitBreaker {
    let backoff = backoff::constant(OPEN_WAIT);
    let policy = failure_policy::consecutive_failures(1, backoff);
    Config::new().failure_policy(policy).build()
}

fn recloser_simple() {
    let recloser = make_recloser();

    (0..ITER_C).for_each(|i| {
        match recloser.call(|| dangerous_call(i)) {
            Ok(_) => {}
            Err(recloser::Error::Inner(_)) => {}
            Err(_) => {}
        };
    });
}

fn recloser_simple_with_strategy() {
    let recloser = make_recloser_with_strategy();

    (0..ITER_C).for_each(|i| {
        match recloser.call(|| dangerous_call(i)) {
            Ok(_) => {}
            Err(recloser::Error::Inner(_)) => {}
            Err(_) => {}
        };
    });
}

fn failsafe_simple() {
    let circuit_breaker = make_failsafe();

    (0..ITER_C).for_each(|i| {
        match circuit_breaker.call(|| dangerous_call(i)) {
            Ok(_) => {}
            Err(failsafe::Error::Inner(_)) => {}
            Err(_) => {}
        };
    });
}

fn recloser_concurrent() {
    let recloser = make_recloser();

    (0..concurrent_iters()).into_par_iter().for_each(|i| {
        match recloser.call(|| dangerous_call(i)) {
            Ok(_) => {}
            Err(recloser::Error::Inner(_)) => {}
            Err(_) => {}
        };
    });
}

fn recloser_concurrent_with_strategy() {
    let recloser = make_recloser_with_strategy();

    (0..concurrent_iters()).into_par_iter().for_each(|i| {
        match recloser.call(|| dangerous_call(i)) {
            Ok(_) => {}
            Err(recloser::Error::Inner(_)) => {}
            Err(_) => {}
        };
    });
}

fn failsafe_concurrent() {
    let circuit_breaker = make_failsafe();

    (0..concurrent_iters()).into_par_iter().for_each(|i| {
        match circuit_breaker.call(|| dangerous_call(i)) {
            Ok(_) => {}
            Err(failsafe::Error::Inner(_)) => {}
            Err(_) => {}
        };
    });
}

fn criterion_benchmark(c: &mut Criterion) {
    c.bench_function("recloser_simple", |b| b.iter(recloser_simple));
    c.bench_function("failsafe_simple", |b| b.iter(failsafe_simple));
    c.bench_function("recloser_concurrent", |b| b.iter(recloser_concurrent));
    c.bench_function("failsafe_concurrent", |b| b.iter(failsafe_concurrent));
    c.bench_function("recloser_simple_with_strategy", |b| {
        b.iter(recloser_simple_with_strategy)
    });
    c.bench_function("recloser_concurrent_with_strategy", |b| {
        b.iter(recloser_concurrent_with_strategy)
    });
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
