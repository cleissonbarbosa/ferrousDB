//! Running a file of SQL: what is in it, before it is run.

use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use egui::{vec2, Frame, Id, Margin, RichText, Sense, Stroke, Ui};

use super::widgets::{message, primary};
use crate::{
    editor::statements::{statements, verb},
    exchange::text::{decode, Encoding},
    files,
    format::{count, thousands},
    job::{Job, Poll},
    theme::{self, Tokens},
};

const LARGEST: u64 = 512 << 20;
/// Largest text that is opened in an editor, which gets slow with more.
const EDITED: usize = 500_000;
/// How much of it is seen.
const SEEN: usize = 4_000;

pub struct Loaded {
    pub text: Arc<String>,
    pub statements: Vec<Range<usize>>,
    /// How many of each kind there are.
    verbs: Vec<(String, usize)>,
    encoding: Encoding,
    /// Whether it is kept whole or not at all. One that has transactions of
    /// its own in the middle is not.
    whole: bool,
}

pub struct ScriptState {
    pub path: PathBuf,
    job: Option<Job<Result<Loaded, String>>>,
    pub loaded: Option<Arc<Loaded>>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Run,
    Edit,
    Close,
}

impl ScriptState {
    pub fn read(ctx: &egui::Context, path: &Path) -> Self {
        let file = path.to_path_buf();
        let job = Job::start(ctx, move || {
            let bytes = files::read(&file, LARGEST)?;
            let (text, encoding) = decode(bytes).map_err(|bad| bad.to_string())?;
            let statements = statements(&text);
            let all: Vec<String> = (statements.iter())
                .map(|range| verb(&text[range.clone()]))
                .collect();
            let whole = is_whole(&all);
            let mut verbs: BTreeMap<String, usize> = BTreeMap::new();
            for verb in all {
                *verbs.entry(verb).or_default() += 1;
            }
            Ok(Loaded {
                text: Arc::new(text),
                statements,
                verbs: verbs.into_iter().collect(),
                encoding,
                whole,
            })
        });
        ScriptState {
            path: path.to_path_buf(),
            job: Some(job),
            loaded: None,
            error: None,
        }
    }

    fn poll(&mut self) {
        let Some(mut job) = self.job.take() else {
            return;
        };
        match job.poll() {
            Poll::Running => self.job = Some(job),
            Poll::Died => self.error = Some("O arquivo não pôde ser lido.".to_string()),
            Poll::Done(Err(error)) => self.error = Some(error),
            Poll::Done(Ok(loaded)) => {
                if loaded.statements.is_empty() {
                    self.error = Some("Não há comando para executar neste arquivo.".to_string());
                }
                self.loaded = Some(Arc::new(loaded));
            }
        }
    }
}

/// Whether statements with these verbs are kept all or not at all: they have
/// no transaction, or are all in one.
fn is_whole(verbs: &[String]) -> bool {
    let is = |verb: &str, of: &[&str]| of.contains(&verb);
    let begins = |verb: &str| is(verb, &["BEGIN", "START"]);
    let ends = |verb: &str| is(verb, &["COMMIT", "END"]);
    let of_transaction = |verb: &&String| begins(verb) || ends(verb) || verb.as_str() == "ROLLBACK";
    match verbs {
        [first, inside @ .., last] if begins(first) && ends(last) => {
            !inside.iter().any(|verb| of_transaction(&verb))
        }
        all => !all.iter().any(|verb| of_transaction(&verb)),
    }
}

pub fn show(ui: &Ui, state: &mut ScriptState, can_run: bool, fresh: bool) -> Option<Answer> {
    let t = Tokens::of(ui);
    state.poll();
    let window = ui.ctx().content_rect().size();
    let width = (window.x - 120.0).clamp(320.0, 720.0);
    let height = (window.y - 300.0).clamp(80.0, 320.0);
    let mut answer = None;
    let frame = Frame::popup(ui.style()).inner_margin(Margin::same(20));
    let modal = egui::Modal::new(Id::unique("script")).frame(frame);
    let modal = modal.show(ui.ctx(), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
        let name = files::name(&state.path);
        ui.label(RichText::new(format!("Executar {name}")).font(theme::strong()));
        let loaded = state.loaded.clone();
        if let Some(loaded) = &loaded {
            // What it does, before it does it.
            let verbs: Vec<String> = (loaded.verbs.iter())
                .map(|(verb, times)| format!("{verb} {}", thousands(*times)))
                .collect();
            let all = count(loaded.statements.len(), "comando", "comandos");
            let mut told = if verbs.is_empty() {
                all
            } else {
                format!("{all}: {}.", verbs.join(", "))
            };
            if loaded.encoding != Encoding::Utf8 {
                told += &format!(" O texto foi lido como {}.", loaded.encoding.name());
            }
            ui.add(egui::Label::new(RichText::new(told).color(t.muted)).wrap());
        }
        let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let border = Stroke::new(1.0, t.line);
        let outside = egui::StrokeKind::Outside;
        ui.painter().rect_stroke(area, 0.0, border, outside);
        let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(area));
        inside.set_clip_rect(area.intersect(ui.clip_rect()));
        match &loaded {
            None if state.error.is_none() => message(&mut inside, t, &format!("Lendo {name}")),
            None => {}
            Some(loaded) => {
                egui::ScrollArea::both()
                    .id_salt("script_text")
                    .auto_shrink([false, false])
                    .min_scrolled_height(0.0)
                    .show(&mut inside, |ui| {
                        Frame::NONE.inner_margin(Margin::same(12)).show(ui, |ui| {
                            let mut seen: String = loaded.text.chars().take(SEEN).collect();
                            if seen.len() < loaded.text.len() {
                                seen += "\n…";
                            }
                            let job = crate::editor::colored(&seen, t);
                            ui.add(egui::Label::new(job).extend());
                        });
                    });
            }
        }
        if loaded.as_ref().is_some_and(|loaded| !loaded.whole) {
            let told = "Este arquivo abre e fecha as próprias transações: com um erro, o que veio antes pode ficar gravado.";
            ui.add(egui::Label::new(RichText::new(told).color(t.edited)).wrap());
        }
        if let Some(error) = &state.error {
            let label = ui.add(egui::Label::new(RichText::new(error).color(t.danger)).wrap());
            let role = egui::accesskit::Role::Alert;
            label.widget_info(|| egui::WidgetInfo::labeled(role, true, error));
        }
        ui.horizontal(|ui| {
            let some = loaded
                .as_ref()
                .is_some_and(|loaded| !loaded.statements.is_empty());
            let run = primary(ui, t, "Executar tudo", some && can_run);
            let short = loaded
                .as_ref()
                .is_some_and(|loaded| loaded.text.len() <= EDITED);
            let edit = ui.add_enabled(some && short, egui::Button::new("Abrir em uma consulta"));
            let cancel = ui.button("Cancelar");
            if fresh {
                cancel.request_focus();
            }
            for (button, meaning) in [
                (run, Answer::Run),
                (edit, Answer::Edit),
                (cancel, Answer::Close),
            ] {
                if button.clicked() {
                    answer = Some(meaning);
                }
            }
            if loaded.as_ref().is_none_or(|loaded| loaded.whole) {
                let note = "Tudo ou nada: com um erro, nada fica gravado.";
                ui.label(RichText::new(note).color(t.muted));
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(Answer::Close);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_whole_without_transactions_or_in_one() {
        let whole = |text: &str| {
            let verbs: Vec<String> = text.split(' ').map(String::from).collect();
            is_whole(&verbs)
        };
        for text in [
            "INSERT INSERT",
            "BEGIN INSERT COMMIT",
            "START INSERT END",
            "BEGIN COMMIT",
        ] {
            assert!(whole(text), "{text}");
        }
        for text in [
            "INSERT BEGIN INSERT COMMIT",
            "BEGIN INSERT COMMIT INSERT",
            "BEGIN INSERT COMMIT BEGIN INSERT COMMIT",
            "INSERT COMMIT",
            "INSERT ROLLBACK",
            "BEGIN INSERT ROLLBACK",
            "BEGIN",
        ] {
            assert!(!whole(text), "{text}");
        }
    }
}
