//! The search (Ctrl+K): type a few letters, run any of Lantern's functions. Shows each one's key,
//! so it also teaches them.

use egui::{Align2, Key, Modifiers, RichText, vec2};

use crate::keymap::{Action, Keymap};

#[derive(Default)]
pub struct Palette {
    open: bool,
    text: String,
    pick: usize,
    /// Just opened: the field takes the keyboard.
    focus: bool,
}

/// Other words people look for.
fn also(a: Action) -> &'static str {
    match a {
        Action::Still => "screenshot export image",
        Action::Neutral => "reset default",
        Action::Invert => "negative positive",
        Action::ViewNext => "gamma colour color",
        Action::ToggleScopes | Action::ScopesWindow => "monitor undock detach",
        Action::ToggleInfo => "header info dpx",
        Action::RunCheck | Action::ToggleCheck => "errors qc dropped frames",
        Action::HideUi => "clean interface",
        Action::ToggleHud => "statistics fps hud",
        Action::ToggleWatch => "live scanning",
        Action::GoTo => "jump tc",
        Action::AllFrames => "realtime drop",
        Action::ToggleCrop | Action::ClearMarquee => "selection",
        _ => "",
    }
}

/// The functions that have every word of `text` (all of them for none), best first: words at the
/// start of a name, then in the name, then in the group or the other words.
pub fn find(text: &str) -> Vec<Action> {
    let text = text.to_lowercase();
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut hits: Vec<(usize, Action)> = Action::ALL
        .iter()
        .filter(|a| **a != Action::Search)
        .filter_map(|&a| {
            let label = a.label().to_lowercase();
            let more = format!("{} {} {}", a.group(), a.name(), also(a)).to_lowercase();
            let mut rank = 0;
            for w in &words {
                rank += if label.starts_with(w) {
                    0
                } else if label.split(|c: char| !c.is_alphanumeric()).any(|p| p.starts_with(w)) {
                    1
                } else if label.contains(w) {
                    2
                } else if more.contains(w) {
                    3
                } else {
                    return None;
                };
            }
            Some((rank, a))
        })
        .collect();
    hits.sort_by_key(|(rank, _)| *rank);
    hits.into_iter().map(|(_, a)| a).collect()
}

impl Palette {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn toggle(&mut self) {
        *self = Palette { open: !self.open, focus: true, ..Default::default() };
    }

    /// Draw it, if open. Returns the function chosen.
    pub fn show(&mut self, ctx: &egui::Context, keys: &Keymap) -> Option<Action> {
        if !self.open {
            return None;
        }
        let (up, down, enter, esc) = ctx.input_mut(|i| {
            let mut hit = |k| i.consume_key(Modifiers::NONE, k);
            (hit(Key::ArrowUp), hit(Key::ArrowDown), hit(Key::Enter), hit(Key::Escape))
        });
        // The click that opened it is not one beside it.
        let opened = self.focus;
        let mut chosen = None;
        let area = ctx.content_rect();
        let r = egui::Window::new("search")
            .title_bar(false)
            .resizable(false)
            .anchor(Align2::CENTER_TOP, vec2(0.0, 70.0))
            .fixed_size(vec2(520.0_f32.min(area.width() - 40.0), 0.0))
            .show(ctx, |ui| {
                let field = ui.add(egui::TextEdit::singleline(&mut self.text).hint_text("Search all functions…").desired_width(f32::INFINITY));
                if std::mem::take(&mut self.focus) {
                    field.request_focus();
                }
                if field.changed() {
                    self.pick = 0;
                }
                let hits = find(&self.text);
                let last = hits.len().saturating_sub(1);
                self.pick = (self.pick + down as usize).saturating_sub(up as usize).min(last);
                if enter {
                    chosen = hits.get(self.pick).copied();
                }
                ui.add_space(4.0);
                let height = (area.height() - 220.0).clamp(80.0, 380.0);
                egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink([false, true]).show(ui, |ui| {
                    for (i, &a) in hits.iter().enumerate() {
                        let row = ui
                            .horizontal(|ui| {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let key = keys.keys_text(a);
                                    ui.add(egui::Label::new(RichText::new(if keys.chords(a).is_empty() { "" } else { &key }).monospace().weak()).selectable(false));
                                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                        ui.add(egui::Button::selectable(i == self.pick, a.label()).truncate())
                                    })
                                    .inner
                                })
                                .inner
                            })
                            .inner;
                        if i == self.pick && (up || down) {
                            row.scroll_to_me(None);
                        }
                        if row.clicked() {
                            chosen = Some(a);
                        }
                    }
                });
                if hits.is_empty() {
                    ui.label(RichText::new("Nothing with these words.").weak());
                }
            });
        let outside = r.is_some_and(|r| ctx.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !r.response.rect.contains(p))));
        if esc || chosen.is_some() || (outside && !opened) {
            self.open = false;
            ctx.request_repaint();
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_functions_by_their_words() {
        assert_eq!(find("").len(), Action::ALL.len() - 1);
        assert_eq!(find("mute")[0], Action::Mute);
        assert_eq!(find("fullscr")[0], Action::Fullscreen);
        assert_eq!(find("screenshot"), vec![Action::Still]);
        assert!(find("scopes window").contains(&Action::ScopesWindow));
        assert_eq!(find("negative")[0], Action::Invert);
        // Every word has to be there, in any order.
        assert_eq!(find("marker next")[0], Action::NextMarker);
        assert!(find("marker zebra").is_empty());
    }
}
