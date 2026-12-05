//! Always-on-top X11 window (XWayland on Wayland). The pixels are `draw::render`.
//! Leaving the loop, including a panic unwind, puts the system cursor back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent, ColormapAlloc,
    ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat,
    ImageOrder, PropMode, VisualClass, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use hypermesh_session::{self, KeyringStore};

use crate::auth::{Pose, Snapshot};
use crate::automation::{self, BugClick, CursorPose, Effect, Machine, Motion, Phase, VisorPhase};
use crate::credentials;
use crate::draw::{self, Action, Scene, Sprites};
use crate::mascot::{self, Mascot, Reel};
use crate::pack_picker::{self, Selection};
use crate::pages;
use crate::pointer::{self, BugCursor, LiveInput, Watch};
use crate::presentation;
use crate::settings;
use crate::visor::Poller;
use crate::voice::Voice;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: i32) {
    STOP.store(true, Ordering::SeqCst);
}

type NestReply = (String, Result<Option<String>, String>);

struct App {
    squad_nest: Option<mpsc::Receiver<NestReply>>,
    sprites: Sprites,
    voice: Voice,
    presentation: settings::Presentation,
    pack_picker: Option<mpsc::Receiver<Result<Option<Selection>, String>>>,
    pose: Pose,
    menu: bool,
    compact: bool,
    session_id: Option<String>,
    selected_approval: Option<(String, u64)>,
    guarded_resume_failed: Arc<AtomicBool>,
    eyes_follow: bool,
    bug_cursor: bool,
    sleep_after_ms: u64,
    status: Arc<Mutex<String>>,
    login_busy: Arc<Mutex<bool>>,
    machine: Machine,
    reel: Reel,
    poller: Poller,
    last_used: Instant,
    started: Instant,
    pending: Option<&'static str>,
    pointer_sample: Option<(i32, i32, u64)>,
    click_at: Option<u64>,
    key_at: Option<u64>,
    /// Resume sequence on the last connected snapshot.
    seen_resume_seq: u64,
    /// Resume sequence on the snapshot before that.
    resume_seq_prior: u64,
    /// Drives at or below this resume sequence were recorded before the last
    /// resume. `None` until a resume happens.
    fallback_after_resume: Option<u64>,
    /// Pointer fallback: baseline, button mask, and the in-flight injection.
    fallback: automation::FallbackTrack,
    /// When the companion first showed the current drive sample.
    sample_age: automation::SampleAge,
    /// Menu and continue-prompt scroll, in pixels.
    scroll: i32,
    /// The Wayland automation note has already been logged.
    wayland_note_logged: bool,
    /// The missing-keyboard note has already been logged.
    keyboard_note_logged: bool,
    /// Visor instance the missing-keyboard report was posted for.
    keyboard_reported_instance: Option<u64>,
    /// Config directory captured at startup. The frame loop does not look it up again.
    config: std::path::PathBuf,
    /// `companion-notice`, stat'ed at most once a second.
    notice: settings::NoticeCache,
    /// Last root pointer sample used by the fallback, including its button mask.
    fallback_sample: Option<(i32, i32, u32)>,
}

pub fn run() -> Result<(), String> {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("hypermesh-companion: DISPLAY is unset; the bug stays off");
        return Ok(());
    }
    let config = credentials::config_dir();
    let presentation = settings::presentation(&config);
    let (appearance, voice) = pack_picker::load_saved(
        &config,
        presentation.appearance.as_deref(),
        presentation.voice.as_deref(),
    );
    let (sprites, art) = pack_picker::load_appearance(appearance.as_ref());
    let voice = voice.as_ref().map_or_else(Voice::silent, Voice::load);
    let app = App {
        sprites,
        voice,
        presentation,
        pack_picker: None,
        pose: Pose::Idle,
        menu: false,
        compact: settings::compact_mode(&config),
        session_id: None,
        squad_nest: None,
        selected_approval: None,
        guarded_resume_failed: Arc::new(AtomicBool::new(false)),
        eyes_follow: settings::eyes_follow_pointer(&config),
        bug_cursor: settings::bug_cursor(&config),
        sleep_after_ms: settings::sleep_after_secs(&config).saturating_mul(1000),
        status: Arc::new(Mutex::new(String::new())),
        login_busy: Arc::new(Mutex::new(false)),
        machine: {
            let machine = Machine::new(settings::automation_resume_secs(&config).saturating_mul(1000));
            if std::env::var("HYPERMESH_CONTAINER_UNATTENDED").as_deref() == Ok("1") {
                machine.without_idle_resume()
            } else {
                machine
            }
        },
        reel: Reel::new(Mascot::Disconnected),
        poller: Poller::new(),
        last_used: Instant::now(),
        started: Instant::now(),
        pending: None,
        pointer_sample: None,
        click_at: None,
        key_at: None,
        seen_resume_seq: 0,
        resume_seq_prior: 0,
        fallback_after_resume: None,
        fallback: automation::FallbackTrack::default(),
        sample_age: automation::SampleAge::default(),
        scroll: 0,
        wayland_note_logged: false,
        keyboard_note_logged: false,
        keyboard_reported_instance: None,
        config,
        notice: settings::NoticeCache::default(),
        fallback_sample: None,
    };
    show(app, art)
}

fn show(mut app: App, mut art: pointer::Art) -> Result<(), String> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|err| err.to_string())?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let (depth, visual_id, red, green, blue) = window_visual(&conn, screen_num);
    let colormap = conn.generate_id().map_err(|err| err.to_string())?;
    conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual_id)
        .map_err(|err| err.to_string())?;
    let window = conn.generate_id().map_err(|err| err.to_string())?;
    app.sprites.select(&presentation::signals(
        Mascot::Disconnected,
        false,
        &app.pose,
        None,
        None,
    ));
    let status = app.status.lock().unwrap().clone();
    let mut scene = if app.compact {
        draw::render_compact(
            &app.sprites,
            &app.pose,
            Mascot::Disconnected,
            0,
            &status,
            None,
            false,
            u32::from(screen.height_in_pixels)
                .saturating_sub(draw::VIEW_MARGIN)
                .max(1),
        )
    } else {
        draw::render(
            &app.sprites,
            &app.pose,
            Mascot::Disconnected,
            0,
            app.menu,
            false,
            Some(status.as_str()),
            app.eyes_follow,
            app.bug_cursor,
            None,
            None,
            u32::from(screen.height_in_pixels)
                .saturating_sub(draw::VIEW_MARGIN)
                .max(1),
            0,
        )
    };
    let (x, y) = place(
        screen.width_in_pixels,
        screen.height_in_pixels,
        scene.width,
        scene.height,
    );
    conn.create_window(
        depth,
        window,
        root,
        x,
        y,
        scene.width as u16,
        scene.height as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        visual_id,
        &CreateWindowAux::new()
            .colormap(colormap)
            .border_pixel(0)
            .background_pixel(0)
            .override_redirect(1u32)
            .event_mask(EventMask::BUTTON_PRESS | EventMask::EXPOSURE),
    )
    .map_err(|err| err.to_string())?;
    let gc = conn.generate_id().map_err(|err| err.to_string())?;
    conn.create_gc(gc, window, &CreateGCAux::new())
        .map_err(|err| err.to_string())?;
    let title = b"Hypermesh";
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        title.len() as u32,
        title,
    )
    .map_err(|err| err.to_string())?;
    conn.change_window_attributes(
        window,
        &ChangeWindowAttributesAux::new().background_pixel(0),
    )
    .map_err(|err| err.to_string())?;
    conn.map_window(window).map_err(|err| err.to_string())?;
    raise_above(&conn, screen_num, window)?;
    conn.flush().map_err(|err| err.to_string())?;
    arm_signals();
    let lsb = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    let mut size = (scene.width, scene.height);
    let mut watch = Watch::attach(&conn, root);
    let mut guard = CursorGuard {
        conn: &conn,
        cursor: BugCursor::new(root, window, depth, visual_id, colormap, red, green, blue),
    };
    let mut last_frame = Instant::now();
    loop {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        let now_ms = app.started.elapsed().as_millis() as u64;
        let dt = last_frame.elapsed().as_millis() as u64;
        last_frame = Instant::now();
        if app.guarded_resume_failed.swap(false, Ordering::SeqCst) {
            let effect = app.machine.user_input(now_ms);
            note_user_input(&mut app, effect);
            app.pending = Some("pause");
        }
        let (snap, epoch) = app.poller.snapshot();
        app.machine.require_selection_approval(snap.explicit_selection);
        app.selected_approval = if snap.explicit_selection {
            app.poller.cancel_resume();
            if app.pending == Some("resume") { app.pending = None; }
            snap.session_id.clone().map(|id| (id, snap.control_epoch))
        } else { None };

        let restarted = if snap.connected {
            app.machine.note_instance(snap.instance, snap.resume_seq)
        } else {
            false
        };
        if restarted {
            app.seen_resume_seq = 0;
            app.resume_seq_prior = 0;
            app.fallback_after_resume = None;
            app.fallback = automation::FallbackTrack::default();
            app.sample_age = automation::SampleAge::default();
            if app.machine.phase() == Phase::Paused {
                app.pending = Some("pause");
            }
        }
        let sample_age_ms = snap.drive.as_ref().map_or(0, |drive| {
            app.sample_age
                .observe(snap.instance, drive.inject_seq, drive.at_ms, now_ms)
        });
        let wayland = matches!(snap.backend, crate::auth::InjectionBackend::Wayland);
        if snap.connected && wayland && !app.wayland_note_logged {
            eprintln!(
                "hypermesh-companion: {}",
                automation::WAYLAND_AUTOMATION_NOTE
            );
            app.wayland_note_logged = true;
        }
        let keyboard_ready = wayland || watch.accepts_raw_keyboard();
        app.poller.set_keyboard_available(keyboard_ready);
        if snap.connected
            && automation::keyboard_report_due(
                app.keyboard_reported_instance,
                snap.instance,
                keyboard_ready,
            )
        {
            if !app.keyboard_note_logged {
                eprintln!(
                    "hypermesh-companion: {}",
                    automation::KEYBOARD_INTERRUPT_NOTE
                );
                app.keyboard_note_logged = true;
            }
            app.poller.report_keyboard_unavailable();
            app.keyboard_reported_instance = Some(snap.instance);
        }
        // The pause on screen before this frame drains input. A later pause
        // has a new origin, so a click does not open Continue for it.
        let pause_at_frame = app.machine.pause_origin();
        // Queued physical input is judged against the phase already on screen,
        // and again against the snapshot applied below. An `off` poll cannot
        // swallow a key or click that arrived while the gate was running, and
        // an off-to-running transition in this frame still pauses. A snapshot
        // that lifts the pause back to running is classified again.
        let confirmation = app.poller.confirmation();
        let confirmation_batch = confirmation.begin_frame();
        if !confirmation_batch.is_empty() {
            // Round-trip after the dialog exited, before draining its input.
            conn.get_input_focus().map_err(|err| err.to_string())?
                .reply().map_err(|err| err.to_string())?;
        }
        let mut events = Vec::new();
        while let Some(event) = conn.poll_for_event().map_err(|err| err.to_string())? {
            events.push(event);
        }
        let mut saw_pause = false;
        let mut paused_on_shown = false;
        let mut saw_live = false;
        for event in &events {
            if let Some(live) = watch.observe(event) {
                saw_live = true;
                let effect = app.machine.user_input(now_ms);
                if effect == Effect::Pause {
                    saw_pause = true;
                    paused_on_shown = true;
                }
                note_user_input(&mut app, effect);
                app.last_used = Instant::now();
                match live {
                    LiveInput::Button => app.click_at = Some(now_ms),
                    LiveInput::Key => app.key_at = Some(now_ms),
                    LiveInput::Motion => {}
                }
            }
        }
        let visor_phase = if snap.connected {
            automation::displayed_visor_phase(wayland, snap.phase)
        } else {
            VisorPhase::Off
        };
        let phase_before = app.machine.phase();
        if snap.connected {
            // see_visor(off) would drop a local pause. On a new process the
            // pause is posted again instead, and pause_mark is already this
            // snapshot's resume sequence.
            let keep_pause = restarted && phase_before == Phase::Paused;
            if !keep_pause {
                app.machine.see_visor(visor_phase, now_ms, snap.resume_seq);
            }
        } else {
            app.machine.note_disconnect();
            if app.pending.as_deref() == Some("resume") {
                app.pending = None;
            }
            app.poller.cancel_resume();
        }
        if snap.connected {
            let prior = app.seen_resume_seq;
            if phase_before == Phase::Paused && app.machine.phase() == Phase::Running {
                // This snapshot already carries the post-resume sequence. A
                // drive recorded between the resume and this poll carries it
                // too, so the cutoff stays on the sequence from before.
                app.fallback_after_resume = Some(prior);
            }
            app.resume_seq_prior = prior;
            app.seen_resume_seq = snap.resume_seq;
        }
        let shown = if paused_on_shown {
            Effect::Pause
        } else {
            Effect::None
        };
        let incoming =
            automation::classify_incoming_input(&mut app.machine, saw_live, shown, now_ms);
        if incoming == Effect::Pause {
            saw_pause = true;
        }
        if saw_live && !paused_on_shown {
            note_user_input(&mut app, incoming);
        }
        if app.machine.phase() == Phase::Off && !saw_pause {
            app.pending = None;
            app.fallback_after_resume = None;
        }
        let synthetic_cores = watch.synthetic_core_presses(&events);
        let mut core_at = 0usize;
        let mut click: Option<(i32, i32)> = None;
        for event in events {
            if let Event::ButtonPress(press) = event {
                let synthetic = synthetic_cores.get(core_at).copied().unwrap_or(false);
                core_at += 1;
                if synthetic || press.event != window {
                    continue;
                }
                match press.detail {
                    4 | 5 if app.menu || app.machine.asking() => {
                        let step = draw::MENU_SCROLL_STEP;
                        if press.detail == 4 {
                            app.scroll = app.scroll.saturating_sub(step);
                        } else {
                            app.scroll = app.scroll.saturating_add(step);
                        }
                        app.scroll = draw::clamp_scroll(app.scroll, scene.scroll_max);
                    }
                    3 if app.compact && !app.machine.asking() => app.menu = !app.menu,
                    1 => click = Some((i32::from(press.event_x), i32::from(press.event_y))),
                    _ => {}
                }
            }
        }
        if !watch.accepts_raw_pointer() {
            if let Some((x, y, mask)) = pointer::root_pointer_state(&conn, root) {
                app.fallback_sample = Some((x, y, mask));
                let drive = snap.drive.as_ref().map(|drive| automation::FallbackDrive {
                    x: drive.x,
                    y: drive.y,
                    at_ms: drive.at_ms,
                    pointer_known: drive.pointer_known,
                    resume_seq: drive.resume_seq,
                    inject_seq: drive.inject_seq,
                });
                let input = automation::FallbackInput {
                    phase: app.machine.phase(),
                    x,
                    y,
                    mask,
                    now_ms,
                    sample_age_ms,
                    epoch,
                    injecting: snap.injecting,
                    inject_seq: snap.inject_seq,
                    last_settled_seq: snap.last_settled_seq,
                    drive,
                    after_resume: app.fallback_after_resume,
                    instance: snap.instance,
                };
                if automation::classify_fallback(&input, &mut app.fallback) {
                    let effect = app.machine.user_input(now_ms);
                    note_user_input(&mut app, effect);
                    app.last_used = Instant::now();
                }
            }
        } else {
            app.fallback = automation::FallbackTrack::default();
            app.fallback_sample = None;
        }
        confirmation.finish_frame(confirmation_batch);
        if let Some((x, y)) = click {
            app.last_used = Instant::now();
            on_click(&mut app, &scene, x, y, pause_at_frame, now_ms);
        }
        let effect = app.machine.poll(now_ms);
        note_effect(&mut app, effect);
        if let Some(action) = app.pending.take() {
            app.poller.enqueue(action);
        }
        if !app.menu && !app.machine.asking() {
            app.scroll = 0;
        }
        // The frame loop does not read settings or spawn processes. Menu
        // toggles, login, and xdg-open run only from a click. The poller
        // snapshot is already in memory. This stat of companion-notice is
        // skipped until a second has passed, and the file is read only when
        // its mtime changes.
        let upgrading_file = app.notice.current(&app.config, Instant::now());
        let mascot = mascot_now(&app, &snap, upgrading_file);
        if apply_pack_choice(&mut app, &mut art, mascot) {
            guard.cursor.restore(&conn);
        }
        if snap.connected {
            app.session_id = snap.session_id.clone();
            app.pose = snap.pose.clone();
        } else {
            app.session_id = None;
            app.pose = Pose::Idle;
        }
        complete_squad_nest(&mut app);
        let signals = presentation::signals(
            mascot,
            app.machine.phase() == Phase::Paused,
            &app.pose,
            app.presentation.mood.as_deref(),
            app.presentation.vibe.as_deref(),
        );
        if app.sprites.select(&signals) {
            app.reel = Reel::new(mascot);
        } else {
            app.reel.set_state(mascot);
        }
        app.voice.update(&signals);
        let (frame_ms, count, looped) = app.sprites.timing(mascot);
        app.reel.advance(dt, frame_ms, count, looped);
        let status = display_status(&app);
        let pointer = if app.compact || app.eyes_follow && matches!(app.pose, Pose::Active { .. }) {
            pointer_in_window(&conn, window)
        } else {
            None
        };
        scene = if app.compact && !app.menu && !app.machine.asking() {
            let hover = pointer
                .is_some_and(|(x, y)| x >= 0 && y >= 0 && x < size.0 as i32 && y < size.1 as i32);
            draw::render_compact(
                &app.sprites,
                &app.pose,
                mascot,
                app.reel.frame(),
                &status,
                snap.last_response_usage.as_ref(),
                hover,
                u32::from(screen.height_in_pixels)
                    .saturating_sub(draw::VIEW_MARGIN)
                    .max(1),
            )
        } else {
            draw::render(
                &app.sprites,
                &app.pose,
                mascot,
                app.reel.frame(),
                app.menu && !app.machine.asking(),
                app.machine.asking(),
                Some(status.as_str()),
                app.eyes_follow,
                app.bug_cursor,
                if wayland && app.menu {
                    Some(automation::WAYLAND_AUTOMATION_NOTE)
                } else if !wayland && !watch.accepts_raw_keyboard() && app.menu {
                    Some(automation::KEYBOARD_INTERRUPT_NOTE)
                } else {
                    None
                },
                pointer,
                u32::from(screen.height_in_pixels)
                    .saturating_sub(draw::VIEW_MARGIN)
                    .max(1),
                app.scroll,
            )
        };
        app.scroll = draw::clamp_scroll(app.scroll, scene.scroll_max);
        if (scene.width, scene.height) != size {
            let (x, y) = place(
                screen.width_in_pixels,
                screen.height_in_pixels,
                scene.width,
                scene.height,
            );
            conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(x as i32)
                    .y(y as i32)
                    .width(scene.width)
                    .height(scene.height),
            )
            .map_err(|err| err.to_string())?;
            size = (scene.width, scene.height);
        }
        put_scene(&conn, window, gc, &scene, depth, lsb, red, green, blue)?;
        sync_cursor(
            &mut app,
            &mut guard,
            &art,
            &snap,
            &conn,
            root,
            now_ms,
            sample_age_ms,
        )?;
        conn.flush().map_err(|err| err.to_string())?;
        std::thread::sleep(Duration::from_millis(80));
    }
    Ok(())
}

struct CursorGuard<'a> {
    conn: &'a RustConnection,
    cursor: BugCursor,
}

impl Drop for CursorGuard<'_> {
    fn drop(&mut self) {
        self.cursor.restore(self.conn);
    }
}

fn arm_signals() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_stop as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &action, std::ptr::null_mut());
    }
}

fn note_user_input(app: &mut App, effect: Effect) {
    app.poller.physical_input();
    app.poller.cancel_resume();
    if app.pending.as_deref() == Some("resume") {
        app.pending = None;
    }
    note_effect(app, effect);
}

fn note_effect(app: &mut App, effect: Effect) {
    match effect {
        Effect::Pause => app.pending = Some("pause"),
        Effect::Resume => {
            app.pending = Some("resume");
            // The snapshot can still carry the pre-pause drive until the next
            // poll. Ignore that sequence. If this frame's snapshot is already
            // the post-resume one, `resume_seq_prior` is the sequence before
            // it, and the minimum keeps a drive recorded after the resume.
            app.fallback_after_resume = Some(automation::resume_cutoff(
                app.resume_seq_prior,
                app.seen_resume_seq,
            ));
        }
        Effect::None => {}
    }
}

fn mascot_now(app: &App, snap: &Snapshot, upgrading_file: bool) -> Mascot {
    let session_idle = if snap.connected { snap.idle_ms } else { None };
    let unused = mascot::unused_for_ms(app.last_used.elapsed().as_millis() as u64, session_idle);
    mascot::choose(&mascot::Signals {
        connected: snap.connected,
        upgrading: snap.upgrading || upgrading_file,
        automation_running: app.machine.phase() == Phase::Running,
        unused_for_ms: unused,
        sleep_after_ms: app.sleep_after_ms,
    })
}

fn display_status(app: &App) -> String {
    if app.machine.phase() == Phase::Paused {
        return "Paused. Click the companion to continue.".into();
    }
    app.status.lock().unwrap().clone()
}

/// Apply a completed selection after the picker has loaded assets off the X11
/// loop. Persist on the same thread as the other companion settings writes.
fn apply_pack_choice(app: &mut App, art: &mut pointer::Art, mascot: Mascot) -> bool {
    let Some(receiver) = &app.pack_picker else {
        return false;
    };
    let result = match receiver.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return false,
        Err(mpsc::TryRecvError::Disconnected) => Err("Companion pack picker stopped".into()),
    };
    app.pack_picker = None;
    let result = match result {
        Ok(Some(Selection::Appearance {
            id,
            sprites,
            art: new_art,
        })) => settings::set_appearance_pack(&app.config, &id).map(|()| {
            app.sprites = sprites;
            *art = new_art;
            app.reel = Reel::new(mascot);
            true
        }),
        Ok(Some(Selection::Voice { id, voice })) => {
            settings::set_voice_pack(&app.config, &id).map(|()| {
                app.voice = voice;
                false
            })
        }
        Ok(Some(Selection::Removed { id })) => {
            let (reset_appearance, error) = pack_picker::apply_removed_pack(
                &app.config, &id, &mut app.sprites, art, &mut app.voice,
            );
            if reset_appearance {
                app.reel = Reel::new(mascot);
            }
            if let Some(detail) = error {
                *app.status.lock().unwrap() = format!("Pack removed. Saved choices could not be cleared: {detail}");
            }
            return reset_appearance;
        }
        Ok(None) => return false,
        Err(error) => Err(error),
    };
    match result {
        Ok(appearance_changed) => appearance_changed,
        Err(error) => {
            *app.status.lock().unwrap() = error;
            false
        }
    }
}

fn sync_cursor(
    app: &mut App,
    guard: &mut CursorGuard<'_>,
    art: &pointer::Art,
    snap: &Snapshot,
    conn: &RustConnection,
    root: u32,
    now_ms: u64,
    sample_age_ms: u64,
) -> Result<(), String> {
    let opt_in = app.bug_cursor && snap.connected;
    let motion = if app.machine.phase() == Phase::Running {
        snap.drive.as_ref().map(|drive| Motion {
            kind: drive.kind,
            age_ms: sample_age_ms,
            distance_px: drive.distance_px,
            elapsed_ms: drive.elapsed_ms,
            clickable: drive.clickable,
        })
    } else if opt_in {
        local_motion(app, conn, root, now_ms)
    } else {
        None
    };
    let pose = automation::cursor_pose(app.machine.phase(), opt_in, motion);
    if pose == CursorPose::System || !snap.connected {
        guard.cursor.restore(conn);
        return Ok(());
    }
    let age = motion.map(|item| item.age_ms).unwrap_or(now_ms);
    let frame = automation::cursor_frame(pose, age);
    if guard.cursor.shown() == Some((pose, frame)) {
        if let Some((x, y)) = pointer::root_pointer(conn, root) {
            guard.cursor.follow(conn, x, y);
        }
        return Ok(());
    }
    let image = art.frame(automation::cursor_frame_name(pose, frame));
    if let Err(err) = guard.cursor.apply(conn, image, pose, frame) {
        eprintln!("hypermesh-companion: cursor: {err}");
        guard.cursor.restore(conn);
    } else if let Some((x, y)) = pointer::root_pointer(conn, root) {
        guard.cursor.follow(conn, x, y);
    }
    Ok(())
}

fn local_motion(app: &mut App, conn: &RustConnection, root: u32, now_ms: u64) -> Option<Motion> {
    if let Some(at) = app.click_at {
        if now_ms.saturating_sub(at) < automation::CLICK_FRESH_MS {
            return Some(Motion {
                kind: automation::MotionKind::Click,
                age_ms: now_ms.saturating_sub(at),
                distance_px: 0,
                elapsed_ms: 0,
                clickable: false,
            });
        }
    }
    if let Some(at) = app.key_at {
        if now_ms.saturating_sub(at) < automation::TYPE_FRESH_MS {
            return Some(Motion {
                kind: automation::MotionKind::Type,
                age_ms: now_ms.saturating_sub(at),
                distance_px: 0,
                elapsed_ms: 0,
                clickable: false,
            });
        }
    }
    let Some((x, y)) = pointer::root_pointer(conn, root) else {
        return None;
    };
    let moved = if let Some((px, py, at)) = app.pointer_sample {
        let dx = (x - px).unsigned_abs();
        let dy = (y - py).unsigned_abs();
        let distance = ((u64::from(dx) * u64::from(dx) + u64::from(dy) * u64::from(dy)) as f64)
            .sqrt()
            .round() as u32;
        let elapsed = now_ms.saturating_sub(at).min(u32::MAX as u64) as u32;
        app.pointer_sample = Some((x, y, now_ms));
        if distance >= 4 {
            Some(Motion {
                kind: automation::MotionKind::Move,
                age_ms: 0,
                distance_px: distance,
                elapsed_ms: elapsed.max(1),
                clickable: false,
            })
        } else {
            None
        }
    } else {
        app.pointer_sample = Some((x, y, now_ms));
        None
    };
    moved
}

fn on_click(
    app: &mut App,
    scene: &Scene,
    x: i32,
    y: i32,
    pause_at_frame: Option<u64>,
    now_ms: u64,
) {
    let Some(hit) = scene.hits.iter().find(|hit| hit.contains(x, y)) else {
        return;
    };
    match hit.action {
        Action::ToggleMenu => match automation::bug_click(
            pause_at_frame,
            app.machine.phase(),
            app.machine.pause_origin(),
        ) {
            BugClick::Ask => app.machine.ask(now_ms),
            BugClick::Pause => {
                let effect = app.machine.user_input(now_ms);
                note_user_input(app, effect);
            }
            BugClick::Ignore => {}
            BugClick::ToggleMenu if app.compact && !app.menu && app.session_id.is_some() => {
                start_squad_nest(app);
            }
            BugClick::ToggleMenu => app.menu = !app.menu,
        },
        Action::OpenSquadNest => {
            app.menu = false;
            start_squad_nest(app);
        }
        Action::ContinueAutomation => {
            let effect = app.machine.continue_now(now_ms);
            note_effect(app, effect);
            if effect == Effect::Resume {
                if let Some((session, epoch)) = app.selected_approval.clone() {
                    // Keep Machine's pending-resume state so physical input
                    // publishes a newer pause while this request is in flight.
                    app.pending = None;
                    app.poller.cancel_resume();
                    let status = app.status.clone();
                    let failed = app.guarded_resume_failed.clone();
                    std::thread::spawn(move || {
                        if let Err(error) = crate::visor::approve_selected_session(&session, epoch) {
                            *status.lock().unwrap() = error;
                            failed.store(true, Ordering::SeqCst);
                        }
                    });
                }
                if let Some((x, y, mask)) = app.fallback_sample {
                    app.fallback.rebaseline(x, y, mask);
                }
            }
        }
        Action::DismissAutomation => app.machine.dismiss(now_ms),
        Action::ToggleBugCursor => {
            app.bug_cursor = !app.bug_cursor;
            if let Err(err) = settings::set_bug_cursor(&credentials::config_dir(), app.bug_cursor) {
                *app.status.lock().unwrap() = err;
            }
        }
        Action::ToggleCompact => {
            let compact = !app.compact;
            match settings::set_compact_mode(&app.config, compact) {
                Ok(()) => {
                    app.compact = compact;
                    app.menu = false;
                }
                Err(err) => *app.status.lock().unwrap() = err,
            }
        }
        Action::CompanionPacks => {
            app.menu = false;
            if app.pack_picker.is_none() {
                let config = app.config.clone();
                let (send, receive) = mpsc::channel();
                std::thread::spawn(move || {
                    let _ = send.send(pack_picker::run(&config));
                });
                app.pack_picker = Some(receive);
            }
        }
        Action::OpenSessionCli => {
            app.menu = false;
            let result = app
                .session_id
                .as_deref()
                .ok_or_else(|| "No active session is available".to_owned())
                .and_then(|session| {
                    let executable = std::env::current_exe()
                        .map_err(|_| "could not locate the companion executable".to_owned())?;
                    let executable = executable.to_str().ok_or("companion path is not UTF-8")?;
                    open_terminal_command(&[
                        executable.into(),
                        "--session-cli".into(),
                        session.into(),
                    ])
                    .map_err(|_| "could not open a terminal".to_owned())
                });
            if let Err(error) = result {
                *app.status.lock().unwrap() = error;
            }
        }
        Action::OpenSessionForum | Action::OpenSessionEditor => {
            app.menu = false;
            let destination = if hit.action == Action::OpenSessionForum {
                crate::destinations::Destination::Forum
            } else {
                crate::destinations::Destination::Editor
            };
            let result = app.session_id.as_deref()
                .ok_or_else(|| "No active session is available".to_owned())
                .and_then(|session| crate::destinations::configured(&app.config, session, destination))
                .and_then(crate::destinations::open);
            if let Err(error) = result { *app.status.lock().unwrap() = error; }
        }
        Action::OpenCli => {
            app.menu = false;
            if let Err(err) = open_cli() {
                *app.status.lock().unwrap() = err.to_string();
            }
        }
        Action::Login => {
            app.menu = false;
            start_login(Arc::clone(&app.status), Arc::clone(&app.login_busy));
        }
        Action::OpenBilling => {
            app.menu = false;
            let _ = open_url(pages::BILLING_URL);
        }
        Action::OpenRent => {
            app.menu = false;
            let _ = open_url(pages::RENT_URL);
        }
        Action::OpenDashboard => {
            app.menu = false;
            let _ = open_url(pages::DASHBOARD_URL);
        }
        Action::ToggleEyes => {
            app.eyes_follow = !app.eyes_follow;
            if let Err(err) =
                settings::set_eyes_follow_pointer(&credentials::config_dir(), app.eyes_follow)
            {
                *app.status.lock().unwrap() = err;
            }
        }
        Action::Feedback | Action::McpTrust | Action::McpServers | Action::McpStatus | Action::McpConnections | Action::ChooseSession | Action::ManageCompanions => {
            app.menu = false;
            let status = Arc::clone(&app.status);
            let action = hit.action;
            let confirmation = app.poller.confirmation();
            let session = app.session_id.clone();
            std::thread::spawn(move || {
                let result = if action == Action::Feedback {
                    crate::feedback::run(confirmation)
                } else if action == Action::ManageCompanions {
                    crate::companions::run(confirmation, session.as_deref())
                } else if action == Action::ChooseSession {
                    crate::session_selection::run()
                } else if action == Action::McpTrust {
                    crate::mcp_trust_gui::run()
                } else if action == Action::McpConnections {
                    crate::mcp_connections::run()
                } else if action == Action::McpStatus {
                    crate::mcp_status::run()
                } else {
                    crate::mcp_servers::run()
                };
                if let Err(err) = result {
                    *status.lock().unwrap() = err;
                }
            });
        }
        Action::Permissions => {
            app.menu = false;
            let status = Arc::clone(&app.status);
            std::thread::spawn(move || {
                if let Err(err) = crate::permissions::run() { *status.lock().unwrap() = err; }
            });
        }
        Action::McpProfiles => {
            app.menu = false;
            let status = Arc::clone(&app.status);
            std::thread::spawn(move || {
                if let Err(err) = crate::mcp_profiles::run() {
                    *status.lock().unwrap() = err;
                }
            });
        }
        Action::McpDoctor => {
            app.menu = false;
            if let Err(err) = open_hypermesh_args(&["mcp", "doctor"]) {
                *app.status.lock().unwrap() = err.to_string();
            }
        }
    }
}

fn start_squad_nest(app: &mut App) {
    if app.squad_nest.is_some() {
        return;
    }
    let Some(session) = app.session_id.clone() else {
        *app.status.lock().unwrap() = "Open a Visor session to find its Squad forum.".into();
        return;
    };
    let (send, receive) = mpsc::channel();
    app.squad_nest = Some(receive);
    std::thread::spawn(move || {
        let result = crate::visor::squad_nest_request(&session, None);
        let _ = send.send((session, result));
    });
}

fn complete_squad_nest(app: &mut App) {
    let Some(reply) = &app.squad_nest else { return; };
    let result = reply.try_recv();
    if matches!(&result, Err(mpsc::TryRecvError::Empty)) {
        return;
    }
    app.squad_nest = None;
    let Ok((session, result)) = result else { return; };
    if app.session_id.as_deref() != Some(session.as_str()) {
        return;
    }
    let message = match result {
        Ok(Some(destination)) if open_url(&destination).is_ok() => return,
        Ok(Some(_)) => "Could not open the Squad forum.".into(),
        Ok(None) => {
            app.menu = true;
            "Configure squad-nest.json to open a Squad forum.".into()
        }
        Err(message) => message,
    };
    *app.status.lock().unwrap() = message;
}

fn pointer_in_window(conn: &RustConnection, window: u32) -> Option<(i32, i32)> {
    let reply = conn.query_pointer(window).ok()?.reply().ok()?;
    if !reply.same_screen {
        return None;
    }
    Some((i32::from(reply.win_x), i32::from(reply.win_y)))
}

fn start_login(status: Arc<Mutex<String>>, busy: Arc<Mutex<bool>>) {
    {
        let mut flag = busy.lock().unwrap();
        if *flag {
            return;
        }
        *flag = true;
    }
    *status.lock().unwrap() = "waiting for the browser".into();
    std::thread::spawn(move || {
        let result = hypermesh_session::sign_in(
            &KeyringStore,
            &hypermesh_session::Endpoints::panopticon(),
            false,
            hypermesh_session::display_available(),
            |url| hypermesh_session::open_system_browser(url),
            |device| {
                *status.lock().unwrap() =
                    format!("Enter {} at {}", device.user_code, device.verification_uri);
            },
            |access| {
                if let Ok(tenant) = hypermesh_session::first_tenant(pages::API_BASE, access) {
                    let _ = credentials::write_profile(&credentials::config_dir(), &tenant, "");
                }
                Ok(())
            },
        );
        match result {
            Ok(()) => {
                let _ = credentials::forget_plaintext_credentials(&credentials::config_dir());
                *status.lock().unwrap() = "logged in".into();
            }
            Err(err) => *status.lock().unwrap() = err.to_string(),
        }
        *busy.lock().unwrap() = false;
    });
}

pub(crate) fn open_url(url: &str) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
}

fn open_cli() -> std::io::Result<()> {
    open_hypermesh_args(&[])
}

fn open_hypermesh_args(extra: &[&str]) -> std::io::Result<()> {
    let mut cmd = vec!["hypermesh".to_string()];
    for a in extra {
        cmd.push((*a).to_string());
    }
    open_terminal_command(&cmd)
}

fn open_terminal_command(cmd: &[String]) -> std::io::Result<()> {
    let joined = shell_join(cmd);
    let terminals: &[(&str, Vec<String>)] = &[
        (
            "x-terminal-emulator",
            vec!["-e".into(), "sh".into(), "-c".into(), joined.clone()],
        ),
        (
            "gnome-terminal",
            vec!["--".into(), "sh".into(), "-c".into(), joined.clone()],
        ),
        (
            "konsole",
            vec!["-e".into(), "sh".into(), "-c".into(), joined.clone()],
        ),
        (
            "xfce4-terminal",
            vec!["-e".into(), "sh".into(), "-c".into(), joined.clone()],
        ),
        ("kitty", {
            let mut v = vec!["sh".into(), "-c".into()];
            v.push(joined.clone());
            v
        }),
        (
            "alacritty",
            vec!["-e".into(), "sh".into(), "-c".into(), joined.clone()],
        ),
        ("xterm", vec!["-e".into(), "sh".into(), "-c".into(), joined]),
    ];
    for (bin, args) in terminals {
        if std::process::Command::new(bin).args(args).spawn().is_ok() {
            return Ok(());
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "no terminal emulator found for hypermesh",
    ))
}

fn shell_join(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| format!("'{}'", p.replace('\'', "'\"'\"'")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn place(screen_w: u16, screen_h: u16, width: u32, height: u32) -> (i16, i16) {
    let x = screen_w.saturating_sub(width as u16).saturating_sub(28);
    let y = screen_h.saturating_sub(height as u16).saturating_sub(48);
    (x as i16, y as i16)
}

fn window_visual(conn: &RustConnection, screen_num: usize) -> (u8, u32, u32, u32, u32) {
    if let Some(visual) = argb_visual(conn, screen_num) {
        return visual;
    }
    let screen = &conn.setup().roots[screen_num];
    for depth in &screen.allowed_depths {
        for visual in &depth.visuals {
            if visual.visual_id == screen.root_visual {
                return (
                    depth.depth,
                    visual.visual_id,
                    visual.red_mask,
                    visual.green_mask,
                    visual.blue_mask,
                );
            }
        }
    }
    (
        screen.root_depth,
        screen.root_visual,
        0x00ff_0000,
        0x0000_ff00,
        0x0000_00ff,
    )
}

fn argb_visual(conn: &RustConnection, screen_num: usize) -> Option<(u8, u32, u32, u32, u32)> {
    let screen = &conn.setup().roots[screen_num];
    for depth in &screen.allowed_depths {
        if depth.depth != 32 {
            continue;
        }
        for visual in &depth.visuals {
            if visual.class == VisualClass::TRUE_COLOR {
                return Some((
                    32,
                    visual.visual_id,
                    visual.red_mask,
                    visual.green_mask,
                    visual.blue_mask,
                ));
            }
        }
    }
    None
}

fn raise_above(conn: &RustConnection, screen_num: usize, window: u32) -> Result<(), String> {
    let root = conn.setup().roots[screen_num].root;
    let wm_state = intern(conn, b"_NET_WM_STATE")?;
    let above = intern(conn, b"_NET_WM_STATE_ABOVE")?;
    let skip = intern(conn, b"_NET_WM_STATE_SKIP_TASKBAR")?;
    let event = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window,
        type_: wm_state,
        data: ClientMessageData::from([1, above, skip, 0, 0]),
    };
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<u32, String> {
    Ok(conn
        .intern_atom(false, name)
        .map_err(|err| err.to_string())?
        .reply()
        .map_err(|err| err.to_string())?
        .atom)
}

fn put_scene(
    conn: &RustConnection,
    window: u32,
    gc: u32,
    scene: &Scene,
    depth: u8,
    lsb: bool,
    red: u32,
    green: u32,
    blue: u32,
) -> Result<(), String> {
    let bpp = if depth == 32 { 4 } else { 4 };
    let mut data = Vec::with_capacity(scene.rgba.len());
    let opaque = depth != 32;
    for px in scene.rgba.chunks_exact(4) {
        let (r, g, b, mut a) = (px[0], px[1], px[2], px[3]);
        if opaque && a < 255 {
            // No alpha visual: sit the bug on a dark card instead of a hole.
            let t = a as u32;
            let mix = |c: u8, bg: u8| ((c as u32 * t + bg as u32 * (255 - t)) / 255) as u8;
            let r = mix(r, 18);
            let g = mix(g, 22);
            let b = mix(b, 28);
            a = 255;
            data.extend_from_slice(&pack(r, g, b, a, red, green, blue, lsb, bpp));
        } else {
            data.extend_from_slice(&pack(r, g, b, a, red, green, blue, lsb, bpp));
        }
    }
    conn.put_image(
        ImageFormat::Z_PIXMAP,
        window,
        gc,
        scene.width as u16,
        scene.height as u16,
        0,
        0,
        0,
        depth,
        &data,
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn pack(
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    red: u32,
    green: u32,
    blue: u32,
    lsb: bool,
    bpp: usize,
) -> [u8; 4] {
    let shift = |mask: u32| mask.trailing_zeros();
    let mut pixel = 0u32;
    if red != 0 {
        pixel |= (r as u32) << shift(red);
    }
    if green != 0 {
        pixel |= (g as u32) << shift(green);
    }
    if blue != 0 {
        pixel |= (b as u32) << shift(blue);
    }
    let used = red | green | blue;
    let alpha = (!used) & 0xffff_ffff;
    if alpha != 0 && bpp == 4 {
        pixel |= (a as u32) << shift(alpha);
    }
    if lsb {
        pixel.to_le_bytes()
    } else {
        pixel.to_be_bytes()
    }
}

#[cfg(test)]
mod shell_tests {
    #[test]
    fn shell_arguments_round_trip_without_expansion() {
        let args = vec![
            "".into(),
            "/tmp/Hypermesh's Companion/$HOME;*.sh".into(),
            "line\nbreak".into(),
        ];
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("printf '%s\\0' {}", super::shell_join(&args)),
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            args.join("\0")
                .into_bytes()
                .into_iter()
                .chain([0])
                .collect::<Vec<_>>()
        );
    }
}
