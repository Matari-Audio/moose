//! The moose side, headless: a recording host behind `PluginContext`, the
//! window's handler driven by synthetic events, and the host calls that
//! come out.
use super::*;
use crate::window::Handler;
use crate::window::baseview::{self, Event, MouseEvent};
use keyboard_types::{Key as HostKey, KeyState, KeyboardEvent, Modifiers, NamedKey};
use moose::prelude::*;
use moose_core::editor::ClosureBridge;
use morf::prelude::{Point, knob, toggle};
use morf::scene::prelude::row;
use std::sync::Mutex;

#[derive(Params)]
struct Synth {
    #[param(id = 10, name = "Gain", range = "linear(0, 1)", default = 0.5)]
    gain: FloatParam,
    #[param(id = 20, name = "Voices", range = "discrete(1, 8)", default = 1)]
    voices: IntParam,
    #[param(id = 30, name = "Bypass", default = false)]
    bypass: BoolParam,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Call {
    Begin(u32),
    Set(u32, f64),
    End(u32),
}

type Log = Arc<Mutex<Vec<Call>>>;

fn context(params: &Arc<Synth>) -> (PluginContext, Log) {
    let log = Log::default();
    let (begins, sets, ends) = (log.clone(), log.clone(), log.clone());
    let (writer, reader) = (params.clone(), params.clone());
    let bridge = ClosureBridge {
        begin_edit: Box::new(move |id| begins.lock().unwrap().push(Call::Begin(id))),
        end_edit: Box::new(move |id| ends.lock().unwrap().push(Call::End(id))),
        set_param: Box::new(move |id, v| {
            // A format wrapper writes the store as well as the host.
            writer.set_normalized(id, v);
            sets.lock().unwrap().push(Call::Set(id, v));
        }),
        get_param: Box::new(move |id| reader.get_normalized(id).unwrap_or(0.0)),
        get_param_plain: Box::new(|_| 0.0),
        format_param: Box::new(|_| String::new()),
        request_resize: Box::new(|_, _| false),
        get_meter: Box::new(|_| 0.0),
        get_state: Box::new(Vec::new),
        set_state: Box::new(|_| {}),
        transport: Box::new(|| None),
    };
    (
        PluginContext::from_closures(bridge, params.clone() as Arc<dyn Params>),
        log,
    )
}

/// A gain knob, a voices knob and a bypass toggle, each bound.
fn editor(params: &Arc<Synth>) -> MorfEditor<Synth> {
    MorfEditor::new(params.clone(), Ui::default(), (400, 300), |ui, bridge| {
        let gain = bridge.bind(ui, 10u32, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
        let voices = bridge.bind(ui, 20u32, |ui, id, v| knob(ui, id, "Voices", v, 0.0..=1.0));
        let bypass = bridge.bind_bool(ui, 30u32, |ui, id, on| toggle(ui, id, "Bypass", on));
        row([gain, voices, bypass])
    })
}

/// The editor opened on a recording host, and the window handler over it.
fn open(params: &Arc<Synth>) -> (MorfEditor<Synth>, Handler<Session<Synth>>, Log) {
    open_with(params, editor(params))
}

fn open_with(
    params: &Arc<Synth>,
    mut editor: MorfEditor<Synth>,
) -> (MorfEditor<Synth>, Handler<Session<Synth>>, Log) {
    let (context, log) = context(params);
    let shared = editor.ensure_shared();
    lock(&shared)
        .view
        .bridge
        .attach(context.with_params(params.clone()));
    let mut h = Handler::new(shared, editor.requests.clone(), (400, 300), 1.0);
    h.step();
    (editor, h, log)
}

fn centre(editor: &MorfEditor<Synth>, param: u32) -> Point {
    let s = lock(editor.ready_shared().expect("editor initialized"));
    let f =
        s.ui.scene()
            .unwrap()
            .surface(&crate::widget_id(param))
            .unwrap()
            .frame;
    Point::new(f.x + f.size.width / 2.0, f.y + f.size.height / 2.0)
}

fn mouse(h: &mut Handler<Session<Synth>>, event: MouseEvent) {
    h.on_event_inner(&Event::Mouse(event));
}

fn at(h: &mut Handler<Session<Synth>>, p: Point) {
    mouse(
        h,
        MouseEvent::CursorMoved {
            position: baseview::dpi::PhysicalPosition::new(p.x, p.y),
            modifiers: Modifiers::default(),
        },
    );
}

fn press(h: &mut Handler<Session<Synth>>, down: bool) {
    let (button, modifiers) = (baseview::MouseButton::Left, Modifiers::default());
    mouse(
        h,
        if down {
            MouseEvent::ButtonPressed { button, modifiers }
        } else {
            MouseEvent::ButtonReleased { button, modifiers }
        },
    );
}

fn calls(log: &Log) -> Vec<Call> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// Every Set sits between one Begin and one End on its own id.
fn bracketed(calls: &[Call], id: u32) -> bool {
    let mut open = false;
    for call in calls {
        match *call {
            Call::Begin(i) if i == id => {
                if open {
                    return false;
                }
                open = true;
            }
            Call::End(i) if i == id => {
                if !open {
                    return false;
                }
                open = false;
            }
            Call::Set(i, _) if i == id && !open => return false,
            _ => {}
        }
    }
    !open
}

#[test]
fn a_drag_is_one_host_gesture_and_the_value_lands_inside_it() {
    let params = Arc::new(Synth::default());
    let (editor, mut h, log) = open(&params);
    let p = centre(&editor, 10);
    at(&mut h, p);
    press(&mut h, true);
    h.step();
    for dy in 1..=6 {
        at(&mut h, Point::new(p.x, p.y - f64::from(dy) * 5.0));
        h.step();
    }
    press(&mut h, false);
    h.step();
    h.step();
    let c = calls(&log);
    assert_eq!(c.first(), Some(&Call::Begin(10)), "{c:?}");
    assert_eq!(c.last(), Some(&Call::End(10)), "{c:?}");
    assert!(c.iter().filter(|c| matches!(c, Call::Set(10, _))).count() >= 5);
    assert!(bracketed(&c, 10), "{c:?}");
    assert!(params.gain.value() > 0.5, "dragging up raised the gain");
}

#[test]
fn a_key_step_is_one_bracket_and_the_late_pair_is_not_a_second_one() {
    let params = Arc::new(Synth::default());
    let (editor, mut h, log) = open(&params);
    lock(editor.ready_shared().unwrap())
        .ui
        .focus(crate::widget_id(10u32));
    h.step();
    for state in [KeyState::Down, KeyState::Up] {
        h.on_event_inner(&Event::Keyboard(KeyboardEvent {
            state,
            key: HostKey::Named(NamedKey::ArrowUp),
            modifiers: Modifiers::default(),
            ..KeyboardEvent::default()
        }));
    }
    for _ in 0..4 {
        h.step();
    }
    let c = calls(&log);
    assert!(
        matches!(c.as_slice(), [Call::Begin(10), Call::Set(10, v), Call::End(10)] if *v > 0.5),
        "{c:?}"
    );
}

#[test]
fn a_toggle_click_sets_the_bool_inside_its_press_release_bracket() {
    let params = Arc::new(Synth::default());
    let (editor, mut h, log) = open(&params);
    at(&mut h, centre(&editor, 30));
    press(&mut h, true);
    press(&mut h, false);
    for _ in 0..3 {
        h.step();
    }
    let c = calls(&log);
    assert_eq!(c, [Call::Begin(30), Call::Set(30, 1.0), Call::End(30)]);
    assert!(params.bypass.value());
}

#[test]
fn a_discrete_drag_sends_only_whole_steps_and_accumulates_between_them() {
    let params = Arc::new(Synth::default());
    let (editor, mut h, log) = open(&params);
    let p = centre(&editor, 20);
    at(&mut h, p);
    press(&mut h, true);
    h.step();
    // 1 px at a time: each move alone is under one of the seven steps.
    for dy in 1..=40 {
        at(&mut h, Point::new(p.x, p.y - f64::from(dy)));
        h.step();
    }
    press(&mut h, false);
    h.step();
    h.step();
    let c = calls(&log);
    let sets: Vec<f64> = c
        .iter()
        .filter_map(|c| match c {
            Call::Set(20, v) => Some(*v),
            _ => None,
        })
        .collect();
    assert!(
        !sets.is_empty(),
        "small moves accumulated into a step: {c:?}"
    );
    for v in sets {
        let steps = v * 7.0;
        assert!((steps - steps.round()).abs() < 1e-9, "{v} is a whole step");
    }
    assert!(bracketed(&c, 20), "{c:?}");
}

#[test]
fn closing_mid_drag_ends_the_gesture_without_another_frame() {
    let params = Arc::new(Synth::default());
    let (mut editor, mut h, log) = open(&params);
    at(&mut h, centre(&editor, 10));
    press(&mut h, true);
    // The press frame delivers the edge; the next tree dispatches it.
    h.step();
    h.step();
    assert_eq!(calls(&log), [Call::Begin(10)]);
    editor.close();
    assert_eq!(calls(&log), [Call::End(10)]);
    editor.close();
    assert!(calls(&log).is_empty(), "a second close owes nothing");
}

#[test]
fn a_state_load_ends_the_gesture_in_flight() {
    let params = Arc::new(Synth::default());
    let (mut editor, mut h, log) = open(&params);
    let p = centre(&editor, 10);
    at(&mut h, p);
    press(&mut h, true);
    h.step();
    h.step();
    editor.state_changed();
    assert_eq!(calls(&log), [Call::Begin(10), Call::End(10)]);
    // A button still held re-captures as a fresh press: whatever follows is
    // its own bracket, never a value outside one.
    at(&mut h, Point::new(p.x, p.y - 30.0));
    h.step();
    at(&mut h, Point::new(p.x, p.y - 60.0));
    h.step();
    press(&mut h, false);
    h.step();
    h.step();
    let c = calls(&log);
    assert!(bracketed(&c, 10), "{c:?}");
}

#[test]
fn a_control_that_leaves_the_tree_mid_drag_ends_its_gesture() {
    let params = Arc::new(Synth::default());
    let hidden = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hide = hidden.clone();
    let editor = MorfEditor::new(
        params.clone(),
        Ui::default(),
        (400, 300),
        move |ui, bridge| {
            if hide.load(std::sync::atomic::Ordering::Relaxed) {
                return row([]);
            }
            bridge.bind(ui, 10u32, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0))
        },
    );
    let (editor, mut h, log) = open_with(&params, editor);
    let p = centre(&editor, 10);
    at(&mut h, p);
    press(&mut h, true);
    h.step();
    at(&mut h, Point::new(p.x, p.y - 30.0));
    h.step();
    h.step();
    let c = calls(&log);
    assert!(
        matches!(c.as_slice(), [Call::Begin(10), .., Call::Set(10, _)]),
        "{c:?}"
    );
    hidden.store(true, std::sync::atomic::Ordering::Relaxed);
    editor.requests.redraw();
    h.step();
    assert_eq!(calls(&log), [Call::End(10)]);
    let s = lock(editor.ready_shared().unwrap());
    assert_eq!(
        s.view.bridge.value(10u32).to_bits(),
        params.get_normalized(10).unwrap().to_bits(),
        "the store's value, not the drag's"
    );
}

#[test]
fn one_parameter_bound_twice_still_paints_and_brackets_by_parameter() {
    let params = Arc::new(Synth::default());
    let editor = MorfEditor::new(params.clone(), Ui::default(), (400, 300), |ui, bridge| {
        let a = bridge.bind(ui, 10u32, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
        let field = crate::widget_id(10u32).field("fine");
        let b = bridge.bind_as(ui, 10u32, field, |ui, id, v| {
            knob(ui, id, "Fine", v, 0.0..=1.0)
        });
        row([a, b])
    });
    let (editor, mut h, log) = open_with(&params, editor);
    let fine = {
        let s = lock(editor.ready_shared().unwrap());
        let scene = s.ui.scene().expect("the tree resolved");
        let f = scene.surface("param/10/fine").expect("both controls").frame;
        Point::new(f.x + f.size.width / 2.0, f.y + f.size.height / 2.0)
    };
    at(&mut h, fine);
    press(&mut h, true);
    h.step();
    at(&mut h, Point::new(fine.x, fine.y - 30.0));
    h.step();
    press(&mut h, false);
    h.step();
    h.step();
    let c = calls(&log);
    assert!(
        matches!(
            c.as_slice(),
            [Call::Begin(10), .., Call::Set(10, _), Call::End(10)]
        ),
        "{c:?}"
    );
}

#[test]
fn host_automation_wakes_an_idle_editor_and_is_what_the_tree_reads() {
    let params = Arc::new(Synth::default());
    let (_editor, mut h, log) = open(&params);
    for _ in 0..600 {
        h.step();
    }
    assert!(!h.step(), "settled");
    params.set_normalized(10, 0.9);
    assert!(h.step(), "automation is a frame");
    assert!(
        calls(&log).is_empty(),
        "reading automation sends nothing back"
    );
}

#[test]
fn a_read_only_parameter_never_reaches_the_host() {
    #[derive(Params)]
    struct Meter {
        #[param(id = 1, name = "Level", default = 0.0, flags = "readonly")]
        level: FloatParam,
    }
    let params = Arc::new(Meter::default());
    let (context, log) = {
        let log = Log::default();
        let l = log.clone();
        let bridge = ClosureBridge {
            begin_edit: Box::new(move |id| l.lock().unwrap().push(Call::Begin(id))),
            end_edit: Box::new(|_| {}),
            set_param: Box::new(|_, _| {}),
            get_param: Box::new(|_| 0.0),
            get_param_plain: Box::new(|_| 0.0),
            format_param: Box::new(|_| String::new()),
            request_resize: Box::new(|_, _| false),
            get_meter: Box::new(|_| 0.0),
            get_state: Box::new(Vec::new),
            set_state: Box::new(|_| {}),
            transport: Box::new(|| None),
        };
        (
            PluginContext::from_closures(bridge, params.clone() as Arc<dyn Params>),
            log,
        )
    };
    let mut bridge = Bridge::new(params.clone());
    bridge.attach(context.with_params(params));
    let mut ui = Ui::default();
    let el = bridge.bind(&mut ui, 1u32, |ui, id, v| {
        *v = 0.7;
        knob(ui, id, "Level", v, 0.0..=1.0)
    });
    ui.frame(el, None, morf::prelude::Input::default(), 0.0)
        .unwrap();
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn set_size_holds_the_floor_and_a_fixed_editor_refuses() {
    let params = Arc::new(Synth::default());
    let mut fixed = editor(&params);
    assert!(!fixed.can_resize());
    assert!(!fixed.set_size(500, 400));
    let mut sized = editor(&params).resizable((200, 100));
    assert_eq!(sized.min_size(), (200, 100));
    assert!(!sized.set_size(199, 400));
    assert!(sized.set_size(200, 100));
    assert_eq!(sized.size(), (200, 100));
}

/// Host scale is strictly per-instance so editors on monitors with different
/// DPI factors (e.g. 100% + 200%) do not clobber one another.
#[test]
fn separate_editors_hold_independent_host_scales() {
    let params = Arc::new(Synth::new());
    let mut first = editor(&params);
    let mut second = editor(&params);
    let third = editor(&params);
    first.set_scale_factor(1.0);
    second.set_scale_factor(2.0);
    assert_eq!(first.scale.get(), Some(1.0));
    assert_eq!(second.scale.get(), Some(2.0));
    assert_eq!(third.scale.get(), None);
}

/// The host scale pins the window, never times the OS scale; macOS follows
/// its own backing scale.
#[test]
fn the_host_scale_is_the_window_scale_off_macos() {
    let mut scale = crate::HostScale::default();
    scale.set(1.25);
    let expected = (!cfg!(target_os = "macos")).then_some(1.25);
    assert_eq!(scale.policy(), expected);
}

#[test]
fn a_changed_callback_wakes_an_idle_editor() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let params = Arc::new(Synth::default());
    let dirty = Arc::new(AtomicBool::new(false));
    let d = dirty.clone();
    let editor = editor(&params).changed(move || d.swap(false, Ordering::Relaxed));
    let (_editor, mut h, _) = open_with(&params, editor);
    for _ in 0..600 {
        h.step();
    }
    assert!(!h.step(), "settled");
    dirty.store(true, Ordering::Relaxed);
    assert!(h.step(), "a meter outside the params is a frame");
    assert!(!h.step(), "and only one");
}

/// The zoom a handler over `editor` settles at, `physical` pixels at `scale`.
fn zoom_at(editor: &MorfEditor<Synth>, physical: (u32, u32), scale: f64) -> f64 {
    let mut h = Handler::new(
        Arc::clone(editor.ready_shared().unwrap()),
        editor.requests.clone(),
        physical,
        scale,
    );
    h.step();
    h.driver.ui_scale() / scale
}

#[test]
#[allow(
    clippy::float_cmp,
    reason = "the zooms are exact ratios of whole sizes"
)]
fn a_resized_window_fits_the_design_size_unless_the_zoom_is_fixed() {
    let params = Arc::new(Synth::default());
    let fit = editor(&params).resizable((200, 150));
    assert_eq!(zoom_at(&fit, (400, 300), 1.0), 1.0, "design size");
    assert_eq!(
        zoom_at(&fit, (600, 450), 1.5),
        1.0,
        "design size, host scale"
    );
    assert_eq!(zoom_at(&fit, (800, 600), 1.0), 2.0);
    assert_eq!(zoom_at(&fit, (1600, 900), 2.0), 1.5, "the tighter axis");
    let fixed = editor(&params).resizable((200, 150)).fixed_zoom();
    assert_eq!(zoom_at(&fixed, (800, 600), 1.0), 1.0);
}

#[test]
fn canvas_drag_brackets_values_and_ends_when_absent() {
    let params = Arc::new(Synth::default());
    let (context, log) = context(&params);
    let mut bridge = Bridge::new(params.clone());
    bridge.attach(context.with_params(params));
    bridge.drag_gesture(10u32, 0.7);
    bridge.end_unbound();
    bridge.drag_gesture(10u32, 0.8);
    bridge.end_unbound();
    bridge.end_unbound();
    assert_eq!(
        calls(&log),
        [
            Call::Begin(10),
            Call::Set(10, 0.7),
            Call::Set(10, 0.8),
            Call::End(10)
        ]
    );
}

#[test]
fn wheel_hold_is_one_gesture_and_releases_after_an_earlier_unbind() {
    let params = Arc::new(Synth::default());
    let (context, log) = context(&params);
    let mut bridge = Bridge::new(params.clone());
    bridge.attach(context.with_params(params));
    let mut ui = Ui::default();
    bridge.hold(10u32, true);
    bridge.bind(&mut ui, 10u32, |ui, id, v| {
        *v = 0.7;
        knob(ui, id, "Gain", v, 0.0..=1.0)
    });
    bridge.end_unbound();
    bridge.hold(10u32, true);
    bridge.bind(&mut ui, 10u32, |ui, id, v| {
        *v = 0.8;
        knob(ui, id, "Gain", v, 0.0..=1.0)
    });
    bridge.end_unbound();
    bridge.hold(10u32, false);
    assert_eq!(
        calls(&log),
        [
            Call::Begin(10),
            Call::Set(10, 0.7),
            Call::Set(10, 0.8),
            Call::End(10)
        ]
    );
    bridge.hold(10u32, true);
    bridge.end_unbound();
    bridge.hold(10u32, true);
    bridge.hold(10u32, false);
    assert_eq!(
        calls(&log),
        [
            Call::Begin(10),
            Call::End(10),
            Call::Begin(10),
            Call::End(10)
        ]
    );
}

#[test]
fn user_zoom_multiplies_fit_and_rejects_invalid_factors() {
    let params = Arc::new(Synth::default());
    let zoomed = editor(&params).user_zoom(|_| 1.5);
    assert_eq!(
        zoom_at(&zoomed, (800, 600), 1.0).to_bits(),
        3.0_f64.to_bits()
    );
    let invalid = editor(&params).user_zoom(|_| f64::NAN);
    assert_eq!(
        zoom_at(&invalid, (800, 600), 1.0).to_bits(),
        2.0_f64.to_bits()
    );
}

#[test]
fn hooks_receive_input_and_diagnostics_after_requests_are_replaced() {
    use crate::window::baseview::{EventStatus, WindowEvent};
    let params = Arc::new(Synth::default());
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let files = events.clone();
    let cancelled = events.clone();
    let logged = events.clone();
    let keys = events.clone();
    let mut editor = editor(&params)
        .on_files(move |_, _, paths, dropped| {
            files
                .lock()
                .unwrap()
                .push(format!("{}:{dropped}", paths[0].display()));
            true
        })
        .on_cancel(move |_| cancelled.lock().unwrap().push("cancel".into()))
        .on_log(move |line| logged.lock().unwrap().push(line.into()))
        .on_key(move |_, key| {
            keys.lock().unwrap().push(format!("key:{}", key.down));
            true
        });
    editor.reset_requests();
    let (editor, mut handler, _) = open_with(&params, editor);
    let status = handler.on_event_inner(&Event::Keyboard(KeyboardEvent {
        state: KeyState::Down,
        key: HostKey::Character("a".into()),
        ..KeyboardEvent::default()
    }));
    assert_eq!(status, EventStatus::Captured);
    let paths = [std::path::PathBuf::from("sample.wav")];
    assert!(handler.driver.drop_files(
        &mut lock(editor.ready_shared().unwrap()),
        Point::new(1.0, 2.0),
        morf::input::Mods::default(),
        &paths,
        true
    ));
    lock(editor.ready_shared().unwrap())
        .view
        .log("renderer message");
    handler.on_event_inner(&Event::Window(WindowEvent::Unfocused));
    handler.step();
    assert_eq!(
        *events.lock().unwrap(),
        ["key:true", "sample.wav:true", "renderer message", "cancel"]
    );
}

#[test]
fn close_cancels_app_gestures_and_flushes_persistence() {
    let params = Arc::new(Synth::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let cancelled = Arc::clone(&events);
    let closed = Arc::clone(&events);
    let mut editor = editor(&params)
        .on_cancel(move |_| cancelled.lock().unwrap().push("cancel"))
        .on_close(move || closed.lock().unwrap().push("persist"));
    editor.close();
    assert_eq!(*events.lock().unwrap(), ["cancel", "persist"]);
    drop(editor);
    assert_eq!(*events.lock().unwrap(), ["cancel", "persist", "persist"]);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated X11 display"]
fn floating_editor_reopens_with_native_hooks_and_send_controller() {
    use std::sync::mpsc::channel;
    use std::time::Duration;
    fn assert_send<T: Send>() {}
    assert_send::<MorfEditor<Synth>>();
    assert_send::<Handle>();
    let params = Arc::new(Synth::default());
    let (send, receive) = channel();
    let (pointer_send, pointer_receive) = channel();
    let mut editor = editor(&params)
        .on_x11_window(move |id| {
            send.send(id).unwrap();
        })
        .hide_pointer(move |_| {
            let _ = pointer_send.send(());
            false
        })
        .wheel_policy(window::WheelPolicy::new(3.0, window::WheelAcceleration::Fling).unwrap());
    for _ in 0..2 {
        let (context, _) = context(&params);
        editor.open(RawWindowHandle::X11(0), context);
        assert!(
            receive
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .is_some()
        );
        pointer_receive
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        editor.close();
        assert_eq!(receive.recv_timeout(Duration::from_secs(10)).unwrap(), None);
    }
}

#[test]
fn dialog_owner_is_published_and_cleared_without_owning_the_native_handle() {
    let params = Arc::new(Synth::default());
    let owners = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&owners);
    let mut editor = editor(&params).on_win32_parent(move |owner| {
        observed.lock().unwrap().push(owner);
    });
    editor.publish_win32_parent(Some(RawWindowHandle::Win32(
        std::ptr::without_provenance_mut(7),
    )));
    editor.publish_win32_parent(Some(RawWindowHandle::X11(8)));
    editor.close();
    assert_eq!(*owners.lock().unwrap(), [Some(7), None]);
    let parent = ParentWindow::win32(7);
    assert!(matches!(parent.0, RawWindowHandle::Win32(pointer) if pointer.addr() == 7));
}

#[test]
fn dropping_editor_revokes_the_dialog_owner() {
    let params = Arc::new(Synth::default());
    let owner = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&owner);
    let mut editor = editor(&params).on_win32_parent(move |value| {
        *observed.lock().unwrap() = value;
    });
    editor.publish_win32_parent(Some(RawWindowHandle::Win32(
        std::ptr::without_provenance_mut(7),
    )));
    assert_eq!(*owner.lock().unwrap(), Some(7));
    drop(editor);
    assert_eq!(*owner.lock().unwrap(), None);
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn param_at_resolves_bound_widgets_and_rejects_empty_space() {
    let params = Arc::new(Synth::default());
    let (mut editor, _handler, _log) = open(&params);

    for param_id in [10u32, 20, 30] {
        let pt = centre(&editor, param_id);
        assert_eq!(
            editor.param_at(pt.x.round() as i32, pt.y.round() as i32),
            Some(param_id),
            "centre of param {param_id} widget must resolve to Some({param_id})"
        );
    }

    assert_eq!(editor.param_at(-10, -10), None);
    assert_eq!(editor.param_at(399, 299), None);

    // Resizing scales logical coordinates by fit zoom; `param_at` maps through zoom.
    let pt_gain = centre(&editor, 10);
    editor = editor.resizable((200, 150));
    assert!(editor.set_size(800, 600));
    assert_eq!(
        editor.param_at(
            (pt_gain.x * 2.0).round() as i32,
            (pt_gain.y * 2.0).round() as i32
        ),
        Some(10),
        "2x zoomed logical coordinates must resolve to the same bound parameter"
    );

    // Unknown parameter IDs must still draw via `bind_as` without being
    // published to `param_at`.
    let unknown_view = MorfEditor::new(params.clone(), Ui::default(), (400, 300), |ui, bridge| {
        let known = bridge.bind(ui, 10u32, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
        let unknown = bridge.bind(ui, 999_999u32, |ui, id, v| {
            knob(ui, id, "Unknown", v, 0.0..=1.0)
        });
        row([known, unknown])
    });
    let (unknown_editor, _h2, _log2) = open_with(&params, unknown_view);
    let known_pt = centre(&unknown_editor, 10);
    let unknown_pt = centre(&unknown_editor, 999_999);
    assert_eq!(
        unknown_editor.param_at(known_pt.x.round() as i32, known_pt.y.round() as i32),
        Some(10)
    );
    assert_eq!(
        unknown_editor.param_at(unknown_pt.x.round() as i32, unknown_pt.y.round() as i32),
        None
    );
}

#[test]
fn bridge_request_resize_routes_to_host_context() {
    let params = Arc::new(Synth::default());
    let requested = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
    let seen = Arc::clone(&requested);
    let (writer, reader) = (params.clone(), params.clone());
    let bridge = ClosureBridge {
        begin_edit: Box::new(|_| {}),
        end_edit: Box::new(|_| {}),
        set_param: Box::new(move |id, v| writer.set_normalized(id, v)),
        get_param: Box::new(move |id| reader.get_normalized(id).unwrap_or(0.0)),
        get_param_plain: Box::new(|_| 0.0),
        format_param: Box::new(|_| String::new()),
        request_resize: Box::new(move |w, h| {
            seen.lock().unwrap().push((w, h));
            true
        }),
        get_meter: Box::new(|_| 0.0),
        get_state: Box::new(Vec::new),
        set_state: Box::new(|_| {}),
        transport: Box::new(|| None),
    };
    let ctx = PluginContext::from_closures(bridge, params.clone() as Arc<dyn Params>)
        .with_params(params.clone());
    let mut ui_bridge = Bridge::new(params);
    assert!(!ui_bridge.request_resize(640, 480));
    ui_bridge.attach(ctx);
    assert!(ui_bridge.request_resize(960, 640));
    assert_eq!(*requested.lock().unwrap(), vec![(960, 640)]);
}

#[test]
fn session_zoom_rejects_zero_non_finite_and_overflowing_inputs() {
    let params = Arc::new(Synth::default());
    let editor =
        MorfEditor::new(params, Ui::default(), (0.0, 0.0), |_, _| row([])).user_zoom(|_| f64::MAX);
    let session = lock(editor.ready_shared().unwrap());

    // Zero design size previously divided by 0.0 -> Inf / NaN.
    let z = session.view.zoom(Size::new(400.0, 300.0));
    assert!(
        z.is_finite() && z > 0.0,
        "zoom must stay finite positive: {z}"
    );

    // Non-finite and zero window dimensions must also stay finite positive.
    for bad_window in [
        Size::new(0.0, 300.0),
        Size::new(400.0, 0.0),
        Size::new(f64::NAN, 300.0),
        Size::new(f64::INFINITY, 300.0),
    ] {
        let z = session.view.zoom(bad_window);
        assert!(z.is_finite() && z > 0.0);
    }

    drop(session);

    // Non-zero design with overflowing `fit * user_zoom` must fall back to 1.0.
    let editor2 = MorfEditor::new(
        Arc::new(Synth::default()),
        Ui::default(),
        (100.0, 100.0),
        |_, _| row([]),
    )
    .user_zoom(|_| f64::MAX);
    let session2 = lock(editor2.ready_shared().unwrap());
    let z = session2.view.zoom(Size::new(1000.0, 1000.0));
    assert_eq!(z, 1.0);
    let stored = f64::from_bits(session2.view.last_zoom.load(Ordering::Relaxed));
    assert_eq!(stored, 1.0);
}

#[test]
fn set_scale_factor_rejects_non_finite_and_non_positive_values() {
    let mut editor = MorfEditor::new(
        Arc::new(Synth::default()),
        Ui::default(),
        (320, 200),
        |_, _| row([]),
    );
    for bad in [0.0, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        editor.set_scale_factor(bad);
        assert!(
            editor.scale.policy().is_none(),
            "degenerate scale {bad} must not populate HostScale"
        );
    }

    editor.set_scale_factor(1.75);
    #[cfg(not(target_os = "macos"))]
    assert_eq!(editor.scale.policy(), Some(1.75));
    #[cfg(target_os = "macos")]
    assert_eq!(editor.scale.policy(), None);

    // Subsequent bad scale must not overwrite a valid scale.
    editor.set_scale_factor(f64::NAN);
    #[cfg(not(target_os = "macos"))]
    assert_eq!(editor.scale.policy(), Some(1.75));
}

#[test]
fn set_size_rejects_zero_dimensions_even_with_zero_min() {
    let mut editor = MorfEditor::new(
        Arc::new(Synth::default()),
        Ui::default(),
        (320, 200),
        |_, _| row([]),
    )
    .resizable((0, 0));
    assert!(!editor.set_size(0, 200));
    assert!(!editor.set_size(320, 0));
    assert!(!editor.set_size(0, 0));
    assert_eq!(editor.size(), (320, 200));
    assert!(editor.set_size(400, 300));
    assert_eq!(editor.size(), (400, 300));
}

#[test]
fn close_disarms_waker_before_on_close_callback() {
    let waker_slot: Arc<Mutex<Option<EditorWaker>>> = Arc::new(Mutex::new(None));
    let seen_pending_after_wake = Arc::new(AtomicBool::new(true));
    let waker_for_close = Arc::clone(&waker_slot);
    let seen_flag = Arc::clone(&seen_pending_after_wake);

    let mut editor = MorfEditor::new(
        Arc::new(Synth::default()),
        Ui::default(),
        (320, 200),
        |_, _| row([]),
    )
    .on_close(move || {
        let waker = waker_for_close.lock().unwrap().clone().unwrap();
        waker.wake();
        // If `active_requests` was already cleared, `wake()` sees `None`
        // and clears `pending` back to `false`.
        seen_flag.store(waker.pending.load(Ordering::Acquire), Ordering::Release);
    });
    *waker_slot.lock().unwrap() = Some(editor.waker());

    editor.close();
    assert!(
        !seen_pending_after_wake.load(Ordering::Acquire),
        "close() must disarm active_requests before running on_close"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reset_requests_recovers_from_poisoned_x11_lock() {
    let mut editor = MorfEditor::new(
        Arc::new(Synth::default()),
        Ui::default(),
        (320, 200),
        |_, _| row([]),
    )
    .on_x11_window(|_| {});
    let lock_clone = Arc::clone(&editor.x11_requests);
    let _ = std::thread::spawn(move || {
        let _guard = lock_clone.lock().unwrap();
        panic!("poison x11_requests");
    })
    .join();
    assert!(editor.x11_requests.is_poisoned());
    // Must recover instead of panicking on `.expect(...)`.
    editor.reset_requests();
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn new_lazy_defers_ui_creation_until_open_and_close_releases_caches_cleanly() {
    use std::sync::atomic::AtomicUsize;

    let params = Arc::new(Synth::default());
    let ui_builds = Arc::new(AtomicUsize::new(0));
    let builds_headless = Arc::clone(&ui_builds);

    // 1. A headless / never-opened lazy editor must never construct `Ui`, even
    //    across builder hooks, resize, scale, param_at, state_changed, close, and drop.
    let closed_count = Arc::new(AtomicUsize::new(0));
    let closed_ref = Arc::clone(&closed_count);
    let mut headless = MorfEditor::new_lazy(
        params.clone(),
        (400, 300),
        move || {
            builds_headless.fetch_add(1, Ordering::AcqRel);
            Ui::default()
        },
        |ui, bridge| {
            let gain = bridge.bind(ui, 10u32, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
            row([gain])
        },
    )
    .resizable((200, 150))
    .changed(|| false)
    .on_close(move || {
        closed_ref.fetch_add(1, Ordering::AcqRel);
    });

    assert!(!headless.is_ui_initialized());
    assert_eq!(ui_builds.load(Ordering::Acquire), 0);
    assert_eq!(headless.size(), (400, 300));
    assert!(headless.can_resize());
    assert!(headless.set_size(480, 320));
    headless.set_scale_factor(1.5);
    assert_eq!(headless.param_at(50, 50), None);
    headless.state_changed();
    headless.close();
    assert!(!headless.is_ui_initialized());
    assert_eq!(ui_builds.load(Ordering::Acquire), 0);
    assert_eq!(closed_count.load(Ordering::Acquire), 1);
    drop(headless);
    assert_eq!(ui_builds.load(Ordering::Acquire), 0);
    assert_eq!(closed_count.load(Ordering::Acquire), 2);

    // 2. Opening a lazy editor constructs `Ui` once; `close()` releases transient
    //    bridge caches (bound_widgets + text_cache) cleanly; reopening repopulates
    //    them without rebuilding `Ui`.
    let builds_open = Arc::clone(&ui_builds);
    let lazy = MorfEditor::new_lazy(
        params.clone(),
        (400, 300),
        move || {
            builds_open.fetch_add(1, Ordering::AcqRel);
            Ui::default()
        },
        |ui, bridge| {
            let _label = bridge.text_str(10u32).to_owned();
            let gain = bridge.bind(ui, 10u32, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
            let bypass = bridge.bind_bool(ui, 30u32, |ui, id, on| toggle(ui, id, "Bypass", on));
            row([gain, bypass])
        },
    );
    assert!(!lazy.is_ui_initialized());
    assert_eq!(ui_builds.load(Ordering::Acquire), 0);

    let (mut editor, mut h, _log) = open_with(&params, lazy);
    assert!(editor.is_ui_initialized());
    assert_eq!(ui_builds.load(Ordering::Acquire), 1);

    // First frame populated both bound_widgets and text_cache.
    let pt_gain = centre(&editor, 10);
    assert_eq!(
        editor.param_at(pt_gain.x.round() as i32, pt_gain.y.round() as i32),
        Some(10)
    );
    {
        let s = lock(editor.ready_shared().unwrap());
        let (widgets_cap, text_cap) = s.view.bridge.transient_cache_capacities();
        assert!(
            widgets_cap > 0,
            "bound_widgets should be populated while open"
        );
        assert!(
            text_cap > 0,
            "text_cache should be populated after text_str"
        );
    }

    // Close must release transient bridge caches completely (0 retained capacity)
    // and clear param_at hits.
    editor.close();
    assert_eq!(
        editor.param_at(pt_gain.x.round() as i32, pt_gain.y.round() as i32),
        None
    );
    {
        let s = lock(editor.ready_shared().unwrap());
        let (widgets_cap, text_cap) = s.view.bridge.transient_cache_capacities();
        assert_eq!(widgets_cap, 0, "close() must drop bound_widgets capacity");
        assert_eq!(text_cap, 0, "close() must drop text_cache capacity");
    }

    // Reopen cleanly: re-attach context and step a frame; `make_ui` is NOT called again,
    // caches repopulate, and host gestures still bracket cleanly.
    let (reopen_ctx, reopen_log) = context(&params);
    lock(editor.ready_shared().unwrap())
        .view
        .bridge
        .attach(reopen_ctx.with_params(params.clone()));
    h.step();
    assert_eq!(ui_builds.load(Ordering::Acquire), 1);
    let pt_gain_reopened = centre(&editor, 10);
    assert_eq!(
        editor.param_at(
            pt_gain_reopened.x.round() as i32,
            pt_gain_reopened.y.round() as i32
        ),
        Some(10)
    );
    {
        let s = lock(editor.ready_shared().unwrap());
        let (widgets_cap, text_cap) = s.view.bridge.transient_cache_capacities();
        assert!(widgets_cap > 0);
        assert!(text_cap > 0);
    }

    // Verify interaction after reopen still brackets cleanly.
    at(&mut h, centre(&editor, 30));
    press(&mut h, true);
    press(&mut h, false);
    for _ in 0..3 {
        h.step();
    }
    assert_eq!(
        calls(&reopen_log),
        [Call::Begin(30), Call::Set(30, 1.0), Call::End(30)]
    );

    // 3. Also verify `Editor::open` itself materializes a fresh lazy editor headlessly
    //    (null Wayland surface short-circuits cleanly after `ensure_shared`).
    #[cfg(target_os = "linux")]
    {
        let open_builds = Arc::new(AtomicUsize::new(0));
        let builds_ref = Arc::clone(&open_builds);
        let mut lazy_open = MorfEditor::new_lazy(
            params.clone(),
            (320, 200),
            move || {
                builds_ref.fetch_add(1, Ordering::AcqRel);
                Ui::default()
            },
            |_, _| row([]),
        )
        .on_log(|_| {});
        assert!(!lazy_open.is_ui_initialized());
        let (ctx, _) = context(&params);
        lazy_open.open(
            RawWindowHandle::WaylandSurface {
                display: std::ptr::null_mut(),
                surface: std::ptr::null_mut(),
            },
            ctx,
        );
        assert!(lazy_open.is_ui_initialized());
        assert_eq!(open_builds.load(Ordering::Acquire), 1);
    }
}

#[test]
fn shared_font_deduplicates_static_face_and_rejects_invalid_bytes() {
    // Minimal valid TrueType sfnt directory header (version 0x00010000, 0 tables).
    static MINIMAL_SFNT: &[u8] = &[0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];

    assert!(crate::shared_font(b"not a valid font").is_none());
    let first = crate::shared_font(MINIMAL_SFNT).expect("minimal sfnt header parses");
    let second = crate::shared_font(MINIMAL_SFNT).expect("cached lookup succeeds");
    assert_eq!(
        first.id(),
        second.id(),
        "repeated shared_font calls must return the same Font identity"
    );
    assert_eq!(
        first.as_ref().as_ptr(),
        MINIMAL_SFNT.as_ptr(),
        "shared_font must borrow static bytes without copying"
    );
}
