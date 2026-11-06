use super::*;

fn frame(value: u8) -> Arc<VideoFrame> {
    Arc::new(VideoFrame { width: 2, height: 2, pixels: vec![value; 16] })
}

#[test]
fn a_replaced_watch_frame_reuses_its_allocation() {
    let first = frame(1);
    let address = first.pixels.as_ptr();
    let (sender, _receiver) = watch::channel(Some(first));
    let mut buffers = FrameBuffers::default();

    buffers.retire(sender.send_replace(Some(frame(2))));
    let recycled = buffers.take();

    assert_eq!(recycled.as_ptr(), address);
    assert_eq!(recycled, vec![1; 16]);
    assert_eq!(sender.borrow().as_ref().map(|frame| frame.pixels[0]), Some(2));
}

#[test]
fn a_slow_ui_keeps_its_pixels_until_it_releases_the_frame() {
    let (sender, receiver) = watch::channel(Some(frame(1)));
    let reading = receiver.borrow().clone();
    let mut buffers = FrameBuffers::default();
    buffers.retire(sender.send_replace(Some(frame(2))));

    assert_eq!(buffers.take(), Vec::<u8>::new());
    assert_eq!(reading.as_ref().map(|frame| frame.pixels[0]), Some(1));
    drop(reading);
    assert_eq!(buffers.take(), vec![1; 16]);
}

#[test]
fn retained_candidates_are_bounded_even_when_readers_hold_them() {
    let mut buffers = FrameBuffers::default();
    let held = [frame(1), frame(2), frame(3), frame(4)];
    for frame in &held {
        buffers.retire(Some(Arc::clone(frame)));
    }

    assert_eq!(buffers.retired.len(), 3);
    assert_eq!(buffers.take(), Vec::<u8>::new());
    assert_eq!(held[0].pixels, vec![1; 16]);
}

#[test]
fn a_render_finishing_after_reset_cannot_restore_the_closed_surface() {
    let control = RenderControl::default();
    control.enable((2, 2));
    let rendering_epoch = control.lock().epoch;
    let (sender, receiver) = watch::channel(Some(frame(1)));

    // The event thread ends the file while software rendering is still producing pixels.
    control.reset();
    sender.send_replace(None);
    assert!(matches!(
        control.publish_if_current(rendering_epoch, &sender, frame(2)),
        FramePublication::Stale
    ));
    assert!(receiver.borrow().is_none());

    // A new file with the same dimensions is a different surface, not permission for the
    // old render to land. Only its own render may populate the cleared watch value.
    control.enable((2, 2));
    assert!(matches!(
        control.publish_if_current(rendering_epoch, &sender, frame(3)),
        FramePublication::Stale
    ));
    let new_epoch = control.lock().epoch;
    assert!(matches!(
        control.publish_if_current(new_epoch, &sender, frame(4)),
        FramePublication::Published(_)
    ));
    assert_eq!(receiver.borrow().as_ref().map(|frame| frame.pixels[0]), Some(4));
}

#[test]
fn a_render_finishing_after_shutdown_cannot_publish_more_pixels() {
    let control = RenderControl::default();
    control.enable((2, 2));
    let epoch = control.lock().epoch;
    let (sender, receiver) = watch::channel(None);
    control.stop();
    assert!(matches!(
        control.publish_if_current(epoch, &sender, frame(1)),
        FramePublication::Stale
    ));
    assert!(receiver.borrow().is_none());
}
