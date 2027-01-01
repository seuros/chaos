use super::*;

#[test]
fn window_lifecycle_chains_ids_and_resets_state() {
    let mut window = Window::new();
    assert_eq!(window.window_number(), 0);
    assert_eq!(window.first_window_id(), window.window_id());
    assert_eq!(window.previous_window_id(), None);

    // Estimated baseline yields to the first server observation; further
    // observations and estimates within the window are ignored.
    window.set_estimated_baseline(100);
    assert_eq!(window.baseline(), Some(Baseline::Estimated(100)));
    window.observe_server_baseline(250);
    assert_eq!(window.baseline(), Some(Baseline::ServerObserved(250)));
    window.observe_server_baseline(999);
    window.set_estimated_baseline(1);
    assert_eq!(window.baseline(), Some(Baseline::ServerObserved(250)));

    assert!(window.claim_reminder());
    assert!(!window.claim_reminder());

    let first_id = window.window_id();
    window.advance();
    assert_eq!(window.window_number(), 1);
    assert_eq!(window.previous_window_id(), Some(first_id));
    assert_eq!(window.first_window_id(), first_id);
    assert_ne!(window.window_id(), first_id);
    assert_eq!(window.baseline(), None);
    assert_eq!(window.control(), &Control::Normal);
    assert!(!window.deferral_used());
    assert!(window.claim_reminder());
}

#[test]
fn advance_resets_compaction_control() {
    let mut window = Window::new();
    window.defer(Deferral {
        model: "model".to_string(),
        effective_context_window: 100,
        ceiling: 80,
    });
    assert!(window.deferral_used());
    window.advance();
    assert_eq!(window.control(), &Control::Normal);
    assert!(!window.deferral_used());
}

#[test]
fn process_window_derives_deterministic_chain_across_resumes_and_forks() {
    let process_a = ProcessId::new();
    let process_b = ProcessId::new();
    assert_ne!(process_a, process_b);
    assert_ne!(
        window_id_for_process(process_a, 0),
        window_id_for_process(process_b, 0),
    );
    assert_ne!(
        window_id_for_process(process_a, 0),
        window_id_for_process(process_a, 1),
    );

    let mut live = Window::for_process(process_a);
    let resumed_0 = Window::from_process_and_number(process_a, 0);
    assert_eq!(live.window_number(), 0);
    assert_eq!(live.window_id(), resumed_0.window_id());
    assert_eq!(live.first_window_id(), live.window_id());
    assert_eq!(live.previous_window_id(), None);

    let w0_id = live.window_id();
    live.advance();
    let resumed_1 = Window::from_process_and_number(process_a, 1);
    assert_eq!(live.window_number(), 1);
    assert_eq!(live.window_id(), resumed_1.window_id());
    assert_eq!(live.first_window_id(), w0_id);
    assert_eq!(resumed_1.first_window_id(), w0_id);
    assert_eq!(live.previous_window_id(), Some(w0_id));
    assert_eq!(resumed_1.previous_window_id(), Some(w0_id));

    let w1_id = live.window_id();
    live.advance();
    let resumed_2 = Window::from_process_and_number(process_a, 2);
    assert_eq!(live.window_number(), 2);
    assert_eq!(live.window_id(), resumed_2.window_id());
    assert_eq!(resumed_2.first_window_id(), w0_id);
    assert_eq!(resumed_2.previous_window_id(), Some(w1_id));

    let forked = Window::from_process_and_number(process_b, 2);
    assert_ne!(forked.window_id(), resumed_2.window_id());
    assert_ne!(forked.first_window_id(), resumed_2.first_window_id());
    assert_ne!(forked.previous_window_id(), resumed_2.previous_window_id());
}
