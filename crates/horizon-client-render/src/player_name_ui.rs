//! Horizon Settings' offline player name editor (`horizon-player.txt`).
//!
//! Draws a centered text field with Done and Cancel buttons (following
//! `radial_editor::NameEntry`), using registering widget helpers so mouse,
//! keyboard, controller navigation and the on-screen keyboard all work.
use crate::{
    graphics_style::{self as style, BUTTON_H},
    hud::{HudAtlas, HudBatch, rgba},
    hud_kit::fit::wrap,
    lang,
    text::Text,
    ui,
};

/// Maximum length of a Minecraft player name (`StringUtil.isValidPlayerName`).
pub const NAME_MAX: usize = 16;

const FIELD_W: f32 = 200.0;
const STEP_Y: f32 = 25.0;
const BLOCK_H: f32 = STEP_Y * 2.0 + BUTTON_H;
const TOP_MIN: f32 = 44.0;

/// Matches `StringUtil.isValidPlayerName` (`lan::conn::valid_name`):
/// 1–16 printable ASCII characters with no spaces (`33..127`).
pub fn valid_name(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len()) && name.chars().all(|c| c as u32 > 32 && (c as u32) < 127)
}

/// Outcome of an input on [`PlayerNameEntry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Nothing,
    Save(String),
    Back,
}

/// Offline player name editor page (`Page::PlayerName`).
pub(crate) struct PlayerNameEntry {
    field: ui::EditBox,
    signed_in: Option<String>,
}

impl PlayerNameEntry {
    pub(crate) fn new(current: &str, signed_in: Option<String>) -> Self {
        let mut field = ui::EditBox::new(0.0, 0.0, FIELD_W, BUTTON_H);
        field.max_length = NAME_MAX;
        field.set_value(current);
        field.focused = true;
        Self { field, signed_in }
    }

    fn top(h: f32) -> f32 {
        ((h - BLOCK_H) / 2.0).floor().max(TOP_MIN)
    }

    fn buttons(&self, w: f32, h: f32) -> [([f32; 4], bool, bool); 2] {
        let x = (w / 2.0).floor() - FIELD_W / 2.0;
        let top = Self::top(h);
        let ok = valid_name(&self.field.value);
        [
            ([x, top + STEP_Y, FIELD_W, BUTTON_H], ok, true),
            ([x, top + STEP_Y * 2.0, FIELD_W, BUTTON_H], true, false),
        ]
    }

    pub(crate) fn draw_contents(
        &mut self,
        batch: &mut HudBatch,
        atlas: &HudAtlas,
        cursor: (f32, f32),
    ) {
        let (w, h) = (batch.width.ceil(), batch.height.ceil());
        let title = Text::literal(lang::get("horizon.pages.player_name"));
        style::title(batch, atlas, &title);

        let x = (w / 2.0).floor() - FIELD_W / 2.0;
        let top = Self::top(h);
        let ok = valid_name(&self.field.value);

        self.field.x = x;
        self.field.y = top;
        self.field.width = FIELD_W;
        self.field.height = BUTTON_H;
        self.field.draw(batch, atlas, None);

        for ([bx, by, bw, bh], active, is_done) in self.buttons(w, h) {
            let (label, action) = if is_done {
                ("gui.done", crate::widgets::Action::Done)
            } else {
                ("gui.cancel", crate::widgets::Action::Cancel)
            };
            let hover = ui::hovered(cursor, bx, by, bw, bh);
            let text = Text::literal(lang::get(label));
            ui::action_button(batch, atlas, action, bx, by, bw, bh, &text, active, hover);
        }

        let (note, color) = if !ok {
            (
                lang::get("horizon.player_name.invalid"),
                rgba(255, 110, 110, 255),
            )
        } else if let Some(account) = &self.signed_in {
            (
                lang::tr("horizon.player_name.offline_note", &[account]),
                rgba(160, 160, 160, 255),
            )
        } else {
            (
                lang::get("horizon.player_name.hint"),
                rgba(160, 160, 160, 255),
            )
        };
        let max_w = (w - 24.0).min(300.0);
        let width = |s: &str| HudBatch::text_width(atlas, s).ceil();
        let note_y = top + STEP_Y * 2.0 + BUTTON_H + 10.0;
        for (i, line) in wrap(&note, max_w, width).iter().enumerate() {
            let lx = ((w - HudBatch::text_width(atlas, line)) / 2.0).floor();
            batch.text(atlas, line, lx, note_y + i as f32 * 10.0, color, true);
        }
    }

    pub(crate) fn click(
        &mut self,
        atlas: &HudAtlas,
        (x, y): (f32, f32),
        (w, h): (f32, f32),
    ) -> Action {
        for ([bx, by, bw, bh], active, is_done) in self.buttons(w, h) {
            if ui::hovered((x, y), bx, by, bw, bh) {
                if !active {
                    return Action::Nothing;
                }
                return if is_done {
                    Action::Save(self.field.value.clone())
                } else {
                    Action::Back
                };
            }
        }
        let field = &mut self.field;
        field.focused = ui::hovered((x, y), field.x, field.y, field.width, field.height);
        if field.focused {
            field.click(atlas, x, false, false);
        }
        Action::Nothing
    }

    pub(crate) fn typing(&self) -> bool {
        self.field.focused
    }

    pub(crate) fn type_text(&mut self, text: &str) {
        if self.field.focused {
            self.field.insert_text(text);
        }
    }

    pub(crate) fn shortcut(
        &mut self,
        shortcut: crate::clipboard::EditShortcut,
        clipboard: &mut dyn crate::clipboard::Clipboard,
    ) -> bool {
        if self.field.focused {
            self.field.shortcut(shortcut, clipboard);
        }
        self.field.focused
    }

    pub(crate) fn key(
        &mut self,
        key: winit::keyboard::KeyCode,
        text: Option<&str>,
        ctrl: bool,
        shift: bool,
    ) -> Action {
        use winit::keyboard::KeyCode as K;
        match key {
            K::Escape => return Action::Back,
            K::Enter | K::NumpadEnter => {
                if valid_name(&self.field.value) {
                    return Action::Save(self.field.value.clone());
                }
                return Action::Nothing;
            }
            _ if self.field.focused => {
                if !self.field.key(key, ctrl, shift)
                    && let Some(t) = text
                {
                    let typed: String = t.chars().filter(|c| !c.is_control()).collect();
                    if !typed.is_empty() {
                        self.field.insert_text(&typed);
                    }
                }
            }
            _ => {}
        }
        Action::Nothing
    }
}
