include!("../support/process.rs");

pub(super) trait BoundedCommand {
    fn bounded_output(&mut self) -> Output;
}

impl BoundedCommand for Command {
    fn bounded_output(&mut self) -> Output {
        Process::spawn(self).finish(Duration::from_secs(60))
    }
}

impl Process {
    pub(super) fn spawn(command: &mut Command) -> Self {
        Self::start(command, true)
    }

    #[cfg(all(unix, feature = "delivery"))]
    pub(super) fn wait_until_ready(&mut self, ready: &std::path::Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !ready.is_file() {
            assert!(
                self.child().try_wait().unwrap().is_none(),
                "child exited before readiness"
            );
            self.poll(deadline, "helper readiness");
        }
    }

    #[cfg(all(unix, feature = "delivery"))]
    pub(super) fn terminate_when_ready(&mut self, ready: &std::path::Path, timeout: Duration) {
        self.wait_until_ready(ready, timeout);
        // SAFETY: this guard owns the unreaped child, so its PID cannot be reused.
        assert_eq!(
            unsafe { libc::kill(self.child().id() as libc::pid_t, libc::SIGTERM) },
            0
        );
    }
}
