//! The show's display clock made, and let go of, away from the show's
//! thread.
//!
//! Making one asks macOS about a screen and starts a display link on it;
//! letting one go stops the link. Those calls wait while the screens are
//! being changed — a display plugged in, a cable that comes and goes — for
//! as long as the change takes, and on the engine thread that wait was the
//! show's: 0.64 s without a frame, as a clock was made while an HDMI display
//! came up (Max5's Mac, 2026-11-16). So a thread of its own makes them: the
//! frame loop asks, goes on with the clock it has, and takes what was made
//! once it is there.

use std::sync::mpsc;

enum Job<A, C, M> {
    Make(A),
    LetGo(C),
    /// The maker is done with: what it made and nobody took comes back
    /// here, to be let go of on this thread too.
    End(mpsc::Receiver<M>),
}

/// Makes what is asked for (`A`) on a thread of its own, and gives back
/// what it made (`M`); lets go of clocks (`C`) there too.
pub(super) struct Maker<A, C, M> {
    /// `None` when there is no thread: nothing is made.
    jobs: Option<mpsc::Sender<Job<A, C, M>>>,
    made: mpsc::Receiver<M>,
    /// An ask is with the thread, not answered yet.
    asked: bool,
}

impl<A: Send + 'static, C: Send + 'static, M: Send + 'static> Maker<A, C, M> {
    /// `work` is run on the maker's thread, for each ask in turn: it makes
    /// what is asked for.
    pub fn new(work: impl Fn(A) -> M + Send + 'static) -> Self {
        let (jobs, asks) = mpsc::channel::<Job<A, C, M>>();
        let (answers, made) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("display-clock".into())
            .spawn(move || {
                for job in asks {
                    match job {
                        Job::Make(ask) => {
                            // Nobody to take it: what was made goes here.
                            if answers.send(work(ask)).is_err() {
                                break;
                            }
                        }
                        Job::LetGo(clock) => drop(clock),
                        Job::End(made) => {
                            drop(made);
                            break;
                        }
                    }
                }
            });
        let jobs = match spawned {
            Ok(_) => Some(jobs),
            Err(e) => {
                log::warn!("No thread to make the display clock on ({e}): frames follow the timer");
                None
            }
        };
        Self {
            jobs,
            made,
            asked: false,
        }
    }

    /// Ask for one to be made. `false` while the ask before is not answered
    /// yet — this one is not made, and is to be asked again.
    pub fn ask(&mut self, ask: A) -> bool {
        if self.asked {
            return false;
        }
        if let Some(jobs) = &self.jobs {
            self.asked = jobs.send(Job::Make(ask)).is_ok();
        }
        true
    }

    /// What was made for the last ask, once it has been.
    pub fn made(&mut self) -> Option<M> {
        match self.made.try_recv() {
            Ok(made) => {
                self.asked = false;
                Some(made)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            // The thread is gone: nothing more is made, and no ask waits.
            Err(mpsc::TryRecvError::Disconnected) => {
                self.asked = false;
                self.jobs = None;
                None
            }
        }
    }

    /// Let go of `clock` on the maker's thread — here, when there is none.
    pub fn let_go(&self, clock: C) {
        if let Some(jobs) = &self.jobs {
            // Given back in the error when the thread is gone, and let go
            // of here.
            let _ = jobs.send(Job::LetGo(clock));
        }
    }
}

impl<A, C, M> Drop for Maker<A, C, M> {
    /// What was made and not taken is let go of on the maker's thread, as
    /// everything else is: handed to it with the channel it came by, not
    /// dropped with this — on the thread that is quitting.
    fn drop(&mut self) {
        if let Some(jobs) = self.jobs.take() {
            let (_, none) = mpsc::channel();
            let made = std::mem::replace(&mut self.made, none);
            // (Back in the error, and let go of here, when the thread is
            // gone.)
            let _ = jobs.send(Job::End(made));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    /// Long enough for a loaded build machine; a test that waits this long
    /// has failed.
    const PATIENCE: Duration = Duration::from_secs(20);

    /// Says on which thread it was let go of.
    struct Clock(mpsc::Sender<ThreadId>);

    impl Drop for Clock {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    fn wait_for<A: Send + 'static, M: Send + 'static>(maker: &mut Maker<A, Clock, M>) -> M {
        let began = Instant::now();
        loop {
            if let Some(made) = maker.made() {
                return made;
            }
            assert!(began.elapsed() < PATIENCE, "never made");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A maker whose making waits to be let through, one ask at a time
    /// (`PATIENCE` at most, so that an ask which waited for the making
    /// would come back, late, rather than never).
    fn held() -> (Maker<u32, Clock, (u32, ThreadId)>, mpsc::Sender<()>) {
        let (let_through, gate) = mpsc::channel::<()>();
        let maker = Maker::new(move |ask| {
            let _ = gate.recv_timeout(PATIENCE);
            (ask, std::thread::current().id())
        });
        (maker, let_through)
    }

    /// One that takes its time to make — macOS, while the screens change —
    /// does not hold the thread that asks: the ask comes back while the
    /// making is still held, and it is made on another thread.
    #[test]
    fn a_clock_slow_to_make_does_not_hold_the_one_asking() {
        let (mut maker, let_through) = held();
        assert!(maker.ask(1));
        assert!(maker.made().is_none(), "the ask waited for the making");
        let_through.send(()).unwrap();
        let (ask, on) = wait_for(&mut maker);
        assert_eq!(ask, 1);
        assert_ne!(on, std::thread::current().id(), "made on the thread asking");
    }

    /// One ask at a time: the next is not taken until the one before is
    /// answered, and then is.
    #[test]
    fn an_ask_waits_for_the_one_before_to_be_answered() {
        let (mut maker, let_through) = held();
        assert!(maker.ask(1));
        assert!(!maker.ask(2), "taken beside the one before");
        let_through.send(()).unwrap();
        assert_eq!(wait_for(&mut maker).0, 1);
        assert!(maker.ask(3));
        let_through.send(()).unwrap();
        assert_eq!(wait_for(&mut maker).0, 3, "the ask refused was made after all");
    }

    /// A clock is let go of on the maker's thread, not on the one that had
    /// it: stopping its link can wait as making it can.
    #[test]
    fn a_clock_is_let_go_of_on_the_makers_thread() {
        let maker: Maker<(), Clock, ()> = Maker::new(|()| {});
        let (said, where_) = mpsc::channel();
        maker.let_go(Clock(said));
        let on = where_.recv_timeout(PATIENCE).expect("let go of");
        assert_ne!(on, std::thread::current().id());
    }

    /// What was made and never taken — the show quit meanwhile — is let go
    /// of on the maker's thread too, not on the one quitting.
    #[test]
    fn what_was_made_and_not_taken_is_let_go_of_on_the_makers_thread() {
        let (said, where_) = mpsc::channel();
        let made = said.clone();
        let mut maker: Maker<(), Clock, Clock> = Maker::new(move |()| Clock(made.clone()));
        assert!(maker.ask(()));
        // Jobs are done in turn: once this one is let go of, the clock
        // asked for before it has been made and waits to be taken.
        maker.let_go(Clock(said));
        let worker = where_.recv_timeout(PATIENCE).expect("let go of");
        assert_ne!(worker, std::thread::current().id());
        drop(maker);
        let on = where_.recv_timeout(PATIENCE).expect("the one made, let go of");
        assert_eq!(on, worker, "let go of on the thread that dropped the maker");
    }

    /// The maker's thread gone (what makes them panicked): asking neither
    /// waits nor is refused for ever, and a clock is let go of where it is.
    #[test]
    fn with_its_thread_gone_nothing_waits() {
        // (Unwound without the panic's message, which would read as a
        // failure in the test log.)
        let mut maker: Maker<(), Clock, ()> =
            Maker::new(|()| std::panic::resume_unwind(Box::new(())));
        assert!(maker.ask(()));
        let began = Instant::now();
        while maker.jobs.is_some() {
            assert!(maker.made().is_none());
            assert!(began.elapsed() < PATIENCE, "never seen gone");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(maker.ask(()), "held by the ask that was lost");
        assert!(maker.ask(()));
        let (said, where_) = mpsc::channel();
        maker.let_go(Clock(said));
        assert_eq!(where_.try_recv().ok(), Some(std::thread::current().id()));
    }
}
