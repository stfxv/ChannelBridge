//! Single-attempt ownership and permanent failure for callback-owned DSP.
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy)]
#[repr(u8)]
enum State {
    Idle = 0,
    Running = 1,
    Failed = 2,
}

#[derive(Default)]
pub(crate) struct CallbackGate(AtomicU8);

impl CallbackGate {
    #[must_use]
    pub(crate) fn try_enter(&self) -> Option<Invocation<'_>> {
        self.0
            .compare_exchange(
                State::Idle as u8,
                State::Running as u8,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(Invocation {
            state: &self.0,
            next: State::Idle,
        })
    }

    #[must_use]
    pub(crate) fn failed(&self) -> bool {
        self.0.load(Ordering::Acquire) == State::Failed as u8
    }
}

pub(crate) struct Invocation<'gate> {
    state: &'gate AtomicU8,
    next: State,
}

impl Invocation<'_> {
    pub(crate) fn mark_failed(&mut self) {
        self.next = State::Failed;
    }
}

impl Drop for Invocation<'_> {
    fn drop(&mut self) {
        self.state.store(self.next as u8, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::CallbackGate;

    #[test]
    fn busy_and_failed_callbacks_cannot_acquire_the_processor() {
        let gate = CallbackGate::default();
        let first = gate.try_enter().expect("a new gate admits one callback");
        assert!(gate.try_enter().is_none());
        assert!(gate.try_enter().is_none());
        drop(first);

        let mut next = gate
            .try_enter()
            .expect("a successful callback releases the processor");
        next.mark_failed();
        drop(next);
        assert!(gate.failed());
        assert!(gate.try_enter().is_none());
        assert!(gate.try_enter().is_none());
    }
}
