use super::*;

#[gpui_kit::test]
fn ca_actions_update_fingerprint_and_noop_when_disconnected(cx: &mut TestAppContext) {
    let mut fixture = fixture(cx, vec![], 64);
    drain(&mut fixture.commands);

    cx.update(|cx| {
        fixture
            .view
            .update(cx, |view, cx| view.regenerate_ca(cx))
    });

    let commands = drain(&mut fixture.commands);
    assert_eq!(commands.len(), 1);
    assert!(matches!(commands[0], Command::RegenerateCa));

    let sample_fp = "AA:BB:CC:DD";
    fixture
        .events
        .try_send(Event::CaRegenerated {
            fingerprint: sample_fp.to_owned(),
        })
        .unwrap();
    cx.run_until_parked();

    cx.read(|cx| {
        let view = fixture.view.read(cx);
        assert_eq!(view.last_ca_fingerprint.as_deref(), Some(sample_fp));
    });

    // Disconnected backend makes `regenerate_ca` a safe no-op.
    drop(fixture.events);
    cx.run_until_parked();
    cx.update(|cx| {
        fixture
            .view
            .update(cx, |view, cx| {
                assert!(!view.backend_available());
                view.regenerate_ca(cx);
            })
    });
    assert!(drain(&mut fixture.commands).is_empty());
}
