# RFC: offer a readiness source for child exit

## Summary

Give a session a second readiness source for the direct child's exit, so a
poll loop can wait on it the way it waits on I/O instead of waking on a
timer. `Session::exit_source()` returns a value describing how to wait for
the child to be reaped -- a `pidfd` where the kernel has one -- for a loop
that registers fds, and `ExitSource::poll_timeout()` gives the bound a loop
should use where it does not. Neither changes `interests()`, which stays
about I/O, nor changes that `try_wait()` is what records the exit.

## Motivation

Today `interests()` covers reading and writing only. A session that has
reached `SessionStatus::Eof` has nothing left to read, so with nothing queued
to write `interests()` is empty while the child may still be unreaped, and
the fd never wakes a poll when the child exits. Observed as feedback in
[20261221-feedback-191859](../closed/20261221-feedback-191859.md): a child
exited, the session went to `Eof`, `interests()` was empty, the loop blocked
on `-1`, and the session sat in `Eof` with an unreaped zombie until something
else woke the loop. The docs now say to bound the timeout, and both examples
poll the child every 50 ms.

That bound is a cost paid by every loop with an `Eof` session: a sleep and a
`try_wait()` every 50 ms per session between EOF and the reap, and up to
50 ms of delay before the exit is noticed at all. More importantly it is a
thing the caller has to remember, and it is the trap the feedback says it is:
nothing in the readiness the session reports reminds a caller that child exit
is not among it.

## Design

Add one type and one method to `Session`:

```rust
/// How a poll loop can wait for the direct child's exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitSource {
    /// A fd that becomes readable when the direct child has exited.
    ///
    /// A second fd, distinct from `Session::fd()`: the caller registers both
    /// and polls them together, reading `POLLIN` on the first for I/O and on
    /// this one for the child's exit. Owned by the session and valid until the
    /// child is reaped or the session is dropped; the session closes it, so
    /// the caller does not.
    Fd(RawFd),
    /// No fd is available on this platform; bound the loop with
    /// `ExitSource::poll_timeout()`.
    Timer,
}

impl ExitSource {
    /// Milliseconds until the next time the child should be polled, or
    /// `None` when no timer is needed.
    ///
    /// `Some(ms)` on `Timer` while the child is unreaped: 50 ms. `None` on
    /// `Fd` (the fd is the wakeup) and on `Timer` once the child is reaped.
    pub fn poll_timeout(&self) -> Option<u32>;
}

impl Session {
    /// How a poll loop can wait for the direct child's exit, or `None` once
    /// the child has been reaped or the session no longer owns it.
    ///
    /// Returns the fd opened at spawn; it performs no syscall and the answer
    /// does not change while the child is unreaped.
    pub fn exit_source(&self) -> Option<ExitSource>;
}
```

The timer is on `ExitSource` rather than on `Session`, so the two reasons
for "nothing to wait on" are not folded into one `None` from the session: an
`Fd` has no timer, a reaped child has nothing at all, and a `Timer` with an
unreaped child gives a number.

On Linux the session opens `pidfd_open(pid, 0)` once, at spawn, and keeps it
for the life of the child; `exit_source()` returns `Some(ExitSource::Fd(pidfd))`
without a syscall. `pidfd_open` needs Linux 5.3 and the `pidfd_open` syscall
number; where the call fails with `ENOSYS`, `EINVAL` or `EPERM`, or the target
is not Linux, the session records `Timer` instead of failing the spawn.
`Timer`'s 50 ms is slower than the 10 ms a loop can pick of its own accord
(a sheet that closes when its child exits might poll every 10 ms while in
`Eof`); the RFC accepts that, because on a kernel with `pidfd` the wakeup is
the exit itself, and without one the bound is the only alternative.

The pidfd is closed when the session is dropped or reaped. `ExitSource::Fd`
is valid while the session is `Live` or `Eof` with the child unreaped. In
`Closing` the master is closed, so the pidfd is closed too: `exit_source()`
returns `None` and a loop reaps a closing session by calling `try_wait()` on
its own schedule, since there is no readiness to wait for. A readable pidfd
means the child exited; the loop follows it with `try_wait()` as it always
did, so no new way of reaping is introduced and `try_wait()` remains the only
call that records the status.

The module doc's loop sample gains a step, roughly:

```rust
// Once per round, over all sessions:
let mut fds = Vec::new();
let mut timeout: Option<i32> = None;
for session in sessions.iter_mut() {
    let interests = session.interests();
    let mut events = 0;
    if interests.readable { events |= POLLIN; }
    if interests.writable { events |= POLLOUT; }
    if let Some(fd) = session.fd() {
        fds.push(pollfd { fd, events, revents: 0 });
    }
    if let Some(source) = session.exit_source() {
        match source {
            ExitSource::Fd(pidfd) => {
                fds.push(pollfd { fd: pidfd, events: POLLIN, revents: 0 });
            }
            ExitSource::Timer => {
                let ms = source.poll_timeout().map(|ms| i32::try_from(ms).unwrap_or(i32::MAX));
                timeout = timeout.min(ms); // smallest bound across sessions
            }
        }
    }
}
// poll(fds, timeout.unwrap_or(-1))
// After poll, call try_wait() on every session, as before: a readable pidfd
// only says the child exited, and try_wait() is what records it.
```

The loop keeps its own index-to-session map: `fds` has one entry per fd, not
one per session, since a session with an `Fd` source contributes two. A
readable entry from `exit_source()` is handled the same as an `Eof` session's
`try_wait()`, so the poll result needs no new kind of event beyond "this
session's fd or exit fd is ready". No existing call's meaning changes:
`interests()` is still I/O only, and a caller that ignores `exit_source()`
behaves exactly as today.

## Alternatives

**A `SIGCHLD` handler plus `signalfd`.** A process gets one `SIGCHLD` stream
for all its children, so the fd would be shared between sessions and with
whatever else the process runs; a `signalfd` also requires masking `SIGCHLD`
process-wide, which a library cannot do without colliding with the program
that links it. A `pidfd` is per child, which is the shape a session already
has, and needs none of that.

**Put child exit into `interests()`.** `Interests` is a two-flag struct about
the one fd `fd()` returns; child exit arrives on a different fd, so it cannot
be expressed there without making `Interests` mean "some fd is ready" and
losing which one. A separate source keeps `fd()` and `interests()` a pair.

**Hide the timer behind the session (`timerfd`).** A `timerfd` would remove
the 50 ms from the caller's code but not from the machine: it is the same
sleep, now one the caller cannot see or tune. `poll_timeout()` says the
number out loud and lets a caller with its own deadline take the minimum.

**Do nothing; the docs say to bound the timeout.** That is where the code is
after [20261221-feedback-191859](../closed/20261221-feedback-191859.md), and
it is correct, but it leaves every loop paying a wake every 50 ms for a
child that is already gone, and leaves remembering to pay it to the caller.

## Open questions

- Is `ExitSource::Timer` worth its own variant, or should `exit_source()`
  return `Option<RawFd>` and a separate `uses_timer()`? A single enum is what
  a loop matches on, and the two arms are the two ways to wait; expected: keep
  the enum.
- Does a closing session need a source of its own, or is `exit_source()`
  returning `None` in `Closing` enough? A loop that polls a `Closing` session's
  pidfd that was already closed would poll a stale fd; expected: `None` in
  `Closing`, and a caller that keeps closing sessions reaps them with
  `try_wait()` on its own timer.
- Does a `pidfd` need to be dup'd for a caller that shares the poll loop
  between threads? `Session` is `&mut` for its lifecycle calls, so a loop
  that owns the session can poll the raw fd directly; if a caller wants to
  hand the fd to an event loop that outlives the borrow, it would need
  `dup`. Expected: no `dup` method in this change; document that the fd is
  borrowed and is closed by the session.
- Does the pidfd need to be closed before reaping to avoid a stale fd
  pointing at a recycled pid? A `pidfd` refers to the process, not the pid,
  and does not become ready for a different process, so it is closed at reap
  as a resource question, not a correctness one. Expected: close on reap,
  no ordering requirement besides not using it afterwards.

## Outcome

<!-- NOKORI_TODO: leave empty while the RFC is open. -->
