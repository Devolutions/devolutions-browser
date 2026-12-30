use std::collections::BTreeMap;

use ironrdp_keyboard_layout::{KeyDown, KeyLocation, Keyboard, Layout, LockKeys, Scancode};
use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_server::{
    KeyboardEvent, MouseButton, MouseEvent, PenContact, PenContactFlags, PenEventPdu, PenFlags, TouchContact,
    TouchContactFlags, TouchEventPdu,
};

use crate::model::{Action, Key, KeyResult, Model, Modifiers};
use crate::native::{Engine, InputModifiers, KeyInput, MouseButtonKind, PointerKind, TouchInput, TouchPhase};
use crate::platform::Platform;

const MAX_CONCURRENT_TOUCHES: usize = 16;
const MAX_CONCURRENT_PENS: usize = 5;
const PEN_ID_OFFSET: i32 = 256;
const VK_MENU: u8 = 0x12;

/// The client's keyboard, US English until the client names its layout.
struct ClientKeyboard(Keyboard);

impl Default for ClientKeyboard {
    fn default() -> Self {
        Self(Keyboard::new(Layout::find(US_ENGLISH, IBM_ENHANCED, 0)))
    }
}

const US_ENGLISH: u32 = 0x0409;
const IBM_ENHANCED: u32 = 4;

#[derive(Default)]
pub struct Input {
    pub modifiers: Modifiers,
    /// Right Alt is held as AltGr, which Windows reports as Control and Alt as well.
    alt_graph: bool,
    keyboard: ClientKeyboard,
    position: Option<(i32, i32)>,
    keys: BTreeMap<u16, (i32, KeyInput)>,
    buttons: BTreeMap<u8, i32>,
    touches: BTreeMap<u8, (i32, TouchInput)>,
    pens: BTreeMap<u8, (i32, TouchInput)>,
    /// The content area's top row, where desktop coordinates become view coordinates; taken from the model with each
    /// pointer event, as the chrome's height follows its scale.
    content_top: i32,
}

impl Input {
    pub fn position(&self) -> Option<(i32, i32)> {
        self.position
    }

    pub fn clear_position(&mut self) {
        self.position = None;
    }

    fn input_modifiers(&self) -> InputModifiers {
        let locks = self.keyboard.0.locks();
        InputModifiers {
            shift: self.modifiers.shift,
            ctrl: self.modifiers.ctrl,
            alt: self.modifiers.alt,
            meta: self.modifiers.meta,
            alt_graph: self.alt_graph,
            caps_lock: locks.caps_lock,
            num_lock: locks.num_lock,
            left_button: self.buttons.contains_key(&0),
            middle_button: self.buttons.contains_key(&1),
            right_button: self.buttons.contains_key(&2),
        }
    }

    /// Uses the keyboard layout the client named, as `TS_UD_CS_CORE` carries it.
    pub fn set_keyboard_layout(&mut self, id: u32, keyboard_type: u32, keyboard_subtype: u32) {
        let layout = Layout::find(id, keyboard_type, keyboard_subtype);
        tracing::info!(
            requested = format_args!("{id:08X}"),
            keyboard_type,
            keyboard_subtype,
            layout = format_args!("{:08X}", layout.id()),
            name = layout.name(),
            file = layout.file(),
            "Keyboard layout"
        );
        let locks = self.keyboard.0.locks();
        self.keyboard.0 = Keyboard::new(layout);
        self.keyboard.0.synchronize(locks);
        self.update_modifiers();
    }

    /// Forgets the keys the client holds, as when it disconnects.
    pub fn forget_keys(&mut self) {
        self.keyboard.0.release_all();
        self.update_modifiers();
    }

    fn update_modifiers(&mut self) {
        let modifiers = self.keyboard.0.modifiers();
        self.modifiers = Modifiers {
            ctrl: modifiers.control,
            shift: modifiers.shift,
            alt: modifiers.alt,
            meta: modifiers.meta,
        };
        self.alt_graph = modifiers.alt_graph;
    }

    /// The modifiers browser shortcuts see: AltGr, or Control with Alt, types characters instead.
    fn shortcut_modifiers(&self) -> Modifiers {
        Modifiers {
            ctrl: self.modifiers.ctrl && !self.modifiers.alt && !self.alt_graph,
            ..self.modifiers
        }
    }

    /// Whether the keys pressed now type their text: not with Control or Alt alone, nor Command.
    fn typing(&self) -> bool {
        !self.modifiers.meta && (self.alt_graph || self.modifiers.ctrl == self.modifiers.alt)
    }

    fn system_key(&self) -> bool {
        Platform::current().is_alt_system_key(self.modifiers.alt && !self.modifiers.ctrl && !self.alt_graph)
    }

    /// Lifts the keys web content holds.
    fn release_keys(&mut self, engine: &Engine) {
        for (_, (id, key)) in std::mem::take(&mut self.keys) {
            engine.send_key_up(id, &key, false, InputModifiers::default());
        }
    }

    pub fn release_content(&mut self, engine: &Engine) {
        self.release_keys(engine);
        let (x, y) = self.content_coords();
        let mods = self.input_modifiers();
        for (button, id) in std::mem::take(&mut self.buttons) {
            engine.send_mouse_click(id, x, y, mouse_button_kind(button), false, mods);
        }
        self.cancel_touches(engine);
    }

    pub fn cancel_touches(&mut self, engine: &Engine) {
        for (_, (id, mut event)) in std::mem::take(&mut self.touches)
            .into_iter()
            .chain(std::mem::take(&mut self.pens))
        {
            event.phase = TouchPhase::Cancelled;
            event.modifiers = InputModifiers::default();
            engine.send_touch(id, &event);
        }
    }

    pub fn keyboard(&mut self, model: &mut Model, engine: &Engine, event: KeyboardEvent) -> Option<Action> {
        match event {
            KeyboardEvent::UnicodePressed(unit) => {
                if !model.text_utf16(unit) {
                    engine.send_unicode_char(model.active_id(), unit, self.input_modifiers());
                }
                None
            }
            KeyboardEvent::UnicodeReleased(_) => None,
            KeyboardEvent::Synchronize(flags) => {
                self.release_keys(engine);
                self.keyboard.0.synchronize(LockKeys {
                    caps_lock: flags.contains(SynchronizeFlags::CAPS_LOCK),
                    num_lock: flags.contains(SynchronizeFlags::NUM_LOCK),
                    scroll_lock: flags.contains(SynchronizeFlags::SCROLL_LOCK),
                    kana_lock: flags.contains(SynchronizeFlags::KANA_LOCK),
                });
                self.update_modifiers();
                None
            }
            KeyboardEvent::Pressed {
                code,
                extended,
                extended1,
            } => self.key_down(
                model,
                engine,
                Scancode {
                    code,
                    extended,
                    extended1,
                },
            ),
            KeyboardEvent::Released {
                code,
                extended,
                extended1,
            } => {
                self.key_up(
                    engine,
                    Scancode {
                        code,
                        extended,
                        extended1,
                    },
                );
                None
            }
        }
    }

    fn key_up(&mut self, engine: &Engine, scancode: Scancode) {
        let up = self.keyboard.0.release(scancode);
        self.update_modifiers();
        let Some((tab, key)) = self.keys.remove(&scancode.prefixed()) else {
            return;
        };
        let altgr = self.keyboard.0.layout().has_altgr();
        let alt = up.is_some_and(|up| up.virtual_key == VK_MENU && !(altgr && up.location == KeyLocation::Right));
        let sys = self.system_key() || Platform::current().is_alt_system_key(alt);
        engine.send_key_up(tab, &key, sys, self.input_modifiers());
    }

    fn key_down(&mut self, model: &mut Model, engine: &Engine, scancode: Scancode) -> Option<Action> {
        let Some(down) = self.keyboard.0.press(scancode) else {
            tracing::warn!(
                code = scancode.code,
                extended = scancode.extended,
                "Unsupported keyboard scancode"
            );
            return None;
        };
        self.update_modifiers();
        if let Some(key) = model_key(&down) {
            match model.key(key, self.shortcut_modifiers()) {
                KeyResult::Action(action) => {
                    self.release_content(engine);
                    return Some(action);
                }
                KeyResult::Consumed => {
                    self.release_content(engine);
                    engine.set_focus(model.active_id(), !model.address_focused());
                    return None;
                }
                KeyResult::Unhandled => {}
            }
        }
        if model.takes_text() {
            if self.typing() {
                for &unit in down.text.as_slice().iter().filter(|&&unit| unit >= 0x20) {
                    model.text_utf16(unit);
                }
            }
            return None;
        }
        let tab = model.active_id();
        let key_input = KeyInput {
            scancode,
            down,
            altgr: self.keyboard.0.layout().has_altgr(),
            modifiers: self.input_modifiers(),
            system_key: self.system_key(),
            typing: self.typing(),
        };
        engine.send_key_down(tab, &key_input);
        self.keys.insert(scancode.prefixed(), (tab, key_input));
        None
    }

    fn coords(&self) -> (i32, i32) {
        self.position.unwrap_or((0, self.content_top))
    }

    fn content_coords(&self) -> (i32, i32) {
        let (x, y) = self.coords();
        (x, y - self.content_top)
    }

    pub fn mouse(&mut self, model: &mut Model, engine: &Engine, event: MouseEvent) -> Option<Action> {
        self.content_top = content_top(model);
        match event {
            MouseEvent::Move { x, y } => self.position = Some((i32::from(x), i32::from(y))),
            MouseEvent::RelMove { x, y } => {
                let (cx, cy) = self.coords();
                self.position = Some((cx.saturating_add(x), cy.saturating_add(y)));
            }
            MouseEvent::Button { x, y, button, pressed } => {
                self.position = Some((i32::from(x), i32::from(y)));
                return self.button(model, engine, button, pressed);
            }
            MouseEvent::ButtonRel { x, y, button, pressed } => {
                let (cx, cy) = self.coords();
                self.position = Some((cx.saturating_add(x), cy.saturating_add(y)));
                return self.button(model, engine, button, pressed);
            }
            MouseEvent::VerticalScroll { value } => {
                self.wheel(model, engine, 0, i32::from(value));
                return None;
            }
            MouseEvent::HorizontalScroll { value } => {
                self.wheel(model, engine, i32::from(value), 0);
                return None;
            }
            MouseEvent::Scroll { x, y } => {
                self.wheel(model, engine, x, y);
                return None;
            }
            _ => {
                tracing::warn!("Unsupported mouse event");
                return None;
            }
        }
        let (px, py) = self.coords();
        model.pointer_move(px, py);
        if model.context_menu_rect().is_some_and(|rect| {
            u32::try_from(px).is_ok_and(|x| {
                u32::try_from(py).is_ok_and(|y| x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom())
            })
        }) {
            return None;
        }
        let leave = model.content_point(px, py).is_none();
        let (cx, cy) = self.content_coords();
        engine.send_mouse_move(model.active_id(), cx, cy, leave, self.input_modifiers());
        None
    }

    fn wheel(&self, model: &mut Model, engine: &Engine, x: i32, y: i32) {
        let (px, py) = self.coords();
        if model.has_context_menu() {
            return;
        }
        if y != 0 && model.file_wheel(px, py, y) {
            return;
        }
        if model.content_point(px, py).is_some() {
            let (cx, cy) = self.content_coords();
            engine.send_mouse_wheel(model.active_id(), cx, cy, x, y, self.input_modifiers());
        }
    }

    fn button(&mut self, model: &mut Model, engine: &Engine, button: MouseButton, pressed: bool) -> Option<Action> {
        let (px, py) = self.coords();
        if matches!(button, MouseButton::Left) {
            if pressed {
                let action = model.pointer_button(px, py, true);
                if model.chrome_pressed() || matches!(action, Some(Action::ContextMenuDismiss { .. })) {
                    self.release_content(engine);
                    engine.set_focus(model.active_id(), !model.address_focused());
                    return action;
                }
            } else if model.chrome_pressed() {
                return model.pointer_button(px, py, false);
            }
        } else if pressed && model.has_context_menu() {
            if let Some(id) = model.close_context_menu() {
                engine.finish_context_menu(id, None);
            }
            if !matches!(button, MouseButton::Right) {
                return None;
            }
        }
        let index = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            MouseButton::X1 if pressed => return Some(Action::Back { id: model.active_id() }),
            MouseButton::X2 if pressed => return Some(Action::Forward { id: model.active_id() }),
            _ => return None,
        };
        let tab = if pressed {
            model.content_point(px, py)?;
            let tab = model.active_id();
            self.buttons.insert(index, tab);
            tab
        } else {
            self.buttons.remove(&index)?
        };
        let (cx, cy) = self.content_coords();
        engine.set_focus(tab, true);
        engine.send_mouse_click(tab, cx, cy, mouse_button_kind(index), pressed, self.input_modifiers());
        None
    }

    pub fn touch(&mut self, model: &mut Model, engine: &Engine, pdu: TouchEventPdu) -> Option<Action> {
        let mut pending_action = None;
        for frame in pdu.frames {
            for contact in frame.contacts {
                let mut emitted = Vec::new();
                if let Some(action) = self.apply_touch_contact(model, &contact, &mut emitted) {
                    self.release_content(engine);
                    engine.set_focus(model.active_id(), !model.address_focused());
                    pending_action = Some(action);
                    break;
                }
                for (tab, focus, event) in emitted {
                    if focus {
                        engine.set_focus(tab, true);
                    }
                    engine.send_touch(tab, &event);
                }
            }
            if pending_action.is_some() {
                break;
            }
        }
        pending_action
    }

    fn apply_touch_contact(
        &mut self,
        model: &mut Model,
        contact: &TouchContact,
        emitted: &mut Vec<(i32, bool, TouchInput)>,
    ) -> Option<Action> {
        let flags = contact.contact_flags;
        let modifiers = self.input_modifiers();
        self.content_top = content_top(model);
        if flags.contains(TouchContactFlags::CANCELED) {
            if let Some((tab, mut prev)) = self.touches.remove(&contact.contact_id) {
                prev.phase = TouchPhase::Cancelled;
                prev.modifiers = modifiers;
                emitted.push((tab, false, prev));
            }
            return None;
        }
        if flags.contains(TouchContactFlags::UP) {
            if let Some((tab, _)) = self.touches.remove(&contact.contact_id) {
                emitted.push((
                    tab,
                    false,
                    build_touch_event(contact, TouchPhase::Released, modifiers, self.content_top),
                ));
            }
            return None;
        }
        if flags.contains(TouchContactFlags::DOWN) && flags.contains(TouchContactFlags::INCONTACT) {
            if self.touches.is_empty() && model.content_point(contact.x, contact.y).is_none() {
                return tap(model, contact.x, contact.y);
            }
            model.content_point(contact.x, contact.y)?;
            if let Some((old_tab, mut prev)) = self.touches.remove(&contact.contact_id) {
                prev.phase = TouchPhase::Cancelled;
                prev.modifiers = modifiers;
                emitted.push((old_tab, false, prev));
            }
            if self.touches.len() >= MAX_CONCURRENT_TOUCHES {
                return None;
            }
            let tab = model.active_id();
            let event = build_touch_event(contact, TouchPhase::Pressed, modifiers, self.content_top);
            self.touches.insert(contact.contact_id, (tab, event));
            emitted.push((tab, true, event));
            return None;
        }
        if flags.contains(TouchContactFlags::UPDATE)
            && flags.contains(TouchContactFlags::INCONTACT)
            && let Some((tab, prev)) = self.touches.get_mut(&contact.contact_id)
        {
            let event = build_touch_event(contact, TouchPhase::Moved, modifiers, self.content_top);
            *prev = event;
            emitted.push((*tab, false, event));
        }
        None
    }

    pub fn pen(&mut self, model: &mut Model, engine: &Engine, pdu: PenEventPdu) -> Option<Action> {
        let mut pending_action = None;
        for frame in pdu.frames {
            for contact in frame.contacts {
                let mut emitted = Vec::new();
                if let Some(action) = self.apply_pen_contact(model, &contact, &mut emitted) {
                    self.release_content(engine);
                    engine.set_focus(model.active_id(), !model.address_focused());
                    pending_action = Some(action);
                    break;
                }
                for (tab, focus, event) in emitted {
                    if focus {
                        engine.set_focus(tab, true);
                    }
                    engine.send_touch(tab, &event);
                }
            }
            if pending_action.is_some() {
                break;
            }
        }
        pending_action
    }

    fn apply_pen_contact(
        &mut self,
        model: &mut Model,
        contact: &PenContact,
        emitted: &mut Vec<(i32, bool, TouchInput)>,
    ) -> Option<Action> {
        let flags = contact.contact_flags;
        let modifiers = self.input_modifiers();
        self.content_top = content_top(model);
        if flags.contains(PenContactFlags::CANCELED) {
            if let Some((tab, mut prev)) = self.pens.remove(&contact.device_id) {
                prev.phase = TouchPhase::Cancelled;
                prev.modifiers = modifiers;
                emitted.push((tab, false, prev));
            }
            return None;
        }
        if flags.contains(PenContactFlags::UP) {
            if let Some((tab, prev)) = self.pens.remove(&contact.device_id) {
                emitted.push((
                    tab,
                    false,
                    build_pen_event(
                        contact,
                        TouchPhase::Released,
                        modifiers,
                        Some(prev.pointer),
                        self.content_top,
                    ),
                ));
            }
            return None;
        }
        if flags.contains(PenContactFlags::DOWN) && flags.contains(PenContactFlags::INCONTACT) {
            if self.touches.is_empty() && self.pens.is_empty() && model.content_point(contact.x, contact.y).is_none() {
                return tap(model, contact.x, contact.y);
            }
            model.content_point(contact.x, contact.y)?;
            if let Some((old_tab, mut prev)) = self.pens.remove(&contact.device_id) {
                prev.phase = TouchPhase::Cancelled;
                prev.modifiers = modifiers;
                emitted.push((old_tab, false, prev));
            }
            if self.pens.len() + self.touches.len() >= MAX_CONCURRENT_TOUCHES || self.pens.len() >= MAX_CONCURRENT_PENS
            {
                return None;
            }
            let tab = model.active_id();
            let event = build_pen_event(contact, TouchPhase::Pressed, modifiers, None, self.content_top);
            self.pens.insert(contact.device_id, (tab, event));
            emitted.push((tab, true, event));
            return None;
        }
        if flags.contains(PenContactFlags::UPDATE)
            && flags.contains(PenContactFlags::INCONTACT)
            && let Some((tab, prev)) = self.pens.get_mut(&contact.device_id)
        {
            let event = build_pen_event(
                contact,
                TouchPhase::Moved,
                modifiers,
                Some(prev.pointer),
                self.content_top,
            );
            *prev = event;
            emitted.push((*tab, false, event));
        }
        None
    }
}

#[expect(
    clippy::as_conversions,
    reason = "touch coordinates, radii, angles, and normalized pressure use f32"
)]
fn build_touch_event(
    contact: &TouchContact,
    phase: TouchPhase,
    modifiers: InputModifiers,
    chrome_y: i32,
) -> TouchInput {
    let (radius_x, radius_y) = match (
        contact.fields.contact_rect_left,
        contact.fields.contact_rect_top,
        contact.fields.contact_rect_right,
        contact.fields.contact_rect_bottom,
    ) {
        (Some(left), Some(top), Some(right), Some(bottom)) => (
            ((i32::from(right) - i32::from(left)).max(0) as f32) * 0.5,
            ((i32::from(bottom) - i32::from(top)).max(0) as f32) * 0.5,
        ),
        _ => (0.0, 0.0),
    };
    let rotation_angle = contact
        .fields
        .orientation
        .map_or(0.0, |degrees| ((degrees % 360) as f32).to_radians());
    let pressure = contact
        .fields
        .pressure
        .map_or(0.0, |value| (value.min(1024) as f32) / 1024.0);
    TouchInput {
        id: i32::from(contact.contact_id),
        x: contact.x as f32,
        y: contact.y.saturating_sub(chrome_y) as f32,
        radius_x,
        radius_y,
        rotation_angle,
        pressure,
        phase,
        pointer: PointerKind::Touch,
        modifiers,
    }
}

#[expect(
    clippy::as_conversions,
    reason = "pen coordinates, angles, and normalized pressure use f32"
)]
fn build_pen_event(
    contact: &PenContact,
    phase: TouchPhase,
    modifiers: InputModifiers,
    fallback_pointer: Option<PointerKind>,
    chrome_y: i32,
) -> TouchInput {
    let pointer = fallback_pointer.unwrap_or_else(|| match contact.fields.pen_flags {
        Some(flags) if flags.intersects(PenFlags::INVERTED | PenFlags::ERASER_PRESSED) => PointerKind::Eraser,
        _ => PointerKind::Pen,
    });
    let rotation_angle = contact
        .fields
        .rotation
        .map_or(0.0, |degrees| (f32::from(degrees % 360)).to_radians());
    let pressure = contact
        .fields
        .pressure
        .map_or(0.0, |value| (value.min(1024) as f32) / 1024.0);
    TouchInput {
        id: PEN_ID_OFFSET + i32::from(contact.device_id),
        x: contact.x as f32,
        y: contact.y.saturating_sub(chrome_y) as f32,
        radius_x: 0.0,
        radius_y: 0.0,
        rotation_angle,
        pressure,
        phase,
        pointer,
        modifiers,
    }
}

fn content_top(model: &Model) -> i32 {
    i32::try_from(model.chrome_height()).unwrap_or(i32::MAX)
}

/// A tap on the chrome: a click that leaves no hover behind, as no pointer stays over it.
fn tap(model: &mut Model, x: i32, y: i32) -> Option<Action> {
    let action = model.click(x, y);
    model.pointer_leave();
    action
}

fn mouse_button_kind(index: u8) -> MouseButtonKind {
    match index {
        0 => MouseButtonKind::Left,
        1 => MouseButtonKind::Middle,
        _ => MouseButtonKind::Right,
    }
}

/// The key the browser's own shortcuts and address editing see, by virtual key so that shortcuts follow the letters
/// printed on the client's keys, as Windows accelerators do.
fn model_key(down: &KeyDown) -> Option<Key> {
    Some(match down.virtual_key {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0D => Key::Enter,
        0x1B => Key::Escape,
        0x20 => Key::Character(' '),
        0x21 => Key::PageUp,
        0x22 => Key::PageDown,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::Left,
        0x26 => Key::Up,
        0x27 => Key::Right,
        0x28 => Key::Down,
        0x2E => Key::Delete,
        0x74 => Key::F5,
        vk @ (b'0'..=b'9' | b'A'..=b'Z') => Key::Character(char::from(vk.to_ascii_lowercase())),
        0x60 => Key::Character('0'),
        0x6B => Key::Character('+'),
        0x6D | 0xBD => Key::Character('-'),
        0xBB => Key::Character('='),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "chromium")]
    mod cef_key_tests {
        use super::*;
        use crate::native::chromium::{cef_dom_key, cef_flag, cef_key_events, cef_modifiers};

        const FRENCH: u32 = 0x040C;

        fn press(input: &mut Input, code: u8, extended: bool) -> Vec<cef::KeyboardInputEvent> {
            let scancode = Scancode::new(code, extended);
            let down = input.keyboard.0.press(scancode).expect("a key of the layout");
            input.update_modifiers();
            let altgr = input.keyboard.0.layout().has_altgr();
            cef_key_events(
                &down,
                scancode,
                altgr,
                cef_modifiers(input.input_modifiers()),
                input.system_key(),
                input.typing(),
            )
        }

        fn release(input: &mut Input, code: u8, extended: bool) {
            input.keyboard.0.release(Scancode::new(code, extended));
            input.update_modifiers();
        }

        fn summary(events: &[cef::KeyboardInputEvent]) -> Vec<(cef::KeyEventType, u32, u32, i32, u16)> {
            events
                .iter()
                .map(|event| {
                    (
                        event.type_,
                        event.dom_code,
                        event.dom_key,
                        event.windows_key_code,
                        event.text[0],
                    )
                })
                .collect()
        }

        fn character(value: char) -> u32 {
            cef_dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_UNICODE_FLAG) | u32::from(value)
        }

        #[test]
        fn french_keys_report_azerty_codes_keys_and_text() {
            let mut input = Input::default();
            input.set_keyboard_layout(FRENCH, 4, 0);

            let raw = cef::KeyEventType::RAWKEYDOWN;
            let char_ = cef::KeyEventType::CHAR;
            assert_eq!(
                summary(&press(&mut input, 0x10, false)),
                [
                    (raw, 0x07_0014, character('a'), 0x41, 0),
                    (char_, 0x07_0014, character('a'), 0x41, 0x61)
                ]
            );
            release(&mut input, 0x10, false);

            press(&mut input, 0x1D, false);
            let control_a = press(&mut input, 0x10, false);
            assert_eq!(summary(&control_a), [(raw, 0x07_0014, character('a'), 0x41, 0)]);
            assert_ne!(
                control_a[0].modifiers & cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN),
                0
            );
            assert!(input.shortcut_modifiers().ctrl);
            release(&mut input, 0x10, false);
            release(&mut input, 0x1D, false);
        }

        #[test]
        fn french_altgr_and_dead_keys_type_composed_characters() {
            let mut input = Input::default();
            input.set_keyboard_layout(FRENCH, 4, 0);

            let alt_graph = press(&mut input, 0x38, true);
            assert_eq!(
                alt_graph[0].dom_key,
                cef_dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_ALT_GRAPH)
            );
            let at = press(&mut input, 0x0B, false);
            assert_eq!(at.len(), 2);
            assert_eq!((at[1].type_, at[1].text[0]), (cef::KeyEventType::CHAR, u16::from(b'@')));
            let altgr_flags = cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN)
                | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN)
                | cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_ALTGR_DOWN);
            assert_eq!(at[1].modifiers & altgr_flags, altgr_flags);
            assert!(!input.shortcut_modifiers().ctrl);
            assert_eq!(at[1].is_system_key, 0);
            release(&mut input, 0x0B, false);
            release(&mut input, 0x38, true);

            let circumflex = press(&mut input, 0x1A, false);
            assert_eq!(
                summary(&circumflex),
                [(
                    cef::KeyEventType::RAWKEYDOWN,
                    0x07_002F,
                    cef_dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_DEAD_FLAG) | u32::from('^'),
                    0xDD,
                    0
                )]
            );
            release(&mut input, 0x1A, false);
            let e = press(&mut input, 0x12, false);
            assert_eq!(e.last().map(|event| event.text[0]), Some(0xEA));
        }

        #[test]
        fn keypad_and_named_keys_follow_num_lock() {
            let mut input = Input::default();
            let home = press(&mut input, 0x47, false);
            assert_eq!(
                summary(&home),
                [(
                    cef::KeyEventType::RAWKEYDOWN,
                    0x07_005F,
                    cef_dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_HOME),
                    0x24,
                    0
                )]
            );
            assert_ne!(
                home[0].modifiers & cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_IS_KEY_PAD),
                0
            );
            release(&mut input, 0x47, false);

            input.keyboard.0.synchronize(LockKeys {
                num_lock: true,
                ..LockKeys::default()
            });
            let seven = press(&mut input, 0x47, false);
            assert_eq!(summary(&seven)[0].2, character('7'));
            assert_eq!(seven[0].windows_key_code, 0x67);
            assert_ne!(
                seven[0].modifiers & cef_flag(cef::sys::cef_event_flags_t::EVENTFLAG_NUM_LOCK_ON),
                0
            );
            release(&mut input, 0x47, false);

            let f5 = press(&mut input, 0x3F, false);
            assert_eq!(f5[0].dom_key, cef_dom_key(cef::sys::cef_dom_key_t::CEF_DOM_KEY_F1) + 4);
            assert_eq!(
                model_key(&input.keyboard.0.press(Scancode::new(0x3F, false)).unwrap()),
                Some(Key::F5)
            );
        }
    }

    #[test]
    fn content_touch_lifecycle_maps_geometry_orientation_and_pressure() {
        let mut model = Model::new(800, 600).unwrap();
        let mut input = Input::default();
        let mut emitted = Vec::new();
        let down = TouchContact::new(
            3,
            120,
            100,
            TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT,
        )
        .with_contact_rect(-4, -6, 4, 6)
        .with_orientation(90)
        .with_pressure(512);
        assert!(input.apply_touch_contact(&mut model, &down, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        let (tab, focus, pressed) = &emitted[0];
        assert_eq!(*tab, model.active_id());
        assert!(*focus);
        assert_eq!(pressed.id, 3);
        assert_eq!(pressed.x, 120.0);
        assert_eq!(pressed.y, (100 - i32::try_from(model.chrome_height()).unwrap()) as f32);
        assert_eq!(pressed.radius_x, 4.0);
        assert_eq!(pressed.radius_y, 6.0);
        assert!((pressed.rotation_angle - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert!((pressed.pressure - 0.5).abs() < 1e-5);
        assert_eq!(pressed.phase, TouchPhase::Pressed);
        assert_eq!(pressed.pointer, PointerKind::Touch);

        emitted.clear();
        let moved = TouchContact::new(
            3,
            140,
            20,
            TouchContactFlags::UPDATE | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT,
        );
        assert!(input.apply_touch_contact(&mut model, &moved, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.phase, TouchPhase::Moved);
        assert_eq!(emitted[0].2.x, 140.0);
        assert_eq!(
            emitted[0].2.y,
            (20 - i32::try_from(model.chrome_height()).unwrap()) as f32
        );

        emitted.clear();
        let up = TouchContact::new(3, 140, 20, TouchContactFlags::UP);
        assert!(input.apply_touch_contact(&mut model, &up, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.phase, TouchPhase::Released);
        assert!(input.touches.is_empty());
    }

    #[test]
    fn duplicate_down_cancels_previous_contact_and_enforces_sixteen_touch_limit() {
        let mut model = Model::new(800, 600).unwrap();
        let mut input = Input::default();
        let flags = TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT;
        for id in 0..18u8 {
            let mut emitted = Vec::new();
            let contact = TouchContact::new(id, 100, 100, flags);
            assert!(input.apply_touch_contact(&mut model, &contact, &mut emitted).is_none());
            assert_eq!(emitted.len(), usize::from(id < 16));
        }
        assert_eq!(input.touches.len(), 16);

        let mut emitted = Vec::new();
        let duplicate = TouchContact::new(0, 110, 110, flags);
        assert!(
            input
                .apply_touch_contact(&mut model, &duplicate, &mut emitted)
                .is_none()
        );
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].2.phase, TouchPhase::Cancelled);
        assert_eq!(emitted[1].2.phase, TouchPhase::Pressed);
    }

    #[test]
    fn toolbar_tap_invokes_chrome_action_without_tracking_content_touch() {
        let mut model = Model::new(800, 600).unwrap();
        let tab = model.new_tab("https://example.test").unwrap();
        let mut input = Input::default();
        let mut emitted = Vec::new();
        let reload_tap = TouchContact::new(
            1,
            95,
            64,
            TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT,
        );
        let action = input.apply_touch_contact(&mut model, &reload_tap, &mut emitted);
        assert_eq!(action, Some(Action::Reload { id: tab }));
        assert!(emitted.is_empty());
        assert!(input.touches.is_empty());
    }

    #[test]
    fn pen_contacts_map_stylus_and_eraser_without_colliding_with_finger_ids() {
        let mut model = Model::new(800, 600).unwrap();
        model.new_tab("https://example.test").unwrap();
        let mut input = Input::default();
        let mut emitted = Vec::new();
        let down = PenContact::new(
            0,
            200,
            188,
            PenContactFlags::DOWN | PenContactFlags::INRANGE | PenContactFlags::INCONTACT,
        )
        .with_pen_flags(PenFlags::INVERTED)
        .with_pressure(256)
        .with_rotation(180);
        assert!(input.apply_pen_contact(&mut model, &down, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.id, PEN_ID_OFFSET);
        assert_eq!(emitted[0].2.pointer, PointerKind::Eraser);
        assert!((emitted[0].2.pressure - 0.25).abs() < 1e-5);
        assert!((emitted[0].2.rotation_angle - std::f32::consts::PI).abs() < 1e-5);

        emitted.clear();
        let up = PenContact::new(0, 200, 188, PenContactFlags::UP).with_pen_flags(PenFlags::empty());
        assert!(input.apply_pen_contact(&mut model, &up, &mut emitted).is_none());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].2.phase, TouchPhase::Released);
        assert_eq!(emitted[0].2.pointer, PointerKind::Eraser);
        assert!(input.pens.is_empty());
    }
}
