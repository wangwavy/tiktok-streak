//! Ctrl-C, SIGTERM and a closed terminal.

/// Persistent listener for Ctrl-C, SIGTERM and a closed terminal, created once per command so that
/// no signal is lost between selects.
pub struct ShutdownSignal {
    #[cfg(unix)]
    pub signals: Vec<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    pub events: WindowsEvents,
}

/// Windows ends the program a few seconds after the last three, which is enough to close the browser.
#[cfg(windows)]
pub struct WindowsEvents {
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    close: Option<tokio::signal::windows::CtrlClose>,
    log_off: Option<tokio::signal::windows::CtrlLogoff>,
    shutdown: Option<tokio::signal::windows::CtrlShutdown>,
}

/// Whether this was started with `nohup`, which has to keep working.
#[cfg(unix)]
pub fn hangup_is_ignored() -> bool {
    static IGNORED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IGNORED.get_or_init(|| {
        const SIGHUP: i32 = 1;
        const SIG_IGN: usize = 1;
        unsafe extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        unsafe {
            let before = signal(SIGHUP, SIG_IGN);
            signal(SIGHUP, before);
            before == SIG_IGN
        }
    })
}

impl ShutdownSignal {
    pub fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut kinds = vec![SignalKind::interrupt(), SignalKind::terminate()];
            if !hangup_is_ignored() {
                kinds.push(SignalKind::hangup());
            }
            Self {
                signals: kinds.into_iter().filter_map(|k| signal(k).ok()).collect(),
            }
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows;
            Self {
                events: WindowsEvents {
                    ctrl_c: windows::ctrl_c().ok(),
                    close: windows::ctrl_close().ok(),
                    log_off: windows::ctrl_logoff().ok(),
                    shutdown: windows::ctrl_shutdown().ok(),
                },
            }
        }
    }

    /// Discards any signals queued while a child process (e.g. an interactive editor) owned the terminal.
    pub fn drain(&mut self) {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        #[cfg(unix)]
        for s in &mut self.signals {
            while matches!(s.poll_recv(&mut cx), std::task::Poll::Ready(Some(()))) {}
        }
        #[cfg(windows)]
        {
            let events = &mut self.events;
            if let Some(e) = events.ctrl_c.as_mut() {
                while matches!(e.poll_recv(&mut cx), std::task::Poll::Ready(Some(()))) {}
            }
            if let Some(e) = events.close.as_mut() {
                while matches!(e.poll_recv(&mut cx), std::task::Poll::Ready(Some(()))) {}
            }
            if let Some(e) = events.log_off.as_mut() {
                while matches!(e.poll_recv(&mut cx), std::task::Poll::Ready(Some(()))) {}
            }
            if let Some(e) = events.shutdown.as_mut() {
                while matches!(e.poll_recv(&mut cx), std::task::Poll::Ready(Some(()))) {}
            }
        }
    }

    pub async fn wait(&mut self) {
        #[cfg(unix)]
        {
            std::future::poll_fn(|cx| {
                let received = |s: &mut tokio::signal::unix::Signal| {
                    matches!(s.poll_recv(cx), std::task::Poll::Ready(Some(())))
                };
                if self.signals.iter_mut().any(received) {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            })
            .await;
        }
        #[cfg(windows)]
        {
            let events = &mut self.events;
            std::future::poll_fn(|cx| {
                let received =
                    events.ctrl_c.as_mut().is_some_and(|e| {
                        matches!(e.poll_recv(cx), std::task::Poll::Ready(Some(())))
                    }) || events.close.as_mut().is_some_and(|e| {
                        matches!(e.poll_recv(cx), std::task::Poll::Ready(Some(())))
                    }) || events.log_off.as_mut().is_some_and(|e| {
                        matches!(e.poll_recv(cx), std::task::Poll::Ready(Some(())))
                    }) || events.shutdown.as_mut().is_some_and(|e| {
                        matches!(e.poll_recv(cx), std::task::Poll::Ready(Some(())))
                    });
                if received {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            })
            .await;
        }
    }
}
