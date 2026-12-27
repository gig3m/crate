//! Real decoder, memory-only sink. No PipeWire context, server or output device.
use super::*;

#[test]
fn scope_reads_recent_stereo_frames_across_wraps() {
    let scope = Scope::default();
    let mut out = vec![1.0];
    assert!(!scope.latest(1, &mut out));
    assert!(out.is_empty());
    let mut history = Vec::new();
    for frames in [1, SCOPE_FRAMES - 1, 17, SCOPE_FRAMES * 2 + 3] {
        for _ in 0..frames * CHANNELS {
            let i = history.len();
            history.push(i as f32);
            scope.push(i as u64, history[i]);
        }
        scope.head.store(history.len() as u64, Ordering::Release);
        for want in [0, 1, 64, 2048, SCOPE_FRAMES, usize::MAX] {
            assert!(scope.latest(want, &mut out));
            let start = history.len().saturating_sub(want.min(SCOPE_FRAMES) * CHANNELS);
            assert_eq!(out, history[start..]);
        }
    }
}

#[test]
fn queue_updates_reject_stale_edits_and_skip_opened_gains() {
    let items = ["a", "b", "c"].map(|name| Item::from(Source::File(name.into())));
    let engine = Engine {
        stats: Arc::default(),
        events: mpsc::channel().1,
        cmd: pw::channel::channel().0,
        queue: Arc::new(Mutex::new(Queue { items: items.into(), ..Default::default() })),
    };
    let gains = [0.1, 0.2, 0.3];
    // Simulate the decoder opening the first track while the UI prepares
    // an edit and computes loudness. The remaining gains still line up.
    {
        let mut q = engine.queue.lock().unwrap();
        q.claim().unwrap();
    }
    assert!(engine.opening_file());
    assert!(!engine.edit_upcoming(0, 3, |_| panic!("stale cursor")));
    assert!(!engine.edit_upcoming(1, 3, |_| panic!("stale length")));
    engine.set_upcoming_gains(0, &gains);
    engine.set_upcoming_gains(0, &[1.0, 1.0]);
    assert!(engine.edit_upcoming(1, 2, |items| {
        assert_eq!(items[0].gain, 0.2);
        assert_eq!(items[1].gain, 0.3);
        items.swap(0, 1);
    }));
    engine.queue.lock().unwrap().closed = true;
    assert!(!engine.edit_upcoming(1, 2, |_| panic!("closed")));
    engine.set_upcoming_gains(1, &[1.0, 1.0]);
    let q = engine.queue.lock().unwrap();
    assert_eq!(q.items[0].src.label(), "c");
    assert_eq!(q.items[0].gain, 0.3);
}

fn wav(dir: &std::path::Path, value: i16) -> Item {
    let path = dir.join(format!("{value}.wav"));
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(19236u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    for n in [16u32, 0x00020001, 48000, 192000, 0x00100004] {
        bytes.extend(n.to_le_bytes());
    }
    bytes.extend(b"data");
    bytes.extend(19200u32.to_le_bytes());
    bytes.extend(value.to_le_bytes().repeat(9600));
    std::fs::write(&path, bytes).unwrap();
    Source::File(path).into()
}

fn decode(fail_output: bool, offset: u64, change_preferred: impl FnOnce(&std::path::Path)) -> (Vec<f32>, Vec<Event>) {
    pw::init();
    let dir = tempfile::tempdir().unwrap();
    let first = wav(dir.path(), 8192);
    let mut next = wav(dir.path(), 4096);
    let Source::File(path) = wav(dir.path(), -8192).src else { unreachable!() };
    next.local.push(LocalCopy::Preferred(path));
    let queue = Arc::new(Mutex::new(Queue { items: [first].into(), ..Default::default() }));
    let stats = Arc::new(Stats::default());
    let (ev, events) = mpsc::channel();
    let (cmd, rx) = pw::channel::channel();
    let engine = Engine { stats: stats.clone(), events, cmd: cmd.clone(), queue: queue.clone() };
    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let (tx, pending) = mpsc::channel();
    let errors = ev.clone();
    let mut next = Some(next);
    let mut change = Some(change_preferred);
    let _listener = rx.attach(mainloop.loop_(), move |command| {
        if let Cmd::Configure { ack, .. } = command {
            let _ = tx.send(ack);
        }
    });
    let (prod, mut cons) = rtrb::RingBuffer::new(4096);
    let worker = std::thread::spawn(move || decoder_thread(queue, offset, prod, cmd, stats, ev));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut pcm = vec![];
    while !worker.is_finished() {
        assert!(Instant::now() < deadline, "decoder stalled");
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(2)));
        if let Ok(ack) = pending.try_recv() {
            if fail_output {
                output_failed(&engine.stats, &errors, "disconnected".into());
                output_failed(&engine.stats, &errors, "duplicate".into());
                continue;
            }
            // Decoder has claimed the first item and is waiting for this ack.
            assert_eq!(engine.started(), 1);
            assert!(!engine.opening_file());
            for _ in 0..50 {
                assert!(engine.append(vec![Source::File("discarded".into()).into()]));
                assert!(engine.replace_upcoming(1, vec![]));
            }
            let mut second = next.take().unwrap();
            second.gain = 0.5;
            assert!(engine.append(vec![Source::File("discarded".into()).into(), second]));
            change.take().unwrap()(&dir.path().join("-8192.wav"));
            assert!(engine.edit_upcoming(1, 2, |items| { items.pop_front(); }));
            engine.set_upcoming_gains(1, &[1.0]);
            assert!(!engine.replace_upcoming(0, vec![]));
            ack.send(()).unwrap();
        }
        while let Ok(sample) = cons.pop() {
            pcm.push(sample);
        }
    }
    worker.join().unwrap().unwrap();
    if fail_output {
        assert!(engine.stats.stop.load(Ordering::Acquire));
    } else {
        assert!(engine.is_closed());
        assert!(!engine.append(vec![]));
        assert!(!engine.replace_upcoming(2, vec![]));
    }
    (pcm, engine.events.try_iter().collect())
}

#[test]
fn queue_edits_preserve_gapless_boundary() {
    let (pcm, events) = decode(false, 0, |_| {});
    let boundaries: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::TrackStarted { index, at_frame, at_us, .. } => Some((*index, *at_frame, *at_us)),
            _ => None,
        })
        .collect();
    assert_eq!(boundaries, [(0, 0, 0), (1, 4800, 100000)]);
    assert_eq!(pcm.len(), 19200);
    assert!(pcm[..9600].iter().all(|&s| s == 0.25));
    assert!(pcm[9600..].iter().all(|&s| s == -0.25));
}

#[test]
fn queued_local_copies_are_rechecked_in_priority_order_before_streaming() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let preferred = dir.path().join("preferred.flac");
    let kept = dir.path().join("kept.flac");
    let cache = dir.path().join("original.flac");
    std::fs::write(&preferred, b"preferred").unwrap();
    std::fs::write(&kept, b"download").unwrap();
    std::fs::write(&cache, b"original").unwrap();
    let mut item = Item::from(Source::Http {
        url: "offline://fixture".into(), token: String::new(), jellyfin: None, cache,
        prepare: None, len_ms: None, start_ms: 0,
    });
    item.local.push(LocalCopy::Preferred(preferred.clone()));
    let revoked = Arc::new(AtomicBool::new(false));
    item.local.push(LocalCopy::Kept { path: kept.clone(), bytes: 8, revoked: revoked.clone() });
    let mut queue = Queue { items: [item].into(), ..Default::default() };
    let (_, item) = queue.claim().unwrap();
    assert!(queue.opening_file);
    let read = || {
        let (source, mut data) = item.open(Arc::default()).unwrap();
        let mut text = String::new();
        data.read_to_string(&mut text).unwrap();
        (source.label(), text)
    };
    assert_eq!(read(), ("preferred.flac".into(), "preferred".into()));
    std::fs::remove_file(preferred).unwrap();
    assert_eq!(read(), ("kept.flac".into(), "download".into()));
    revoked.store(true, Ordering::Release);
    assert_eq!(read(), ("plex:original.flac".into(), "original".into()));
    revoked.store(false, Ordering::Release);
    std::fs::write(&kept, b"short").unwrap();
    assert_eq!(read(), ("plex:original.flac".into(), "original".into()));
    std::fs::remove_file(kept).unwrap();
    assert_eq!(read(), ("plex:original.flac".into(), "original".into()));
}

#[test]
fn edited_queue_uses_original_when_preferred_copy_disappears() {
    for directory in [false, true] {
        let (pcm, events) = decode(false, 0, |path| {
            std::fs::remove_file(path).unwrap();
            if directory {
                std::fs::create_dir(path).unwrap();
            }
        });
        assert!(events.iter().any(|e| matches!(e,
            Event::TrackStarted { index: 1, label, at_frame: 4800, .. } if label == "4096.wav"
        )));
        assert_eq!(pcm.len(), 19200);
        assert!(pcm[9600..].iter().all(|&s| s == 0.125));
    }
}

#[test]
fn output_loss_cancels_decoder_once_and_retry_can_seek() {
    let (pcm, events) = decode(true, 50, |_| {});
    assert!(pcm.is_empty());
    assert!(matches!(events.as_slice(), [Event::OutputError(_)]));
    let (pcm, _) = decode(false, 50, |_| {});
    assert_eq!(pcm.len(), 14400);
    assert!(pcm[..4800].iter().all(|&s| s == 0.25));
    assert!(pcm[4800..].iter().all(|&s| s == -0.25));
}

#[test]
fn rapid_skips_cancel_pending_output_without_reporting_a_failure() {
    pw::init();
    let dir = tempfile::tempdir().unwrap();
    for offset in 0..12 {
        let queue = Arc::new(Mutex::new(Queue { items: [wav(dir.path(), 8192)].into(), ..Default::default() }));
        let stats = Arc::new(Stats::default());
        let (ev, events) = mpsc::channel();
        let (cmd, rx) = pw::channel::channel();
        let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let (tx, pending) = mpsc::channel();
        let _listener = rx.attach(mainloop.loop_(), move |command| {
            if let Cmd::Configure { ack, .. } = command {
                let _ = tx.send(ack);
            }
        });
        let engine = Engine { stats: stats.clone(), events, cmd: cmd.clone(), queue: queue.clone() };
        let (prod, _cons) = rtrb::RingBuffer::new(4096);
        let errors = ev.clone();
        let worker = std::thread::spawn(move || decoder_thread(queue, offset, prod, cmd, stats, ev));
        let deadline = Instant::now() + Duration::from_secs(3);
        // Hold the ack until the worker exits. The queue count alone can
        // change before the decoder has even opened the source.
        let _ack = loop {
            assert!(Instant::now() < deadline);
            mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(2)));
            if let Ok(ack) = pending.try_recv() {
                break ack;
            }
        };
        engine.stop();
        output_failed(&engine.stats, &errors, "late disconnect".into());
        while !worker.is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        worker.join().unwrap().unwrap();
        assert!(engine.events.try_recv().is_err());
    }
}

#[test]
fn output_watch_ignores_pause_priming_and_brief_graph_changes() {
    let mut watch = OutputWatch::default();
    for _ in 0..12 {
        assert!(!watch.tick(false, 0));
    }
    for count in [0, 0, 0, 0, 0, 1, 2, 3, 4, 5] {
        assert!(!watch.tick(true, count));
    }
    assert!(!watch.tick(false, 5));
    for _ in 0..5 {
        assert!(!watch.tick(true, 5));
    }
    assert!(watch.tick(true, 5));
    assert!(!watch.tick(true, 6));
}
