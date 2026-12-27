use std::{sync::mpsc, thread, time::Duration};

/// Independent of the UI event loop, including backend startup and shutdown.
pub struct Watchdog(mpsc::Sender<()>, thread::JoinHandle<()>);

impl Watchdog {
    pub fn start(label: &'static str, limit: Duration) -> Self {
        let (done, wait) = mpsc::channel();
        let thread = thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(limit) {
                eprintln!("{label}: deadline exceeded after {limit:?}");
                std::process::abort();
            }
        });
        Self(done, thread)
    }

    pub fn stop(self) {
        self.0.send(()).expect("signal suite completion");
        self.1.join().expect("join watchdog");
    }
}
