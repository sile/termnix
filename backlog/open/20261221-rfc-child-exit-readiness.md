# RFC: offer a readiness source for child exit

## Summary

Give a session a second readiness source for the direct child's exit, so a
poll loop can wait on it the way it waits on I/O instead of waking on a
timer. `Session::exit_source()` returns a value describing how to wait for
the child to be reaped -- a `pidfd` where the kernel has one -- for a loop
that registers fds, and `Session::poll_timeout()` gives the bound a loop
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

Add one type and two methods to `Session`:

```rust
/// How a poll loop can wait for the direct child's exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitSource {
    /// A fd that becomes readable when the direct child has exited.
    ///
    /// Owned by the session and valid until the child is reaped or the
    /// session is dropped. The caller registers it for readable and polls it
    /// alongside `Session::fd()`; it is the session that closes it.
    Fd(RawFd),
    /// No fd is available on this platform; bound the loop with
    /// `Session::poll_timeout()`.
    Timer,
}

impl Session {
    /// How a poll loop can wait for the direct child's exit, or `None` once
    /// the child has been reaped or the session no longer owns it.
    pub fn exit_source(&self) -> Option<ExitSource>;

    /// Milliseconds until the next time the child should be polled, when no
    /// fd is available for its exit.
    ///
    /// `None` when the child is already reaped, or when `exit_source()`
    /// returned an `Fd` and the caller has no timer to run.
    pub fn poll_timeout(&self) -> Option<u32>;
}
```

On Linux the session opens `pidfd_open(pid, 0)` at spawn and keeps it for the
life of the child; `exit_source()` returns `Some(ExitSource::Fd(pidfd))`.
`pidfd_open` needs Linux 5.3 and the `pidfd_open` syscall number; where the
call fails with `ENOSYS`, `EINVAL` or `EPERM`, or the target is not Linux,
`exit_source()` returns `Some(ExitSource::Timer)` instead of failing the
spawn. On `Timer`, `poll_timeout()` returns the milliseconds until the next
`try_wait()` should run: 50 ms while the child is unreaped, and `None` once
it is reaped.

The pidfd is closed with the PTY master: when the session logically closes,
or on reap. `ExitSource::Fd` is valid while the session is `Live`, `Eof` or
`Closing` with the child unreaped. A readable pidfd means the child exited;
the loop follows it with `try_wait()` as it always did, so no new way of
reaping is introduced and `try_wait()` remains the only call that records
the status.

The module doc's loop sample gains a step: poll `fd()` for `interests()`, poll
`exit_source()` when it is an `Fd`, and when it is `Timer` use `poll_timeout()`
as the timeout. No existing call's meaning changes: `interests()` is still
I/O only, and a caller that ignores `exit_source()` behaves exactly as today.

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
- Is `ExitSource::Timer` worth its own variant, or should `exit_source()`
  return `Option<RawFd>` and a separate `uses_timer()`? A single enum is what
  a loop matches on, and the two arms are the two ways to wait; expected: keep
  the enum.

## Outcome

<!-- NOKORI_TODO: leave empty while the RFC is open. -->
