//! Shared retry loop for the updater's network operations (component
//! downloads in `download.rs` and version fetches in `version.rs`): ONE
//! place owns the attempt counting, the retry delay and the cancel
//! discipline. Cancel is checked before every attempt AND during every
//! sleep slice (100 ms), so a cancel takes effect almost immediately
//! instead of after the full delay (plan Area 3: `version.rs` gained
//! cancel-honouring sleeps; `download.rs` already had them).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Why a [`retry_with_cancel`] loop ended without a successful attempt.
#[derive(Debug)]
pub enum RetryError<E> {
    /// `cancel` was set – before an attempt or during the retry sleep.
    Cancelled,
    /// The LAST attempt failed; carries its error.
    Failed(E),
}

/// Run `f` up to `attempts` times. The 1-based attempt number is passed
/// to `f`; `on_retry(&err, attempt)` runs before every retry sleep –
/// that is where the callers keep their per-attempt log lines, so the
/// log output stays byte-identical to the hand-rolled loops.
///
/// Between attempts sleeps `delay` in 100 ms slices, checking `cancel`
/// every slice. Returns the first `Ok`, `Err(RetryError::Cancelled)` on
/// cancel, or `Err(RetryError::Failed(last_err))`.
///
/// `attempts = 0` is clamped to ONE attempt (plan item B16): the old
/// code fell out of the empty loop into `unreachable!()` – a panic with
/// no diagnosis. Callers pass literals (2/3) today; a future computed
/// counter now degrades to a single failing attempt reported as `Failed`
/// instead of panicking the updater.
pub fn retry_with_cancel<T, E>(
    attempts: u32,
    delay: Duration,
    cancel: &AtomicBool,
    mut f: impl FnMut(u32) -> Result<T, E>,
    mut on_retry: impl FnMut(&E, u32),
) -> Result<T, RetryError<E>> {
    let attempts = attempts.max(1);
    for attempt in 1..=attempts {
        if cancel.load(Ordering::SeqCst) {
            return Err(RetryError::Cancelled);
        }
        match f(attempt) {
            Ok(v) => return Ok(v),
            Err(e) if attempt < attempts => {
                on_retry(&e, attempt);
                // Sleep in small slices so the cancel flag takes effect
                // immediately (the discipline the old download.rs loop
                // used; version.rs now shares it).
                let deadline = Instant::now() + delay;
                while Instant::now() < deadline {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(RetryError::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => return Err(RetryError::Failed(e)),
        }
    }
    // Unreachable: `attempts >= 1` (clamped above), so the last iteration
    // always returns (Ok or Failed).
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn retry_succeeds_on_first_attempt() {
        let cancel = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let out: Result<u32, RetryError<String>> = retry_with_cancel(
            3,
            Duration::from_millis(1),
            &cancel,
            |a| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(a)
            },
            |_, _| panic!("on_retry must not fire on success"),
        );
        assert_eq!(out.unwrap(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_retries_until_success() {
        let cancel = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let out: Result<&'static str, RetryError<String>> = retry_with_cancel(
            3,
            Duration::from_millis(1),
            &cancel,
            |_| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n < 3 {
                    Err(format!("fail {n}"))
                } else {
                    Ok("done")
                }
            },
            |_, _| {},
        );
        assert_eq!(out.unwrap(), "done");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn retry_returns_last_error_as_failed() {
        let cancel = AtomicBool::new(false);
        let retries = AtomicUsize::new(0);
        let out: Result<(), RetryError<String>> = retry_with_cancel(
            2,
            Duration::from_millis(1),
            &cancel,
            |_| Err("boom".to_string()),
            |e, attempt| {
                assert_eq!(e, "boom");
                assert_eq!(attempt, 1); // hook fires between attempts only
                retries.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert!(matches!(out, Err(RetryError::Failed(_))));
        assert_eq!(retries.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_zero_attempts_runs_one_and_reports_failed() {
        // Plan item B16: attempts = 0 is clamped to ONE attempt – its
        // error comes back as Failed, never a panic (the old code fell
        // out of the empty loop into unreachable!()).
        let cancel = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let out: Result<(), RetryError<String>> = retry_with_cancel(
            0,
            Duration::from_millis(1),
            &cancel,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("boom".to_string())
            },
            |_, _| panic!("on_retry must not fire with a single attempt"),
        );
        assert!(matches!(out, Err(RetryError::Failed(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_cancel_before_first_attempt() {
        let cancel = AtomicBool::new(true);
        let calls = AtomicUsize::new(0);
        let out: Result<(), RetryError<String>> = retry_with_cancel(
            3,
            Duration::from_millis(1),
            &cancel,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, _| {},
        );
        assert!(matches!(out, Err(RetryError::Cancelled)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn retry_cancel_during_sleep_is_prompt() {
        // The cancel lands while the first retry sleep runs: the loop must
        // notice it within ~100 ms instead of sleeping the full delay –
        // this is the behaviour `version.rs` gained (plan Area 3).
        let cancel = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            setter.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        let out: Result<(), RetryError<String>> = retry_with_cancel(
            3,
            Duration::from_secs(30),
            &cancel,
            |_| Err("x".to_string()),
            |_, _| {},
        );
        assert!(matches!(out, Err(RetryError::Cancelled)));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancel during the retry sleep was not honoured promptly"
        );
    }
}
