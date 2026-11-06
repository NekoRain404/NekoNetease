use super::{mpv_seconds, start_option};

/// Clearing the address during a wake lets the worker destroy mpv before the FFI returns.
#[test]
fn an_in_flight_wake_excludes_teardown() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Arc, TryLockError};

    let mut mpv = libmpv2::Mpv::with_initializer(|init| {
        init.set_option("config", false)?;
        init.set_option("load-scripts", false)?;
        init.set_option("vo", "null")?;
        init.set_option("ao", "null")?;
        Ok(())
    })?;
    let wake = Arc::new(super::WakeHandle::default());
    wake.install(mpv.ctx.as_ptr().expose_provenance());
    let observed = Arc::new(AtomicU8::new(0));
    let callback_observed = Arc::clone(&observed);
    let callback_wake = Arc::clone(&wake);
    let caller = std::thread::current().id();
    mpv.set_wakeup_callback(move || {
        // Ignore background events: only the synchronous notification from our wake
        // can say whether teardown is excluded during that FFI call.
        if std::thread::current().id() == caller {
            let protected =
                matches!(callback_wake.address.try_lock(), Err(TryLockError::WouldBlock));
            callback_observed.store(if protected { 2 } else { 1 }, Ordering::Release);
        }
    });
    while mpv.wait_event(0.0).is_some() {}
    observed.store(0, Ordering::Release);

    wake.wake();

    let during_wake = observed.load(Ordering::Acquire);
    wake.clear();
    unregister_wakeup(&mpv);
    drop(mpv);
    wake.wake();
    assert_eq!(during_wake, 2, "teardown must remain excluded while mpv_wakeup is running");
    Ok(())
}

#[allow(
    unsafe_code,
    reason = "libmpv2 has no safe callback removal, and frees callback userdata before destroying mpv"
)]
fn unregister_wakeup(mpv: &libmpv2::Mpv) {
    // SAFETY: mpv is still alive and this removes the callback before its captured
    // state is freed by libmpv2::Mpv::drop. No userdata is retained by the replacement.
    unsafe {
        libmpv2_sys::mpv_set_wakeup_callback(mpv.ctx.as_ptr(), None, std::ptr::null_mut());
    }
}

#[test]
fn a_zero_start_leaves_mpvs_own_default_alone() {
    assert_eq!(start_option(0), None);
}

/// A quality switch hands the position over through `loadfile`, so the option is the only
/// thing keeping the viewer where they were.
#[test]
fn a_restart_carries_the_position_in_seconds() {
    assert_eq!(start_option(1_500), Some("start=1.500".to_owned()));
    assert_eq!(start_option(61_234), Some("start=61.234".to_owned()));
}

/// The carry across a whole second is what a hand-rolled split gets wrong.
#[test]
fn a_position_keeps_its_milliseconds() {
    assert_eq!(mpv_seconds(0), "0.000");
    assert_eq!(mpv_seconds(999), "0.999");
    assert_eq!(mpv_seconds(1_000), "1.000");
}
