# RFC: offer a readiness source for child exit

## Summary

Give a session a second readiness source for the direct child's exit, so a
poll loop can wait on it the way it waits on I/O instead of waking on a
timer. `Session::exit_source()` returns the `pidfd` a session opened for its
direct child, or `None` where the platform has none. It does not change
`interests()`, which stays about I/O, nor change that `try_wait()` is what
records the exit.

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

The exit readiness this RFC adds is Linux-only. Where there is no `pidfd`
(macOS, kernels before 5.3, or `pidfd_open` refused by a filter), the session
reports no source and the caller keeps the bounded timeout it uses today. The
RFC does not drop those platforms; it says honestly that only a kernel with
`pidfd` can make the exit a wakeup, and leaves the timer where it already is --
in the caller's loop, not hidden inside the library.

## Design

Add one method to `Session`:

```rust
impl Session {
    /// A fd that becomes readable when the direct child has exited, or
    /// `None` when the platform has none, the child has been reaped, or the
    /// session no longer owns it.
    ///
    /// A second fd, distinct from `Session::fd()`: the caller registers both
    /// and polls them together, reading `POLLIN` on the first for I/O and on
    /// this one for the child's exit. Owned by the session and valid until the
    /// child is reaped or the session is dropped; the session closes it, so
    /// the caller does not.
    ///
    /// Returns the fd opened at spawn; it performs no syscall and the answer
    /// does not change while the child is unreaped.
    pub fn exit_source(&self) -> Option<RawFd>;
}
```

On Linux the session opens `pidfd_open(pid, 0)` once, at spawn, and keeps it
for the life of the child; `exit_source()` returns `Some(pidfd)` without a
syscall. `pidfd_open` needs Linux 5.3 and the `pidfd_open` syscall number;
where the call fails with `ENOSYS`, `EINVAL` or `EPERM`, or the target is not
Linux, the session records that it has no exit fd instead of failing the
spawn. On those platforms `exit_source()` returns `None` for the whole life
of the child, and the caller keeps the bounded timeout it already uses while
in `Eof`: the module doc's advice to bound the timeout is unchanged and is
what a macOS caller does.

The pidfd is closed when the session is dropped or reaped. `exit_source()`
is `Some` while the session is `Live` or `Eof` with the child unreaped. In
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
    if let Some(pidfd) = session.exit_source() {
        fds.push(pollfd { fd: pidfd, events: POLLIN, revents: 0 });
    } else if session.status() == SessionStatus::Eof {
        // No exit fd on this platform: bound the wait so try_wait() runs.
        timeout = timeout.min(Some(i32::try_from(PROCESS_POLL_INTERVAL).unwrap_or(i32::MAX)));
    }
}
// poll(fds, timeout.unwrap_or(-1))
// After poll, call try_wait() on every session, as before: a readable pidfd
// only says the child exited, and try_wait() is what records it.
```

The loop keeps its own index-to-session map: `fds` has one entry per fd, not
one per session, since a session with an exit fd contributes two. A readable
entry from `exit_source()` is handled the same as an `Eof` session's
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
sleep, now one the caller cannot see or tune, and it would force the library
to pick a number for a loop that already has its own deadline.

**Report the timer from `Session` (`ExitSource::Timer`).** A first draft had
`exit_source()` return an enum with a `Timer` arm and a `poll_timeout()`
method. That kept a number in the library that is slower than what the
caller picks itself (10 ms in `tumu`'s `EOF_REAP_TIMEOUT_MS`), and it made
`exit_source()` answer two questions at once. Dropping it leaves `None` to
mean only "no exit fd here", and a loop that has no exit fd is the same loop
it has today: bound the timeout while the child is unreaped.

**Do nothing; the docs say to bound the timeout.** That is where the code is
after [20261221-feedback-191859](../closed/20261221-feedback-191859.md), and
it is correct, but it leaves every loop paying a wake every 50 ms for a
child that is already gone, and leaves remembering to pay it to the caller.

## Open questions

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
