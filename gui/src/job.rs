//! Work done away from the screen, so the window never stops answering.

use std::{
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

/// Work that takes less than this is waited for, so a quick answer appears
/// in the same frame as the request instead of flashing a progress message.
const QUICK: Duration = Duration::from_millis(100);

pub struct Job<T> {
    receiver: mpsc::Receiver<T>,
    started: Instant,
    waited: bool,
}

pub enum Poll<T> {
    Done(T),
    Running,
    /// The thread ended without an answer.
    Died,
}

impl<T: Send + 'static> Job<T> {
    /// Runs `work` in another thread and repaints the window when it ends.
    pub fn start(ctx: &egui::Context, work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let answer = work();
            // Nobody waits for the answer when the window has closed.
            let _ = sender.send(answer);
            ctx.request_repaint();
        });
        Job {
            receiver,
            started: Instant::now(),
            waited: false,
        }
    }

    /// The answer, if the work has ended. The first call gives it a moment.
    pub fn poll(&mut self) -> Poll<T> {
        let wait = if std::mem::replace(&mut self.waited, true) {
            Duration::ZERO
        } else {
            QUICK
        };
        match self.receiver.recv_timeout(wait) {
            Ok(answer) => Poll::Done(answer),
            Err(RecvTimeoutError::Timeout) => Poll::Running,
            Err(RecvTimeoutError::Disconnected) => Poll::Died,
        }
    }

    /// Never waits, for work that a person does, such as choosing a file.
    pub fn poll_now(&mut self) -> Poll<T> {
        self.waited = true;
        self.poll()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_work_is_done_at_the_first_look() {
        let mut job = Job::start(&egui::Context::default(), || 7);
        assert!(matches!(job.poll(), Poll::Done(7)));
    }

    #[test]
    fn slow_work_does_not_hold_the_window() {
        let (go, wait) = mpsc::channel::<()>();
        let mut job = Job::start(&egui::Context::default(), move || wait.recv().is_ok());
        assert!(matches!(job.poll(), Poll::Running));
        let start = Instant::now();
        assert!(matches!(job.poll(), Poll::Running));
        assert!(start.elapsed() < QUICK, "only the first look waits");
        go.send(()).unwrap();
        let answer = job.receiver.recv().unwrap();
        assert!(answer);
    }

    #[test]
    fn work_that_dies_is_noticed() {
        let mut job: Job<()> = Job::start(&egui::Context::default(), || {
            // Ends the thread as a panic would, without the noise.
            std::panic::resume_unwind(Box::new(()))
        });
        assert!(matches!(job.poll(), Poll::Died));
    }
}
