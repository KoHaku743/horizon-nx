use std::cell::Cell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use horizon_switch::{KeyboardMouse, KeyboardState, Libnx, MouseState, Pointer, TouchScreen};

use super::{DeviceId, MonitorHandle, PlatformSpecificEventLoopAttributes, WindowId};
use crate::dpi::{PhysicalPosition, PhysicalSize};
use crate::error::EventLoopError;
use crate::event::{
    self, ElementState, MouseButton, MouseScrollDelta, StartCause, TouchPhase, WindowEvent,
};
use crate::event_loop::{self, ControlFlow, DeviceEvents};
use crate::keyboard::{
    Key, KeyCode, KeyLocation, ModifiersState, NamedKey, NativeKey, PhysicalKey,
};
use crate::window::{
    CustomCursor as RootCustomCursor, CustomCursorSource, Theme, WindowId as RootWindowId,
};

/// The longest the loop sleeps between looks at HID, the applet and the proxy: the Switch has no
/// event to wait on, and a thread must never spin (a busy one starves lower-priority threads).
const POLL: Duration = Duration::from_millis(4);

pub struct EventLoop<T> {
    window_target: event_loop::ActiveEventLoop,
    user_events_sender: mpsc::Sender<T>,
    user_events_receiver: mpsc::Receiver<T>,
}

impl<T: 'static> EventLoop<T> {
    pub(crate) fn new(_: &PlatformSpecificEventLoopAttributes) -> Result<Self, EventLoopError> {
        let (user_events_sender, user_events_receiver) = mpsc::channel();
        Ok(Self {
            window_target: event_loop::ActiveEventLoop {
                p: ActiveEventLoop {
                    control_flow: Cell::new(ControlFlow::default()),
                    exit: Cell::new(false),
                    redraw: Arc::new(AtomicBool::new(false)),
                    window_created: Cell::new(false),
                },
                _marker: PhantomData,
            },
            user_events_sender,
            user_events_receiver,
        })
    }

    pub fn run<F>(self, mut handler: F) -> Result<(), EventLoopError>
    where
        F: FnMut(event::Event<T>, &event_loop::ActiveEventLoop),
    {
        let target = &self.window_target;
        let id = RootWindowId(WindowId);
        let mut touch = TouchScreen::new();
        let mut keyboard_mouse = KeyboardMouse::new();
        let mut keyboard = KeyboardState::default();
        let mut mouse_buttons = 0;
        let mut mouse_cursor = None;
        let mut cause = StartCause::Init;
        let mut size = super::screen_size();
        let mut focused = false;
        let mut cursor: Option<PhysicalPosition<f64>> = None;
        let mut button_down = false;
        let mut closing = false;

        loop {
            handler(event::Event::NewEvents(cause), target);
            if cause == StartCause::Init {
                handler(event::Event::Resumed, target);
            }

            // The window was created in a callback: tell the app its size, as other backends do.
            if target.p.window_created.replace(false) {
                size = super::screen_size();
                handler(
                    event::Event::WindowEvent {
                        window_id: id,
                        event: WindowEvent::Resized(size),
                    },
                    target,
                );
            }

            // Docking or undocking changes the screen's size.
            let now_size = super::screen_size();
            if now_size != size {
                size = now_size;
                handler(
                    event::Event::WindowEvent {
                        window_id: id,
                        event: WindowEvent::Resized(size),
                    },
                    target,
                );
            }

            // The applet's messages are the game's to handle (`horizon_nx::process_applet_messages`
            // in its `about_to_wait`: a request to exit starts its closing save), so the loop only
            // reads the state they leave. A library applet over the game (the software keyboard)
            // is out of focus, not in the background: the game keeps its focus through it.
            let in_focus = !Libnx::in_background();
            if in_focus != focused {
                focused = in_focus;
                handler(
                    event::Event::WindowEvent {
                        window_id: id,
                        event: WindowEvent::Focused(focused),
                    },
                    target,
                );
            }

            for pointer_event in pointer_events(touch.poll(), size, &mut cursor, &mut button_down) {
                handler(
                    event::Event::WindowEvent {
                        window_id: id,
                        event: pointer_event,
                    },
                    target,
                );
            }

            if let Some(next) = keyboard_mouse.poll_keyboard() {
                for input in keyboard_events(keyboard, next) {
                    handler(
                        event::Event::WindowEvent {
                            window_id: id,
                            event: input,
                        },
                        target,
                    );
                }
                keyboard = next;
            }

            if let Some(mouse) = keyboard_mouse.poll_mouse() {
                let report = if mouse.connected {
                    mouse
                } else {
                    MouseState::default()
                };
                if mouse.connected {
                    let at = PhysicalPosition::new(
                        mouse.x.clamp(0, size.width.saturating_sub(1) as i32) as f64,
                        mouse.y.clamp(0, size.height.saturating_sub(1) as i32) as f64,
                    );
                    if mouse_cursor != Some(at) {
                        mouse_cursor = Some(at);
                        handler(
                            event::Event::WindowEvent {
                                window_id: id,
                                event: WindowEvent::CursorMoved {
                                    device_id: event::DeviceId(DeviceId),
                                    position: at,
                                },
                            },
                            target,
                        );
                    }
                }
                for input in mouse_events(mouse_buttons, report) {
                    handler(
                        event::Event::WindowEvent {
                            window_id: id,
                            event: input,
                        },
                        target,
                    );
                }
                mouse_buttons = report.buttons;

                if mouse.connected && (mouse.delta_x != 0 || mouse.delta_y != 0) {
                    handler(
                        event::Event::DeviceEvent {
                            device_id: event::DeviceId(DeviceId),
                            event: event::DeviceEvent::MouseMotion {
                                delta: (f64::from(mouse.delta_x), f64::from(mouse.delta_y)),
                            },
                        },
                        target,
                    );
                }
            }

            while let Ok(user) = self.user_events_receiver.try_recv() {
                handler(event::Event::UserEvent(user), target);
            }

            if target.p.redraw.swap(false, Ordering::Relaxed) {
                handler(
                    event::Event::WindowEvent {
                        window_id: id,
                        event: WindowEvent::RedrawRequested,
                    },
                    target,
                );
            }

            handler(event::Event::AboutToWait, target);

            if target.p.exiting() {
                break;
            }

            // HOME or sleep: that was the last frame. The system suspends the program inside this
            // call (or it waits there without drawing) until it is in front again.
            #[cfg(target_os = "horizon")]
            if Libnx::in_background() {
                if focused {
                    focused = false;
                    handler(
                        event::Event::WindowEvent {
                            window_id: id,
                            event: WindowEvent::Focused(false),
                        },
                        target,
                    );
                }
                handler(event::Event::Suspended, target);
                if horizon_nx::suspend_until_out_of_background().is_none() && !closing {
                    // Closed from the HOME menu while suspended.
                    closing = true;
                    handler(
                        event::Event::WindowEvent {
                            window_id: id,
                            event: WindowEvent::CloseRequested,
                        },
                        target,
                    );
                }
                handler(event::Event::Resumed, target);
                cause = StartCause::Poll;
                continue;
            }

            let start = Instant::now();
            let requested_resume = match target.p.control_flow() {
                ControlFlow::Poll => {
                    cause = StartCause::Poll;
                    // Still give other threads the core.
                    std::thread::yield_now();
                    continue;
                }
                ControlFlow::Wait => None,
                ControlFlow::WaitUntil(instant) => Some(instant),
            };
            // HID has no wake-up: sleep one short step, then look again.
            if !target.p.redraw.load(Ordering::Relaxed) {
                let left = requested_resume.map(|t| t.saturating_duration_since(start));
                std::thread::sleep(left.map_or(POLL, |d| d.min(POLL)));
            }
            cause = match requested_resume {
                Some(requested_resume) if Instant::now() >= requested_resume => {
                    StartCause::ResumeTimeReached {
                        start,
                        requested_resume,
                    }
                }
                _ => StartCause::WaitCancelled {
                    start,
                    requested_resume,
                },
            };
        }

        handler(event::Event::LoopExiting, target);
        Ok(())
    }

    pub fn window_target(&self) -> &event_loop::ActiveEventLoop {
        &self.window_target
    }

    pub fn create_proxy(&self) -> EventLoopProxy<T> {
        EventLoopProxy {
            user_events_sender: self.user_events_sender.clone(),
        }
    }
}

/// The touch screen as a mouse: the finger moves the cursor and holds the left button down, a
/// second finger scrolls, and tapping it is a right click.
fn pointer_events(
    pointer: Pointer,
    size: PhysicalSize<u32>,
    cursor: &mut Option<PhysicalPosition<f64>>,
    button_down: &mut bool,
) -> Vec<WindowEvent> {
    let device_id = event::DeviceId(DeviceId);
    let mut out = Vec::new();
    if let Some([x, y]) = pointer.at {
        let at = PhysicalPosition::new(x as f64 * size.width as f64, y as f64 * size.height as f64);
        if *cursor != Some(at) {
            *cursor = Some(at);
            out.push(WindowEvent::CursorMoved {
                device_id,
                position: at,
            });
        }
    }
    if pointer.down != *button_down {
        *button_down = pointer.down;
        out.push(WindowEvent::MouseInput {
            device_id,
            state: if pointer.down {
                ElementState::Pressed
            } else {
                ElementState::Released
            },
            button: MouseButton::Left,
        });
    }
    if pointer.right_tap {
        for state in [ElementState::Pressed, ElementState::Released] {
            out.push(WindowEvent::MouseInput {
                device_id,
                state,
                button: MouseButton::Right,
            });
        }
    }
    if pointer.scroll != 0.0 {
        out.push(WindowEvent::MouseWheel {
            device_id,
            delta: MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, pointer.scroll as f64)),
            phase: TouchPhase::Moved,
        });
    }
    out
}

fn keyboard_events(previous: KeyboardState, current: KeyboardState) -> Vec<WindowEvent> {
    let device_id = event::DeviceId(DeviceId);
    let current_modifiers = modifiers(current.modifiers);
    let mut out = Vec::new();
    if current_modifiers != modifiers(previous.modifiers) {
        out.push(WindowEvent::ModifiersChanged(current_modifiers.into()));
    }
    for usage in 0..=u8::MAX {
        let before = previous.is_pressed(usage);
        let pressed = current.is_pressed(usage);
        if before != pressed {
            if let Some(code) = key_code(usage) {
                out.push(WindowEvent::KeyboardInput {
                    device_id,
                    event: key_event(code, pressed, current_modifiers),
                    is_synthetic: false,
                });
            }
        }
    }
    out
}

fn modifiers(raw: u64) -> ModifiersState {
    let mut state = ModifiersState::empty();
    if raw & (1 << 1) != 0 {
        state |= ModifiersState::SHIFT;
    }
    if raw & (1 << 0) != 0 {
        state |= ModifiersState::CONTROL;
    }
    if raw & ((1 << 2) | (1 << 3)) != 0 {
        state |= ModifiersState::ALT;
    }
    if raw & (1 << 4) != 0 {
        state |= ModifiersState::SUPER;
    }
    state
}

fn key_code(usage: u8) -> Option<KeyCode> {
    Some(match usage {
        4 => KeyCode::KeyA,
        5 => KeyCode::KeyB,
        6 => KeyCode::KeyC,
        7 => KeyCode::KeyD,
        8 => KeyCode::KeyE,
        9 => KeyCode::KeyF,
        10 => KeyCode::KeyG,
        11 => KeyCode::KeyH,
        12 => KeyCode::KeyI,
        13 => KeyCode::KeyJ,
        14 => KeyCode::KeyK,
        15 => KeyCode::KeyL,
        16 => KeyCode::KeyM,
        17 => KeyCode::KeyN,
        18 => KeyCode::KeyO,
        19 => KeyCode::KeyP,
        20 => KeyCode::KeyQ,
        21 => KeyCode::KeyR,
        22 => KeyCode::KeyS,
        23 => KeyCode::KeyT,
        24 => KeyCode::KeyU,
        25 => KeyCode::KeyV,
        26 => KeyCode::KeyW,
        27 => KeyCode::KeyX,
        28 => KeyCode::KeyY,
        29 => KeyCode::KeyZ,
        30 => KeyCode::Digit1,
        31 => KeyCode::Digit2,
        32 => KeyCode::Digit3,
        33 => KeyCode::Digit4,
        34 => KeyCode::Digit5,
        35 => KeyCode::Digit6,
        36 => KeyCode::Digit7,
        37 => KeyCode::Digit8,
        38 => KeyCode::Digit9,
        39 => KeyCode::Digit0,
        40 => KeyCode::Enter,
        41 => KeyCode::Escape,
        42 => KeyCode::Backspace,
        43 => KeyCode::Tab,
        44 => KeyCode::Space,
        45 => KeyCode::Minus,
        46 => KeyCode::Equal,
        47 => KeyCode::BracketLeft,
        48 => KeyCode::BracketRight,
        49 => KeyCode::IntlBackslash,
        51 => KeyCode::Semicolon,
        52 => KeyCode::Quote,
        53 => KeyCode::Backquote,
        54 => KeyCode::Comma,
        55 => KeyCode::Period,
        56 => KeyCode::Slash,
        57 => KeyCode::CapsLock,
        58 => KeyCode::F1,
        59 => KeyCode::F2,
        60 => KeyCode::F3,
        61 => KeyCode::F4,
        62 => KeyCode::F5,
        63 => KeyCode::F6,
        64 => KeyCode::F7,
        65 => KeyCode::F8,
        66 => KeyCode::F9,
        67 => KeyCode::F10,
        68 => KeyCode::F11,
        69 => KeyCode::F12,
        70 => KeyCode::PrintScreen,
        71 => KeyCode::ScrollLock,
        72 => KeyCode::Pause,
        73 => KeyCode::Insert,
        74 => KeyCode::Home,
        75 => KeyCode::PageUp,
        76 => KeyCode::Delete,
        77 => KeyCode::End,
        78 => KeyCode::PageDown,
        79 => KeyCode::ArrowRight,
        80 => KeyCode::ArrowLeft,
        81 => KeyCode::ArrowDown,
        82 => KeyCode::ArrowUp,
        83 => KeyCode::NumLock,
        84 => KeyCode::NumpadDivide,
        85 => KeyCode::NumpadMultiply,
        86 => KeyCode::NumpadSubtract,
        87 => KeyCode::NumpadAdd,
        88 => KeyCode::NumpadEnter,
        89 => KeyCode::Numpad1,
        90 => KeyCode::Numpad2,
        91 => KeyCode::Numpad3,
        92 => KeyCode::Numpad4,
        93 => KeyCode::Numpad5,
        94 => KeyCode::Numpad6,
        95 => KeyCode::Numpad7,
        96 => KeyCode::Numpad8,
        97 => KeyCode::Numpad9,
        98 => KeyCode::Numpad0,
        99 => KeyCode::NumpadDecimal,
        100 => KeyCode::IntlBackslash,
        101 => KeyCode::ContextMenu,
        103 => KeyCode::NumpadEqual,
        104 => KeyCode::F13,
        105 => KeyCode::F14,
        106 => KeyCode::F15,
        107 => KeyCode::F16,
        108 => KeyCode::F17,
        109 => KeyCode::F18,
        110 => KeyCode::F19,
        111 => KeyCode::F20,
        112 => KeyCode::F21,
        113 => KeyCode::F22,
        114 => KeyCode::F23,
        115 => KeyCode::F24,
        135 => KeyCode::IntlRo,
        136 => KeyCode::KanaMode,
        137 => KeyCode::IntlYen,
        138 => KeyCode::Convert,
        139 => KeyCode::NonConvert,
        144 => KeyCode::Lang1,
        145 => KeyCode::Lang2,
        146 => KeyCode::Lang3,
        147 => KeyCode::Lang4,
        148 => KeyCode::Lang5,
        224 => KeyCode::ControlLeft,
        225 => KeyCode::ShiftLeft,
        226 => KeyCode::AltLeft,
        227 => KeyCode::SuperLeft,
        228 => KeyCode::ControlRight,
        229 => KeyCode::ShiftRight,
        230 => KeyCode::AltRight,
        231 => KeyCode::SuperRight,
        _ => return None,
    })
}

fn key_event(code: KeyCode, pressed: bool, modifiers: ModifiersState) -> event::KeyEvent {
    let unmodified = logical_key(code, false);
    let logical = logical_key(code, modifiers.shift_key());
    let text = logical
        .to_text()
        .filter(|_| !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key())
        .map(crate::keyboard::SmolStr::new);
    event::KeyEvent {
        physical_key: PhysicalKey::Code(code),
        logical_key: logical,
        text: text.clone(),
        location: if matches!(
            code,
            KeyCode::Numpad0
                | KeyCode::Numpad1
                | KeyCode::Numpad2
                | KeyCode::Numpad3
                | KeyCode::Numpad4
                | KeyCode::Numpad5
                | KeyCode::Numpad6
                | KeyCode::Numpad7
                | KeyCode::Numpad8
                | KeyCode::Numpad9
                | KeyCode::NumpadAdd
                | KeyCode::NumpadComma
                | KeyCode::NumpadDecimal
                | KeyCode::NumpadDivide
                | KeyCode::NumpadEnter
                | KeyCode::NumpadEqual
                | KeyCode::NumpadMultiply
                | KeyCode::NumpadSubtract
        ) {
            KeyLocation::Numpad
        } else {
            KeyLocation::Standard
        },
        state: if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        },
        repeat: false,
        platform_specific: super::KeyEventExtra {
            key_without_modifiers: unmodified,
            text_with_all_modifiers: text,
        },
    }
}

fn logical_key(code: KeyCode, shift: bool) -> Key {
    use KeyCode::*;
    let character = match code {
        KeyA => Some(('a', 'A')),
        KeyB => Some(('b', 'B')),
        KeyC => Some(('c', 'C')),
        KeyD => Some(('d', 'D')),
        KeyE => Some(('e', 'E')),
        KeyF => Some(('f', 'F')),
        KeyG => Some(('g', 'G')),
        KeyH => Some(('h', 'H')),
        KeyI => Some(('i', 'I')),
        KeyJ => Some(('j', 'J')),
        KeyK => Some(('k', 'K')),
        KeyL => Some(('l', 'L')),
        KeyM => Some(('m', 'M')),
        KeyN => Some(('n', 'N')),
        KeyO => Some(('o', 'O')),
        KeyP => Some(('p', 'P')),
        KeyQ => Some(('q', 'Q')),
        KeyR => Some(('r', 'R')),
        KeyS => Some(('s', 'S')),
        KeyT => Some(('t', 'T')),
        KeyU => Some(('u', 'U')),
        KeyV => Some(('v', 'V')),
        KeyW => Some(('w', 'W')),
        KeyX => Some(('x', 'X')),
        KeyY => Some(('y', 'Y')),
        KeyZ => Some(('z', 'Z')),
        Digit0 => Some(('0', ')')),
        Digit1 => Some(('1', '!')),
        Digit2 => Some(('2', '@')),
        Digit3 => Some(('3', '#')),
        Digit4 => Some(('4', '$')),
        Digit5 => Some(('5', '%')),
        Digit6 => Some(('6', '^')),
        Digit7 => Some(('7', '&')),
        Digit8 => Some(('8', '*')),
        Digit9 => Some(('9', '(')),
        Backquote => Some(('`', '~')),
        Minus => Some(('-', '_')),
        Equal => Some(('=', '+')),
        BracketLeft => Some(('[', '{')),
        BracketRight => Some((']', '}')),
        Backslash | IntlBackslash => Some(('\\', '|')),
        Semicolon => Some((';', ':')),
        Quote => Some(('\'', '"')),
        Comma => Some((',', '<')),
        Period => Some(('.', '>')),
        Slash => Some(('/', '?')),
        Space => Some((' ', ' ')),
        Numpad0 => Some(('0', '0')),
        Numpad1 => Some(('1', '1')),
        Numpad2 => Some(('2', '2')),
        Numpad3 => Some(('3', '3')),
        Numpad4 => Some(('4', '4')),
        Numpad5 => Some(('5', '5')),
        Numpad6 => Some(('6', '6')),
        Numpad7 => Some(('7', '7')),
        Numpad8 => Some(('8', '8')),
        Numpad9 => Some(('9', '9')),
        NumpadDecimal => Some(('.', '.')),
        _ => None,
    };
    if let Some((plain, shifted)) = character {
        return Key::Character(crate::keyboard::SmolStr::new(if shift {
            shifted.to_string()
        } else {
            plain.to_string()
        }));
    }
    let named = match code {
        AltLeft | AltRight => NamedKey::Alt,
        Backspace => NamedKey::Backspace,
        CapsLock => NamedKey::CapsLock,
        ContextMenu => NamedKey::ContextMenu,
        ControlLeft | ControlRight => NamedKey::Control,
        Enter | NumpadEnter => NamedKey::Enter,
        Escape => NamedKey::Escape,
        F1 => NamedKey::F1,
        F2 => NamedKey::F2,
        F3 => NamedKey::F3,
        F4 => NamedKey::F4,
        F5 => NamedKey::F5,
        F6 => NamedKey::F6,
        F7 => NamedKey::F7,
        F8 => NamedKey::F8,
        F9 => NamedKey::F9,
        F10 => NamedKey::F10,
        F11 => NamedKey::F11,
        F12 => NamedKey::F12,
        F13 => NamedKey::F13,
        F14 => NamedKey::F14,
        F15 => NamedKey::F15,
        F16 => NamedKey::F16,
        F17 => NamedKey::F17,
        F18 => NamedKey::F18,
        F19 => NamedKey::F19,
        F20 => NamedKey::F20,
        F21 => NamedKey::F21,
        F22 => NamedKey::F22,
        F23 => NamedKey::F23,
        F24 => NamedKey::F24,
        PrintScreen => NamedKey::PrintScreen,
        ScrollLock => NamedKey::ScrollLock,
        Pause => NamedKey::Pause,
        NumLock => NamedKey::NumLock,
        Home => NamedKey::Home,
        End => NamedKey::End,
        Insert => NamedKey::Insert,
        Delete => NamedKey::Delete,
        PageDown => NamedKey::PageDown,
        PageUp => NamedKey::PageUp,
        ArrowDown => NamedKey::ArrowDown,
        ArrowLeft => NamedKey::ArrowLeft,
        ArrowRight => NamedKey::ArrowRight,
        ArrowUp => NamedKey::ArrowUp,
        ShiftLeft | ShiftRight => NamedKey::Shift,
        SuperLeft | SuperRight => NamedKey::Super,
        Tab => NamedKey::Tab,
        _ => return Key::Unidentified(NativeKey::Unidentified),
    };
    Key::Named(named)
}

fn mouse_events(previous_buttons: u32, mouse: MouseState) -> Vec<WindowEvent> {
    const LEFT: u32 = 1 << 0;
    const RIGHT: u32 = 1 << 1;
    const MIDDLE: u32 = 1 << 2;
    const FORWARD: u32 = 1 << 3;
    const BACK: u32 = 1 << 4;
    let device_id = event::DeviceId(DeviceId);
    let mut out = Vec::new();
    for (mask, button) in [
        (LEFT, MouseButton::Left),
        (RIGHT, MouseButton::Right),
        (MIDDLE, MouseButton::Middle),
        (BACK, MouseButton::Back),
        (FORWARD, MouseButton::Forward),
    ] {
        if (previous_buttons ^ mouse.buttons) & mask != 0 {
            out.push(WindowEvent::MouseInput {
                device_id,
                state: if mouse.buttons & mask != 0 {
                    ElementState::Pressed
                } else {
                    ElementState::Released
                },
                button,
            });
        }
    }
    if mouse.wheel_delta_x != 0 || mouse.wheel_delta_y != 0 {
        out.push(WindowEvent::MouseWheel {
            device_id,
            delta: MouseScrollDelta::LineDelta(
                mouse.wheel_delta_x as f32,
                mouse.wheel_delta_y as f32,
            ),
            phase: TouchPhase::Moved,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_usages_generate_key_and_modifier_edges() {
        let mut keys = [0; 4];
        keys[0] |= 1 << 26; // USB HID W
        let current = KeyboardState {
            modifiers: 1 << 1,
            keys,
        };
        let events = keyboard_events(KeyboardState::default(), current);
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], WindowEvent::ModifiersChanged(_)));
        let WindowEvent::KeyboardInput { event, .. } = &events[1] else {
            panic!("expected keyboard input");
        };
        assert_eq!(event.physical_key, PhysicalKey::Code(KeyCode::KeyW));
        assert_eq!(event.logical_key, Key::Character("W".into()));
        assert_eq!(event.text.as_deref(), Some("W"));

        let released = keyboard_events(current, KeyboardState::default());
        let WindowEvent::KeyboardInput { event, .. } = &released[1] else {
            panic!("expected keyboard release");
        };
        assert_eq!(event.state, ElementState::Released);
    }

    #[test]
    fn mouse_reports_emit_buttons_and_scroll() {
        let events = mouse_events(
            0,
            MouseState {
                buttons: (1 << 0) | (1 << 4),
                wheel_delta_y: -1,
                ..MouseState::default()
            },
        );
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events[0],
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Pressed,
                ..
            }
        ));
        assert!(matches!(
            events[1],
            WindowEvent::MouseInput {
                button: MouseButton::Back,
                state: ElementState::Pressed,
                ..
            }
        ));
        assert!(matches!(
            events[2],
            WindowEvent::MouseWheel {
                delta: MouseScrollDelta::LineDelta(0.0, -1.0),
                ..
            }
        ));
    }
}

pub struct EventLoopProxy<T: 'static> {
    user_events_sender: mpsc::Sender<T>,
}

impl<T> EventLoopProxy<T> {
    pub fn send_event(&self, event: T) -> Result<(), event_loop::EventLoopClosed<T>> {
        self.user_events_sender
            .send(event)
            .map_err(|mpsc::SendError(x)| event_loop::EventLoopClosed(x))
    }
}

impl<T> Clone for EventLoopProxy<T> {
    fn clone(&self) -> Self {
        Self {
            user_events_sender: self.user_events_sender.clone(),
        }
    }
}

impl<T> Unpin for EventLoopProxy<T> {}

pub struct ActiveEventLoop {
    control_flow: Cell<ControlFlow>,
    exit: Cell<bool>,
    pub(super) redraw: Arc<AtomicBool>,
    pub(super) window_created: Cell<bool>,
}

impl ActiveEventLoop {
    pub fn create_custom_cursor(&self, source: CustomCursorSource) -> RootCustomCursor {
        let _ = source.inner;
        RootCustomCursor {
            inner: super::PlatformCustomCursor,
        }
    }

    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        Some(MonitorHandle)
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        VecDeque::from([MonitorHandle])
    }

    #[inline]
    pub fn listen_device_events(&self, _allowed: DeviceEvents) {}

    #[inline]
    pub fn system_theme(&self) -> Option<Theme> {
        None
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::RawDisplayHandle::Horizon(
            rwh_06::HorizonDisplayHandle::new(),
        ))
    }

    pub fn set_control_flow(&self, control_flow: ControlFlow) {
        self.control_flow.set(control_flow)
    }

    pub fn control_flow(&self) -> ControlFlow {
        self.control_flow.get()
    }

    pub(crate) fn exit(&self) {
        self.exit.set(true);
    }

    pub(crate) fn exiting(&self) -> bool {
        self.exit.get()
    }

    pub(crate) fn owned_display_handle(&self) -> OwnedDisplayHandle {
        OwnedDisplayHandle
    }
}

#[derive(Clone)]
pub(crate) struct OwnedDisplayHandle;

impl OwnedDisplayHandle {
    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::HorizonDisplayHandle::new().into())
    }
}
