use super::*;

fn plain_output(chars: usize, bytes: usize) -> PendingOutput {
    PendingOutput {
        chars,
        bytes,
        synchronized_active: false,
        synchronized_completed: false,
    }
}

fn decide(policy: &mut OutputPolicy, now: Instant, pending: usize) -> OutputDecision {
    policy.on_output(
        now,
        plain_output(pending, pending),
        OUTPUT_FLUSH_MS,
        OUTPUT_PENDING_MAX_CHARS,
    )
}

#[test]
fn output_policy_flushes_every_chunk_of_an_unsynchronized_tui_echo() {
    let start = Instant::now();
    let mut policy = OutputPolicy::default();
    policy.on_input(start);

    // Twenty independent writes model a full-screen redraw that does not opt
    // into DEC mode 2026. Every chunk remains latency-sensitive.
    for chunk in 1..=20 {
        let now = start + Duration::from_micros(chunk * 750);
        assert_eq!(decide(&mut policy, now, 1), OutputDecision::Immediate);
        policy.on_flush(now);
    }
    assert_eq!(policy.echo_immediate_flushes, 20);

    // One IME commit arrives whole even though it occupies several UTF-8 bytes.
    policy.on_input(start + Duration::from_millis(20));
    let chinese = "中文".len();
    assert_eq!(
        policy.on_output(
            start + Duration::from_millis(21),
            plain_output("中文".chars().count(), chinese),
            OUTPUT_FLUSH_MS,
            OUTPUT_PENDING_MAX_CHARS,
        ),
        OutputDecision::Immediate
    );
}

#[test]
fn output_policy_holds_only_an_incomplete_synchronized_frame() {
    let start = Instant::now();
    let mut policy = OutputPolicy::default();
    let mut tracker = SynchronizedOutputTracker::default();
    policy.on_input(start);

    for chunk in 0..20 {
        let data = match chunk {
            0 => "\u{1b}[?2026h\u{1b}[1;1Hfirst",
            19 => "\u{1b}[20;1Hlast\u{1b}[?2026l",
            _ => "\u{1b}[2;1Hpartial",
        };
        let update = tracker.ingest(data);
        let decision = policy.on_output(
            start + Duration::from_micros(chunk * 750),
            PendingOutput {
                chars: 1,
                bytes: data.len(),
                synchronized_active: update.active,
                synchronized_completed: update.completed,
            },
            OUTPUT_FLUSH_MS,
            OUTPUT_PENDING_MAX_CHARS,
        );
        if chunk == 19 {
            assert_eq!(decision, OutputDecision::Immediate);
            policy.on_flush(start + Duration::from_micros(chunk * 750));
        } else {
            assert_eq!(
                decision,
                OutputDecision::Schedule {
                    newly_armed: chunk == 0
                }
            );
        }
    }
    assert_eq!(policy.echo_immediate_flushes, 1);
    assert!(!tracker.active);
    assert!(tracker.carry.is_empty());
}

#[test]
fn output_policy_detects_synchronized_markers_across_read_boundaries() {
    let mut tracker = SynchronizedOutputTracker::default();
    assert!(!tracker.ingest("prefix\u{1b}[?20").active);
    assert!(tracker.ingest("26hframe").active);
    assert!(!tracker.ingest("\u{1b}[?202").completed);
    let update = tracker.ingest("6l");
    assert_eq!(
        update,
        SynchronizedOutputUpdate {
            active: false,
            completed: true
        }
    );
    assert!(tracker.carry.is_empty());
}

#[test]
fn output_policy_bounds_a_sustained_flood_by_the_flush_window() {
    let start = Instant::now();
    let duration = Duration::from_secs(1);
    let mut policy = OutputPolicy::default();
    let mut pending = 0;
    let mut flushes = 0;

    for millisecond in 0..=duration.as_millis() as u64 {
        let now = start + Duration::from_millis(millisecond);
        if policy.flush_deadline == Some(now) {
            policy.on_flush(now);
            pending = 0;
            flushes += 1;
        }
        pending += 1;
        if decide(&mut policy, now, pending) == OutputDecision::Immediate {
            policy.on_flush(now);
            pending = 0;
            flushes += 1;
        }
    }
    let maximum =
        (duration.as_millis() as usize).div_ceil(OUTPUT_FLUSH_MS.as_millis() as usize) + 1;
    assert_eq!(flushes, 63);
    assert!(flushes <= maximum, "{flushes} > {maximum}");
}

#[test]
fn output_policy_post_input_flood_spends_its_cap_then_batches() {
    let start = Instant::now();
    let mut policy = OutputPolicy::default();
    policy.on_input(start);
    let mut immediate = 0;
    let mut pending = 0;

    for millisecond in 0..40 {
        pending += 1;
        let decision = decide(
            &mut policy,
            start + Duration::from_millis(millisecond),
            pending,
        );
        if decision == OutputDecision::Immediate {
            immediate += 1;
            pending = 0;
            policy.on_flush(start + Duration::from_millis(millisecond));
        } else if millisecond == 32 {
            assert_eq!(decision, OutputDecision::Schedule { newly_armed: true });
        }
    }

    assert_eq!(immediate, usize::from(ECHO_MAX_IMMEDIATE_FLUSHES));
    assert_eq!(pending, 8);
    assert_eq!(
        policy.flush_deadline,
        Some(start + Duration::from_millis(47))
    );
}

#[test]
fn output_policy_leading_edge_is_immediate_then_batches_at_that_deadline() {
    let start = Instant::now();
    let mut policy = OutputPolicy::default();
    assert_eq!(decide(&mut policy, start, 1), OutputDecision::Immediate);
    policy.on_flush(start);

    assert_eq!(
        decide(&mut policy, start + Duration::from_millis(1), 1),
        OutputDecision::Schedule { newly_armed: true }
    );
    assert_eq!(policy.flush_deadline, Some(start + OUTPUT_FLUSH_MS));
    assert_eq!(
        decide(&mut policy, start + Duration::from_millis(2), 2),
        OutputDecision::Schedule { newly_armed: false }
    );

    policy.on_flush(start + OUTPUT_FLUSH_MS);
    assert_eq!(
        decide(
            &mut policy,
            start + OUTPUT_FLUSH_MS * 2 + Duration::from_millis(1),
            1
        ),
        OutputDecision::Immediate
    );
}

#[test]
fn output_policy_echo_byte_cap_and_zero_interval_remain_bounded() {
    let start = Instant::now();
    let mut policy = OutputPolicy::default();
    policy.on_input(start);
    assert_eq!(
        policy.on_output(
            start,
            plain_output(8, ECHO_MAX_IMMEDIATE_BYTES / 2),
            OUTPUT_FLUSH_MS,
            OUTPUT_PENDING_MAX_CHARS,
        ),
        OutputDecision::Immediate
    );
    assert_eq!(
        policy.on_output(
            start + Duration::from_millis(1),
            plain_output(8, ECHO_MAX_IMMEDIATE_BYTES),
            OUTPUT_FLUSH_MS,
            OUTPUT_PENDING_MAX_CHARS,
        ),
        OutputDecision::Schedule { newly_armed: true }
    );

    let mut zero = OutputPolicy::default();
    assert_eq!(
        zero.on_output(
            start,
            plain_output(1, 1),
            Duration::ZERO,
            OUTPUT_PENDING_MAX_CHARS,
        ),
        OutputDecision::Immediate
    );
}
