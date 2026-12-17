//! Sleeping until there is something to do, without polling.
//!
//! The UI wakes up for: a key (or any terminal input), a change of the
//! terminal size, another process committing to the database (inotify), a
//! message from a worker thread ([`Waker`]), and the next moment the screen
//! or the notifications need to change (a timer on the wall clock, so that a
//! suspended computer does not sleep through it). With none of these, the
//! process does not run at all.

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use nix::sys::time::{TimeSpec, TimeValLike};
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;

/// Makes [`Waiter::wait`] return, from any thread.
#[derive(Clone)]
pub struct Waker(Arc<UnixStream>);

impl Waker {
    pub fn wake(&self) {
        // Full means it will wake up anyway.
        let _ = (&*self.0).write(&[1]);
    }
}

pub struct Waiter {
    woken: UnixStream,
    /// None if the system refuses: the database is then looked at every second.
    inotify: Option<Inotify>,
    timer: TimerFd,
    /// The terminal (none: tests, without one).
    terminal: Option<OwnedFd>,
}

fn drain(mut from: impl Read) {
    let mut buf = [0u8; 64];
    while matches!(from.read(&mut buf), Ok(n) if n > 0) {}
}

impl Waiter {
    /// `watch`: the directory of the database.
    pub fn new(watch: &Path) -> Result<(Waiter, Waker)> {
        let (woken, waker) = UnixStream::pair()?;
        woken.set_nonblocking(true)?;
        waker.set_nonblocking(true)?;
        // The terminal size changed: crossterm hears of it by itself, but not us.
        signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, waker.try_clone()?)
            .context("watching the terminal size")?;
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .and_then(|i| {
                let events = AddWatchFlags::IN_MODIFY
                    | AddWatchFlags::IN_CLOSE_WRITE
                    | AddWatchFlags::IN_CREATE
                    | AddWatchFlags::IN_MOVED_TO;
                i.add_watch(watch, events).map(|_| i)
            })
            .ok();
        let timer = TimerFd::new(
            ClockId::CLOCK_REALTIME,
            TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
        )?;
        // As crossterm does: standard input, or else the terminal of the process.
        let terminal = if std::io::stdin().is_terminal() {
            std::io::stdin().as_fd().try_clone_to_owned().ok()
        } else {
            std::fs::File::open("/dev/tty").ok().map(OwnedFd::from)
        };
        Ok((
            Waiter {
                woken,
                inotify,
                timer,
                terminal,
            },
            Waker(Arc::new(waker)),
        ))
    }

    /// Return when there is input, or a wake-up, or a change in the database
    /// directory, or at `deadline` (Unix ms) if there is one: whichever comes
    /// first. Spurious returns are possible.
    pub fn wait(&mut self, deadline: Option<i64>) -> Result<()> {
        match deadline {
            // An absolute time; zero would disarm the timer
            Some(ms) => self.timer.set(
                Expiration::OneShot(TimeSpec::milliseconds(ms.max(1))),
                TimerSetTimeFlags::TFD_TIMER_ABSTIME,
            )?,
            None => self.timer.unset()?,
        }
        let input = PollFlags::POLLIN;
        let mut fds = vec![
            PollFd::new(self.woken.as_fd(), input),
            PollFd::new(self.timer.as_fd(), input),
        ];
        if let Some(i) = &self.inotify {
            fds.push(PollFd::new(i.as_fd(), input));
        }
        if let Some(t) = &self.terminal {
            fds.push(PollFd::new(t.as_fd(), input));
        }
        let timeout = if self.inotify.is_some() {
            PollTimeout::NONE
        } else {
            PollTimeout::from(1000u16)
        };
        match poll(&mut fds, timeout) {
            // a signal: the size changed, probably
            Err(Errno::EINTR) => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let gone = PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL;
        if fds
            .last()
            .is_some_and(|f| self.terminal.is_some() && f.revents().is_some_and(|r| r.intersects(gone)))
        {
            bail!("the terminal is gone");
        }
        drain(&self.woken);
        let _ = self.timer.wait();
        if let Some(i) = &self.inotify {
            let _ = i.read_events();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    /// How long `wait` sleeps, while `during` runs in another thread.
    fn slept(waiter: &mut Waiter, deadline: Option<i64>, during: impl FnOnce() + Send) -> Duration {
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                during();
            });
            let start = Instant::now();
            waiter.wait(deadline).unwrap();
            start.elapsed()
        })
    }

    #[test]
    fn sleeps_until_something_happens() {
        let dir = tempfile::tempdir().unwrap();
        let (mut waiter, waker) = Waiter::new(dir.path()).unwrap();
        assert!(waiter.inotify.is_some());
        let nothing = || {};
        let late = Duration::from_millis(100);

        // The deadline is when it returns, and nothing wakes it before.
        let t = Instant::now();
        waiter.wait(Some(now_ms() + 100)).unwrap();
        assert!((late * 9 / 10..late * 3).contains(&t.elapsed()), "{:?}", t.elapsed());
        // Only once: the timer is not armed any more.
        assert!(slept(&mut waiter, Some(now_ms() + 400), nothing) > Duration::from_millis(350));
        // A deadline in the past does not sleep.
        let t = Instant::now();
        waiter.wait(Some(now_ms() - 5000)).unwrap();
        assert!(t.elapsed() < late);

        // A thread, a change in the directory: well before the deadline.
        let early = |d: Duration| d >= Duration::from_millis(140) && d < Duration::from_millis(1500);
        assert!(early(slept(&mut waiter, Some(now_ms() + 60_000), || waker.wake())));
        assert!(early(slept(&mut waiter, None, || {
            std::fs::write(dir.path().join("cpasfait.db-wal"), "x").unwrap()
        })));
        // and what woke it is gone (a write is several events: let them pass)
        waiter.wait(Some(now_ms() + 50)).unwrap();
        waiter.wait(Some(now_ms() + 50)).unwrap();
        assert!(slept(&mut waiter, Some(now_ms() + 300), nothing) > Duration::from_millis(250));
    }
}
