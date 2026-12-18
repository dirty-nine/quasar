//! Cooperative cancellation.
//!
//! A [`CancelToken`] is a cheap, clonable flag. [`with_token`] makes a token
//! the *ambient* token of the current thread for the duration of a closure,
//! so code deep inside the pipeline and the adapters (in particular
//! [`crate::tool::Tool::run`]) can see it without any signature changes:
//! a running sidecar is killed as soon as the ambient token is cancelled and
//! the call returns [`crate::Error::Cancelled`].

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A shared cancel flag. Clones share the same flag.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    /// Sets the flag. Idempotent; cannot be undone.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

thread_local! {
    static CURRENT: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

/// Restores the previous ambient token, also when `f` panics.
struct Restore(Option<CancelToken>);

impl Drop for Restore {
    fn drop(&mut self) {
        let prev = self.0.take();
        CURRENT.with(|c| *c.borrow_mut() = prev);
    }
}

/// Runs `f` with `token` as this thread's ambient token. Nests: the previous
/// token is restored afterwards (also on panic).
pub fn with_token<R>(token: &CancelToken, f: impl FnOnce() -> R) -> R {
    let prev = CURRENT.with(|c| c.borrow_mut().replace(token.clone()));
    let _restore = Restore(prev);
    f()
}

/// The ambient token of this thread, if any.
pub fn current() -> Option<CancelToken> {
    CURRENT.with(|c| c.borrow().clone())
}

/// True when this thread has an ambient token and it is cancelled.
pub fn is_cancelled() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|t| t.is_cancelled()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_flag() {
        let a = CancelToken::new();
        let b = a.clone();
        assert!(!b.is_cancelled());
        a.cancel();
        assert!(b.is_cancelled());
    }

    #[test]
    fn ambient_token_is_scoped_and_nests() {
        assert!(current().is_none());
        let outer = CancelToken::new();
        let inner = CancelToken::new();
        inner.cancel();
        with_token(&outer, || {
            assert!(!is_cancelled());
            with_token(&inner, || assert!(is_cancelled()));
            assert!(!is_cancelled());
            outer.cancel();
            assert!(is_cancelled());
        });
        assert!(current().is_none());
        assert!(!is_cancelled());
    }

    #[test]
    fn ambient_token_restored_after_panic() {
        let t = CancelToken::new();
        let r = std::panic::catch_unwind(|| with_token(&t, || panic!("x")));
        assert!(r.is_err());
        assert!(current().is_none());
    }

    #[test]
    fn ambient_token_is_per_thread() {
        let t = CancelToken::new();
        t.cancel();
        with_token(&t, || {
            assert!(std::thread::spawn(|| !is_cancelled() && current().is_none()).join().unwrap());
        });
    }
}
