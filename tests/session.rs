use std::{
    io::{self, ErrorKind},
    num::NonZeroU16,
    os::unix::process::ExitStatusExt,
    process::Command,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(15);

/// Builds a grid size from two dimensions known non-zero at the call site.
fn size(rows: u16, cols: u16) -> termnix::Size {
    termnix::Size {
        rows: NonZeroU16::new(rows).expect("rows is non-zero"),
        cols: NonZeroU16::new(cols).expect("cols is non-zero"),
    }
}

fn spawn_session(script: &str) -> termnix::Session {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(script);
    termnix::Session::new(&mut command, size(24, 80)).expect("create session")
}

/// Renders the terminal's scrollback and visible cells as rows, dropping
/// wide-character continuation cells and trailing blanks.
fn visible_text(session: &termnix::Session) -> String {
    let state = session.terminal_state();
    let mut out = String::new();
    for line in state.scrollback_lines().iter() {
        let mut row = String::new();
        for cell in line.cells() {
            if cell.width == 0 {
                continue;
            }
            row.push(cell.ch);
        }
        out.push_str(row.trim_end());
        out.push('\n');
    }
    for row in 0..state.size().rows.get() {
        let mut line = String::new();
        for col in 0..state.size().cols.get() {
            let cell = state
                .cell(termnix::Position { row, col })
                .expect("cell in range");
            if cell.width == 0 {
                continue;
            }
            line.push(cell.ch);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Pumps every session once and drains each `needs_pump` loop.
fn pump_all(sessions: &mut [termnix::Session]) {
    for session in sessions.iter_mut() {
        session
            .pump_io(termnix::PumpBudget::default())
            .expect("pump");
        while session.needs_pump() {
            session
                .pump_io(termnix::PumpBudget::default())
                .expect("pump");
        }
    }
}

/// Pumps every session and polls their registered fds until `cond` holds or
/// the deadline expires. `cond` receives the sessions mutably so tests can
/// reap or enqueue from inside it.
fn pump_until<F>(sessions: &mut [termnix::Session], mut cond: F)
where
    F: FnMut(&mut [termnix::Session]) -> bool,
{
    let deadline = Instant::now() + DEADLINE;
    while Instant::now() < deadline {
        pump_all(sessions);
        if cond(sessions) {
            return;
        }
        let mut pollfds = Vec::new();
        for session in sessions.iter() {
            if let Some(fd) = session.fd() {
                let interests = session.interests();
                let mut events = 0;
                if interests.readable {
                    events |= libc::POLLIN;
                }
                if interests.writable {
                    events |= libc::POLLOUT;
                }
                pollfds.push(libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                });
            }
        }
        if pollfds.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 10) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            panic!("poll failed: {err}");
        }
    }
    panic!("timed out waiting for condition");
}

/// Pumps until the session's child has exited and returns its status.
fn wait_exit(session: &mut termnix::Session) -> std::process::ExitStatus {
    let deadline = Instant::now() + DEADLINE;
    loop {
        pump_all(std::slice::from_mut(session));
        if let Some(status) = session.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn decodes_child_output_into_terminal_state() {
    let mut session = spawn_session("printf 'hello-session\\n'");
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("hello-session")
            && sessions[0].status() == termnix::SessionStatus::Eof
    });
    let status = wait_exit(&mut session);
    assert!(status.success(), "status={status:?}");
}

#[test]
fn input_routes_to_the_target_session_only() {
    let mut a =
        spawn_session("stty -echo; while IFS= read -r line; do printf 'A:%s\\n' \"$line\"; done");
    let mut b =
        spawn_session("stty -echo; while IFS= read -r line; do printf 'B:%s\\n' \"$line\"; done");

    a.enqueue_input(termnix::Input::Raw(b"hello-a\n"))
        .expect("enqueue a");
    b.enqueue_input(termnix::Input::Raw(b"hello-b\n"))
        .expect("enqueue b");

    let mut sessions = [a, b];
    pump_until(&mut sessions, |sessions| {
        let text_a = visible_text(&sessions[0]);
        let text_b = visible_text(&sessions[1]);
        text_a.contains("A:hello-a")
            && text_b.contains("B:hello-b")
            && !text_a.contains("B:hello-b")
            && !text_b.contains("A:hello-a")
    });
}

#[test]
fn key_text_paste_and_raw_reach_the_child() {
    // Capture raw bytes received by the child so all enqueue paths are
    // observable. The child switches to raw mode and signals readiness before
    // we enqueue, so no line-discipline translation (CR->LF) applies.
    let mut session = spawn_session(
        "stty raw -echo; printf 'READY\\n'; r=$(dd bs=1 count=9 2>/dev/null | od -An -v -tu1); printf 'GOT:%s\\n' \"$r\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("READY")
    });
    session
        .enqueue_input(termnix::Input::Raw(b"AB"))
        .expect("text");
    session
        .enqueue_input(termnix::Input::Key(termnix::KeyEvent::new(
            termnix::KeyCode::Enter,
        )))
        .expect("enter");
    session
        .enqueue_input(termnix::Input::Paste(b"CD"))
        .expect("paste");
    session
        .enqueue_input(termnix::Input::Raw(b"EFGH"))
        .expect("raw");

    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("GOT:")
    });
    let text = visible_text(&session);
    // A B \r C D E F G H => 65 66 13 67 68 69 70 71 72.
    let normalized: String = text.split_whitespace().collect();
    assert!(
        normalized.contains("GOT:656613676869707172"),
        "captured bytes mismatch, text={text:?}"
    );
}

#[test]
fn mouse_input_encodes_from_the_childs_current_modes() {
    // The child turns on ?1000 (normal tracking) + ?1006 (SGR) and signals
    // readiness; the emulator picks both up from that output, so an
    // Input::Mouse enqueued afterwards must encode as SGR.
    let mut session = spawn_session(
        "stty raw -echo; printf '\\033[?1000h\\033[?1006hREADY\\n'; \
         r=$(dd bs=1 count=10 2>/dev/null | od -An -v -tu1); printf 'GOT:%s\\n' \"$r\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("READY")
    });

    // Left press at zero-based (row 4, col 9) -> \x1b[<0;10;5M (10 bytes).
    session
        .enqueue_input(termnix::Input::Mouse(termnix::MouseEvent {
            kind: termnix::MouseEventKind::Press(termnix::MouseButton::Left),
            position: termnix::Position { row: 4, col: 9 },
            modifiers: termnix::Modifiers::new(),
        }))
        .expect("mouse press");

    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("GOT:")
    });
    let normalized: String = visible_text(&session).split_whitespace().collect();
    // ESC [ < 0 ; 1 0 ; 5 M => 27 91 60 48 59 49 48 59 53 77.
    assert!(
        normalized.contains("GOT:27916048594948595377"),
        "captured bytes mismatch, text={normalized:?}"
    );
}

#[test]
fn mouse_input_off_adds_no_bytes() {
    // With no mouse mode set, the event encodes to nothing, so the session
    // stays total and the child's read stays blocked (no GOT line).
    let mut session = spawn_session(
        "stty raw -echo; printf 'READY\\n'; r=$(dd bs=1 count=1 2>/dev/null | od -An -v -tu1); printf 'GOT:%s\\n' \"$r\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("READY")
    });
    session
        .enqueue_input(termnix::Input::Mouse(termnix::MouseEvent {
            kind: termnix::MouseEventKind::Press(termnix::MouseButton::Left),
            position: termnix::Position { row: 4, col: 9 },
            modifiers: termnix::Modifiers::new(),
        }))
        .expect("mouse press");
    assert_eq!(session.write_queue_len(), 0);
}

#[test]
fn pump_io_flushes_input_after_read_would_block() {
    // Reproduce a pump scheduling edge: after draining READY, a first enqueue +
    // pump can leave direction on Read (WouldBlock). A second enqueue must still
    // flush on the next pump_io without waiting for a new readiness edge.
    let mut session = spawn_session(
        "stty -echo; printf 'READY\\n'; IFS= read -r line; printf 'ECHO:%s\\n' \"$line\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("READY")
    });
    session
        .enqueue_input(termnix::Input::Raw(b"hello"))
        .expect("text");
    session
        .pump_io(termnix::PumpBudget::default())
        .expect("pump after text");
    while session.needs_pump() {
        session
            .pump_io(termnix::PumpBudget::default())
            .expect("drain after text");
    }
    session
        .enqueue_input(termnix::Input::Key(termnix::KeyEvent::new(
            termnix::KeyCode::Enter,
        )))
        .expect("enter");
    session
        .pump_io(termnix::PumpBudget::default())
        .expect("pump after enter");
    assert_eq!(
        session.write_queue_len(),
        0,
        "Enter must flush even when the prior pump ended on a read WouldBlock"
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("ECHO:hello")
    });
}

#[test]
fn query_reply_returns_to_the_querying_session() {
    // Send a primary DA request, read the 5-byte reply, and render its bytes
    // as decimal values so the reply content is observable in the snapshot.
    // Non-canonical mode is required because the reply contains no newline.
    let mut session = spawn_session(
        "stty -echo -icanon min 1 time 0; printf '\\033[c'; r=$(dd bs=1 count=5 2>/dev/null | od -An -tu1); printf 'REPLY:%s\\n' \"$r\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("REPLY:")
    });
    let text = visible_text(&session);
    // ESC [ ? 6 c => 27 91 63 54 99. `od` pads columns with spaces, so compare
    // with all whitespace removed.
    let normalized: String = text.split_whitespace().collect();
    assert!(
        normalized.contains("REPLY:2791635499"),
        "reply mismatch, text={text:?}"
    );
}

#[test]
fn input_and_reply_keep_fifo_order() {
    // Enqueue "ABT": the child's trigger read consumes "A", so "BT" is the
    // A-part accepted before the reply. R = the 5-byte DA reply. B = "CD"
    // accepted after. The child emits the query only after reading the
    // trigger and prints Q_SENT after the query, so R is generated strictly
    // after A is accepted and the child observes A -> R -> B on the wire:
    // 66 84 27 91 63 54 99 67 68.
    let mut session = spawn_session(
        "stty raw -echo; printf 'READY\\n'; dd bs=1 count=1 >/dev/null 2>&1; printf '\\033[c'; printf 'Q_SENT\\n'; r=$(dd bs=1 count=9 2>/dev/null | od -An -v -tu1); printf 'GOT:%s\\n' \"$r\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("READY")
    });
    session
        .enqueue_input(termnix::Input::Raw(b"ABT"))
        .expect("accept before reply");
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        // The query has been written and decoded, so the reply is generated
        // strictly after A. Enqueue B only now.
        visible_text(&sessions[0]).contains("Q_SENT")
    });
    session
        .enqueue_input(termnix::Input::Raw(b"CD"))
        .expect("accept after reply");

    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("GOT:")
    });
    let text = visible_text(&session);
    let normalized: String = text.split_whitespace().collect();
    assert!(
        normalized.contains("GOT:668427916354996768"),
        "fifo order mismatch, text={text:?}"
    );
}

#[test]
fn reply_flood_is_bounded_and_nothing_is_dropped() {
    // 50 DA queries produce 50 replies (250 bytes). Decoding pauses after
    // each reply until it is written, so the pending reply never exceeds the
    // 14-byte bound even while the child never drains. No application input is
    // sent, so the write queue holds replies only.
    let mut session = spawn_session(
        "stty raw -echo; for i in $(seq 1 50); do printf '\\033[c'; done; r=$(dd bs=1 count=250 2>/dev/null | od -An -v -tu1); printf 'GOT:%s\\n' \"$r\"",
    );
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        let session = &sessions[0];
        assert!(
            session.write_queue_len() <= 14,
            "pending reply exceeded the internal bound: {}",
            session.write_queue_len()
        );
        visible_text(session).contains("GOT:")
    });
    assert_eq!(
        session.counters().terminal_reply_bytes_generated,
        250,
        "a reply was dropped"
    );
    let text = visible_text(&session);
    let normalized: String = text.split_whitespace().collect();
    // 50 x "2791635499" concatenated, preceded by GOT:.
    let expected = format!("GOT:{}", "2791635499".repeat(50));
    assert!(
        normalized.contains(&expected),
        "reply flood mismatch, text={text:?}"
    );
}

#[test]
fn counters_reflect_produced_and_consumed_bytes() {
    let mut session =
        spawn_session("stty -echo; while IFS= read -r line; do printf 'X:%s\\n' \"$line\"; done");
    session
        .enqueue_input(termnix::Input::Raw(b"hello\n"))
        .expect("enqueue");

    let before_counters = session.counters().clone();
    assert_eq!(before_counters.input_bytes_enqueued, 6);
    assert_eq!(session.write_queue_len(), 6);
    assert!(session.interests().writable, "writable interest missing");
    assert!(session.needs_pump(), "queued input should need a pump");

    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("X:hello")
    });
    let after_counters = session.counters().clone();
    assert_eq!(after_counters.input_bytes_written, 6, "input not written");
    assert_eq!(session.write_queue_len(), 0);
    assert!(!session.interests().writable, "stale writable interest");
    // With nothing queued and the fd drained to WouldBlock, no immediate
    // re-pump is requested.
    assert!(
        !session.needs_pump(),
        "no work should remain after a full drain"
    );
}

#[test]
fn resize_updates_child_and_terminal_state() {
    let mut session = spawn_session(
        "stty -echo; while IFS= read -r line; do case \"$line\" in SIZE) stty size;; esac; done",
    );
    session.resize(size(33, 121)).expect("resize");
    assert_eq!(session.terminal_state().size(), size(33, 121));
    session
        .enqueue_input(termnix::Input::Raw(b"SIZE\n"))
        .expect("enqueue size");
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        visible_text(&sessions[0]).contains("33 121")
    });
}

#[test]
fn try_wait_reaps_and_keeps_state_readable() {
    let mut session = spawn_session("printf 'bye\\n'; exit 7");
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        sessions[0].status() == termnix::SessionStatus::Eof
    });

    // The final state stays readable until the reap.
    assert!(visible_text(&session).contains("bye"));

    let status = wait_exit(&mut session);
    assert_eq!(status.code(), Some(7), "status={status:?}");
    assert_eq!(session.status(), termnix::SessionStatus::Reaped);

    // After the reap the state, snapshot, and counters remain accessible.
    assert!(session.terminal_state().size().rows.get() > 0);
    assert!(visible_text(&session).contains("bye"));
    let counters = session.counters();
    assert!(counters.pty_bytes_read > 0);
    assert!(session.fd().is_none(), "fd should be gone after reap");
}

#[test]
fn try_wait_before_eof_still_drains_output() {
    // Reap as soon as the child exits; remaining PTY output must still be
    // readable until EOF.
    let mut session = spawn_session("printf '%s\\n' $(seq 1 200); exit 3");
    let deadline = Instant::now() + DEADLINE;
    let mut exit = None;
    loop {
        session
            .pump_io(termnix::PumpBudget::default())
            .expect("pump");
        while session.needs_pump() {
            session
                .pump_io(termnix::PumpBudget::default())
                .expect("pump");
        }
        if exit.is_none() {
            exit = session.try_wait().expect("try_wait");
        }
        let text = visible_text(&session);
        let finished = text.contains("200")
            && matches!(
                session.status(),
                termnix::SessionStatus::Eof | termnix::SessionStatus::Reaped
            );
        if finished {
            break;
        }
        if Instant::now() > deadline {
            panic!("timed out; text={text:?} status={:?}", session.status());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        visible_text(&session).contains("200"),
        "final output lost after early try_wait"
    );
    let status = exit.expect("child should have exited");
    assert_eq!(status.code(), Some(3), "status={status:?}");
    // Drain/reap to the spent state.
    let _ = wait_exit(&mut session);
    assert_eq!(session.status(), termnix::SessionStatus::Reaped);
}

#[test]
fn write_to_a_gone_child_is_not_an_error() {
    // Contract: once the child has exited and the slave end is closed, queuing
    // input and pumping must not surface an error. The bug this pins down is
    // that the read direction normalizes a slave-closed `EIO` to EOF while the
    // write direction returned it as `Err`, so the same "the pty went away"
    // condition took a different path depending on the direction.
    //
    // On this platform a master write after hang-up tends to succeed rather
    // than return `EIO` (see the unit test on `is_pty_gone`, which covers the
    // classification directly), so this test asserts the observable contract
    // rather than trying to force the kernel error: the pump succeeds, the
    // session settles, and no queued write spins.
    let mut session = spawn_session("stty -echo; exit 0");

    // Drive the read direction to EOF *without* reaping the child. EOF means
    // the master saw the slave's last close, so this is the state a caller
    // reaches when it queues a final keystroke around the child's death. Not
    // reaping keeps the phase at Eof rather than Reaped, so the write path
    // below still runs instead of being short-circuited as a spent session.
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        sessions[0].status() == termnix::SessionStatus::Eof
    });
    assert!(
        session.exit_status().is_none(),
        "the test must not have reaped the child yet"
    );

    // A queued write on the hung-up master is the ordinary race: a keystroke
    // enqueued around the moment the child ends.
    session
        .enqueue_input(termnix::Input::Raw(b"keystroke"))
        .expect("enqueue while at Eof");

    // Every pump must succeed and settle; on the bug a write-side `EIO`
    // returned `Err` and `needs_pump` stayed true forever.
    let deadline = Instant::now() + DEADLINE;
    while session.needs_pump() {
        session
            .pump_io(termnix::PumpBudget::default())
            .expect("pump after the child is gone must not fail");
        assert!(
            Instant::now() < deadline,
            "needs_pump stayed true; the retired queue must not spin"
        );
    }

    // The write half being gone is end-of-stream, not a spent session: the
    // state, counters and process polling stay available until a reap.
    //
    // EOF says the master saw the slave's last close, which happens when the
    // child exits; it does not mean the parent has reaped it yet. Check the
    // Eof state first, then wait for the reapable status instead of assuming
    // it is available the moment Eof is, or a scheduler delay between the
    // child's exit and the parent's waitpid makes this test flaky.
    assert_eq!(session.status(), termnix::SessionStatus::Eof);
    let deadline = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = session.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the child never became reapable after Eof"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(0));
}

#[test]
fn close_then_force_terminate_reaps_a_stubborn_process_group() {
    let mut session = spawn_session("trap '' TERM HUP; while :; do sleep 30; done");
    std::thread::sleep(Duration::from_millis(200));

    session.close();
    assert_eq!(session.status(), termnix::SessionStatus::Closing);
    assert!(session.fd().is_none(), "fd should be gone after close");

    // Graceful termination is ignored by the process group.
    assert_eq!(
        session.terminate().expect("terminate"),
        termnix::SignalOutcome::Sent
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        session.try_wait().expect("try_wait").is_none(),
        "SIGTERM should be ignored"
    );

    assert_eq!(
        session.force_terminate().expect("force terminate"),
        termnix::SignalOutcome::Sent
    );
    let status = wait_exit(&mut session);
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}

#[test]
fn shutdown_reaps_every_session() {
    let a = spawn_session("while :; do sleep 30; done");
    let b = spawn_session("while :; do sleep 30; done");
    std::thread::sleep(Duration::from_millis(200));

    for session in [a, b] {
        let status = session.shutdown().expect("shutdown");
        // Closing the master can deliver SIGHUP before the SIGKILL lands, so
        // only require that the child was killed rather than exiting normally.
        assert!(!status.success(), "child exited normally");
        assert!(status.signal().is_some(), "child not signaled");
    }
}

#[test]
fn closed_session_rejects_input_and_resize() {
    let mut session = spawn_session("while :; do sleep 30; done");
    std::thread::sleep(Duration::from_millis(200));

    // Open session accepts all bytes.
    session
        .enqueue_input(termnix::Input::Raw(b"hello"))
        .expect("accept while open");
    session.close();
    // pump_io after close is a successful no-op.
    session
        .pump_io(termnix::PumpBudget::default())
        .expect("pump after close");

    let err = session
        .enqueue_input(termnix::Input::Raw(b"x"))
        .expect_err("closed rejects");
    assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    let err = session.resize(size(40, 40)).expect_err("closed rejects");
    assert_eq!(err.kind(), ErrorKind::BrokenPipe);
}

#[test]
fn pump_budget_bounds_work_per_call() {
    // An echoing child keeps output flowing, so a pump can always find work.
    let script = "stty -echo; while IFS= read -r line; do printf 'ECHO:%s\\n' \"$line\"; done";
    let mut session = spawn_session(script);
    // A zero byte ceiling stops every pump before it moves anything, so the
    // budget is reported exhausted with work still pending.
    let tiny = termnix::PumpBudget {
        bytes: 0,
        syscalls: 1,
    };

    let before = session.counters().pump_budget_exhaustions;
    session
        .enqueue_input(termnix::Input::Raw(b"hello\n"))
        .expect("enqueue");
    session.pump_io(tiny).expect("pump with tiny budget");
    let after = session.counters().pump_budget_exhaustions;
    assert!(
        after > before,
        "tiny budget should report exhaustion: {before} -> {after}"
    );
    assert!(
        session.needs_pump(),
        "work must remain when the budget was exhausted"
    );

    // The default budget eventually drives the child's echo into the visible
    // state, so the session keeps making progress across calls.
    let mut sessions = [session];
    pump_until(&mut sessions, |sessions| {
        visible_text(&sessions[0]).contains("ECHO:hello")
    });
}

#[test]
fn pump_budget_default_is_stable() {
    // The default is part of the public contract; pin it so a change is a
    // deliberate decision rather than an accident.
    let default = termnix::PumpBudget::default();
    assert_eq!(default.bytes, 65536);
    assert_eq!(default.syscalls, 64);
}

#[test]
fn multiple_sessions_are_driven_independently() {
    let a = spawn_session("printf 'A_READY\\n'; sleep 30");
    let b = spawn_session("printf 'B_READY\\n'; sleep 30");
    let mut sessions = [a, b];
    pump_until(&mut sessions, |sessions| {
        visible_text(&sessions[0]).contains("A_READY")
            && visible_text(&sessions[1]).contains("B_READY")
    });
    let text_a = visible_text(&sessions[0]);
    let text_b = visible_text(&sessions[1]);
    assert!(
        !text_a.contains("B_READY"),
        "A mixed in B output: {text_a:?}"
    );
    assert!(
        !text_b.contains("A_READY"),
        "B mixed in A output: {text_b:?}"
    );
}

#[test]
fn trim_scrollback_via_session_matches_terminal_state() {
    let mut session =
        spawn_session("for i in $(seq 1 40); do printf 'line-%02d\\n' \"$i\"; done; sleep 0.2");
    pump_until(std::slice::from_mut(&mut session), |sessions| {
        sessions[0].terminal_state().scrollback_lines().len() >= 10
    });
    let before_len = session.terminal_state().scrollback_lines().len();
    let before_cells = session.terminal_state().scrollback_cells();
    assert!(before_len > 0);
    assert!(before_cells > 0);

    session.trim_scrollback(5, usize::MAX);
    let after_len = session.terminal_state().scrollback_lines().len();
    assert_eq!(after_len, 5);
    // Each retained row keeps its full 80-cell width.
    assert_eq!(session.terminal_state().scrollback_cells(), 5 * 80);

    session.trim_scrollback(usize::MAX, 0);
    assert_eq!(session.terminal_state().scrollback_lines().len(), 0);
    assert_eq!(session.terminal_state().scrollback_cells(), 0);
}

#[test]
fn child_pid_stays_available_until_reap() {
    let mut session = spawn_session("printf 'bye\\n'; exit 0");

    // The pid is known as soon as the session exists and does not change.
    let pid = session.child_pid().expect("pid while live");
    assert!(pid > 0, "pid={pid}");

    pump_until(std::slice::from_mut(&mut session), |sessions| {
        sessions[0].status() == termnix::SessionStatus::Eof
    });

    // EOF is a PTY fact; the child may not be reaped yet, and the pid stays
    // reported exactly as the fd does at EOF.
    assert_eq!(session.child_pid(), Some(pid), "pid must survive EOF");

    let status = wait_exit(&mut session);
    assert!(status.success(), "status={status:?}");
    assert_eq!(session.status(), termnix::SessionStatus::Reaped);
    assert!(
        session.child_pid().is_none(),
        "pid should be gone after reap"
    );
}

#[test]
fn exit_source_is_a_stable_second_fd_until_reap() {
    let mut session = spawn_session("printf 'bye\\n'; exit 0");

    // The fd is opened at spawn and handed out unchanged while the child is
    // unreaped; it is distinct from the master fd.
    let first = session.exit_source();
    assert_ne!(first, session.fd(), "exit fd must differ from the master");
    assert_eq!(session.exit_source(), first, "exit_source is stable");

    let status = wait_exit(&mut session);
    assert!(status.success(), "status={status:?}");
    assert_eq!(session.status(), termnix::SessionStatus::Reaped);
    assert!(
        session.exit_source().is_none(),
        "exit fd should be gone after reap"
    );
}

#[test]
fn exit_source_is_none_after_close() {
    let mut session = spawn_session("while :; do sleep 30; done");
    let before = session.exit_source();
    assert!(before.is_some(), "exit fd should exist while live");

    session.close();
    assert_eq!(session.status(), termnix::SessionStatus::Closing);
    assert!(
        session.fd().is_none(),
        "master fd should be gone after close"
    );
    assert!(
        session.exit_source().is_none(),
        "exit fd should be gone after close"
    );
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn exit_source_becomes_readable_when_the_child_exits() {
    use std::os::fd::RawFd;

    let mut session = spawn_session("sleep 0.2");
    let Some(pidfd) = session.exit_source() else {
        // A kernel or filter without `pidfd_open` leaves the session without
        // an exit fd; there is nothing to assert about readiness then.
        return;
    };

    // Before the child exits the pidfd is not readable.
    let mut pollfd = libc::pollfd {
        fd: pidfd as RawFd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pollfd, 1, 50) };
    assert_eq!(rc, 0, "pidfd should not be ready before exit");

    // Once the child exits the pidfd becomes readable, without reaping it.
    let rc = unsafe { libc::poll(&mut pollfd, 1, 5000) };
    assert!(rc > 0, "pidfd should be ready after exit, rc={rc}");
    assert_ne!(
        pollfd.revents & libc::POLLIN,
        0,
        "revents={}",
        pollfd.revents
    );
    assert!(
        session.exit_status().is_none(),
        "readable pidfd must not reap on its own"
    );

    // Following the readiness with `try_wait()` records the exit, as before.
    let status = session.try_wait().expect("try_wait").expect("exited");
    assert!(status.success(), "status={status:?}");
}

#[test]
fn child_pid_is_the_child_process_group() {
    // The child runs `setsid`, so its pid doubles as its process group id; this
    // is the fact a caller relies on to signal or inspect the whole group.
    let session = spawn_session("sleep 30");
    let pid = session.child_pid().expect("pid while live");

    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    assert!(pgid >= 0, "getpgid failed: {}", io::Error::last_os_error());
    assert_eq!(pgid as u32, pid, "the child is not its own process group");
}

#[test]
fn child_pid_is_gone_after_close() {
    let mut session = spawn_session("while :; do sleep 30; done");
    std::thread::sleep(Duration::from_millis(200));
    assert!(session.child_pid().is_some(), "pid while live");

    session.close();
    assert_eq!(session.status(), termnix::SessionStatus::Closing);
    assert!(
        session.child_pid().is_none(),
        "pid should be gone after close"
    );
}
