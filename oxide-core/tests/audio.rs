//! End-to-end audio playback verification: real ffmpeg PCM sidecar → rodio sink.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use oxide_core::decode::audio::AudioPlayer;
use oxide_core::decode::ffmpeg::resolve;
use oxide_core::decode::probe::probe;

/// Absolute path to the generated test clip (tools/testMedia/sample.mp4).
fn sample_clip() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("..");
    p.push("tools");
    p.push("testMedia");
    p.push("sample.mp4");
    p
}

/// Poll `f` until it returns true or `timeout` elapses.
fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn audio_plays_advances_pauses_and_seeks() {
    let path = sample_clip();
    assert!(path.exists(), "sample clip present at {}", path.display());
    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&path, &bin);
    assert!(info.has_audio, "sample clip has an audio stream");

    let mut player =
        AudioPlayer::open(&path, &bin, info.duration, None, None, 1.0).expect("audio opens");
    assert!(player.is_playing(), "starts playing");

    // Starts near zero and advances with the audio clock.
    let start = player.position();
    assert!(start < 0.5, "starts near zero, got {start}");
    assert!(
        wait_until(Duration::from_secs(3), || player.position() > 0.3),
        "position advances, got {}",
        player.position()
    );

    // Pause freezes the position.
    player.pause();
    assert!(!player.is_playing());
    std::thread::sleep(Duration::from_millis(100));
    let paused = player.position();
    std::thread::sleep(Duration::from_millis(250));
    let after_pause = player.position();
    assert!(
        (after_pause - paused).abs() < 0.05,
        "paused position frozen ({paused} -> {after_pause})"
    );

    // Resume continues from the paused point.
    player.play();
    assert!(player.is_playing());
    assert!(
        wait_until(Duration::from_secs(3), || player.position() > paused + 0.15),
        "position resumes, got {}",
        player.position()
    );

    // Volume changes are accepted.
    player.set_volume(0.4);

    // Seek restarts the sidecar at the target; position jumps there and advances.
    player.seek_to(3.0).expect("seek works");
    let after_seek = player.position();
    assert!(
        after_seek >= 3.0 && after_seek < 3.5,
        "seek position ~3, got {after_seek}"
    );
    assert!(
        wait_until(Duration::from_secs(3), || player.position() > 3.2),
        "position advances after seek, got {}",
        player.position()
    );

    // Seeking while paused keeps the player paused.
    player.pause();
    player.seek_to(1.0).expect("paused seek works");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!player.is_playing());
    let held = player.position();
    assert!(
        held >= 1.0 && held < 1.3,
        "paused seek position ~1 and frozen, got {held}"
    );

    player.stop();
}

#[test]
fn audio_reaches_the_end_of_the_clip() {
    let path = sample_clip();
    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&path, &bin);
    let total = info.duration.expect("duration").as_secs_f64();
    assert!(total > 4.0);

    // Start near the end so the test doesn't wait the whole clip length.
    let mut player =
        AudioPlayer::open(&path, &bin, info.duration, Some(4.0), None, 1.0).expect("audio opens at 4s");
    assert!(player.position() >= 4.0);

    // Let real-time playback run past the end; position is clamped to duration.
    assert!(
        wait_until(Duration::from_secs(4), || player.position() >= total - 0.05),
        "position reached end, got {} of {total}",
        player.position()
    );
    player.stop();
}

#[test]
fn audio_track_selection_maps_stream_and_keeps_position() {
    let path = sample_clip();
    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&path, &bin);
    assert_eq!(info.audio_tracks.len(), 1, "sample clip has one audio track");
    let track = &info.audio_tracks[0];
    assert_eq!(track.codec, "aac");
    assert!(track.channels >= 1 && track.sample_rate > 0);
    // Labels for the track picker: short one-line form and detailed form.
    let short = track.short_label(0);
    assert!(
        short.contains("Track 1") && short.contains("aac"),
        "short label: {short}"
    );
    let full = track.label(0);
    assert!(
        full.contains("aac") && full.contains("kHz"),
        "full label: {full}"
    );

    // Open pinned to the probed absolute stream index.
    let mut player = AudioPlayer::open(
        &path,
        &bin,
        info.duration,
        None,
        Some(track.index),
        1.0,
    )
    .expect("audio opens on selected track");
    assert_eq!(player.track_index(), Some(track.index));
    assert!(
        wait_until(Duration::from_secs(3), || player.position() > 0.3),
        "selected track plays, got {}",
        player.position()
    );

    // Switching tracks restarts at (approximately) the current position.
    let before = player.position();
    player.set_track(None).expect("track switch works");
    assert_eq!(player.track_index(), None);
    let after = player.position();
    assert!(
        (after - before).abs() < 0.35,
        "position continuous across track switch ({before} -> {after})"
    );
    assert!(
        wait_until(Duration::from_secs(3), || player.position() > after + 0.15),
        "playback continues after switch, got {}",
        player.position()
    );

    player.set_track(Some(track.index)).expect("switch back works");
    assert_eq!(player.track_index(), Some(track.index));
    player.stop();
}

#[test]
fn gapless_append_transitions_without_the_sink_running_dry() {
    let path = sample_clip();
    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&path, &bin);
    let total = info.duration.expect("duration").as_secs_f64();
    assert!(total > 4.0);

    // Start 0.6s before the end and queue the same clip gaplessly behind it.
    let mut player = AudioPlayer::open(
        &path,
        &bin,
        info.duration,
        Some(total - 0.6),
        None,
        1.0,
    )
    .expect("audio opens near the end");
    assert!(!player.has_pending_gapless());
    player
        .append_next(&path, &bin, info.duration, None, None, 1.0)
        .expect("gapless append works");
    assert!(player.has_pending_gapless());
    // A second successor is refused while one is queued.
    assert!(player.append_next(&path, &bin, info.duration, None, None, 1.0).is_err());

    // Tracking stays with the first source until it exhausts (position is
    // still near the end, not reset), then promotes to the successor.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut transitioned = false;
    while Instant::now() < deadline {
        if player.poll_gapless_transition() {
            transitioned = true;
            break;
        }
        // The sink must never run dry across the transition.
        assert!(!player.is_finished(), "sink ran dry during gapless transition");
        let pos = player.position();
        assert!(
            pos > total - 0.9,
            "position stays on the first source until promotion, got {pos}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(transitioned, "gapless transition happened");
    assert!(!player.has_pending_gapless());
    assert!(player.is_playing(), "still playing after transition");
    assert!(
        player.position() < 0.6,
        "successor position starts near zero, got {}",
        player.position()
    );
    // And it keeps advancing on the successor.
    let before = player.position();
    assert!(
        wait_until(Duration::from_secs(3), || player.position() > before + 0.15),
        "successor advances, got {}",
        player.position()
    );

    // Seeking discards a queued successor instead of playing it later.
    player
        .append_next(&path, &bin, info.duration, None, None, 1.0)
        .expect("second append works");
    player.seek_to(1.0).expect("seek works");
    assert!(!player.has_pending_gapless(), "seek discards the successor");
    player.stop();
}

#[test]
fn audio_at_double_speed_reports_media_position_and_paused_open_stays_silent() {
    let path = sample_clip();
    let bin = resolve().expect("ffmpeg resolves");
    let info = probe(&path, &bin);

    // open_paused must not advance (transactional swaps rely on it).
    let mut paused =
        AudioPlayer::open_paused(&path, &bin, info.duration, Some(1.0), None, 2.0)
            .expect("paused player opens");
    assert!(!paused.is_playing());
    assert_eq!(paused.speed(), 2.0);
    std::thread::sleep(Duration::from_millis(250));
    let held = paused.position();
    assert!(held >= 1.0 && held < 1.3, "paused-open position held, got {held}");
    paused.stop();

    // At 2×, media position must run ahead of wall-clock time: reaching
    // 1.0s of media should take roughly 0.5s of playback, comfortably
    // inside a 1s budget that 1× playback could not meet.
    let mut player =
        AudioPlayer::open(&path, &bin, info.duration, None, None, 2.0).expect("2x player opens");
    assert_eq!(player.speed(), 2.0);
    let started = Instant::now();
    assert!(
        wait_until(Duration::from_secs(3), || player.position() >= 1.0),
        "2x position advances, got {}",
        player.position()
    );
    let wall = started.elapsed();
    assert!(
        wall < Duration::from_millis(950),
        "2x reaches 1s of media in <0.95s wall (took {wall:?}, at {pos})",
        pos = player.position()
    );

    // Switching back to 1× keeps the position continuous.
    let before = player.position();
    player.set_speed(1.0).expect("speed switch works");
    assert_eq!(player.speed(), 1.0);
    let after = player.position();
    assert!(
        (after - before).abs() < 0.35,
        "position continuous across speed switch ({before} -> {after})"
    );
    player.stop();
}
