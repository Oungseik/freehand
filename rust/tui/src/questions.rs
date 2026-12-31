//! Question input is independent of the prompt editor, even across Esc and F2.
use crate::{
    Action,
    input::{Effect, State},
};
use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers as Mods};
use freehand_core::questions::{Question, Questions};

pub(crate) struct Pending {
    pub request: Questions,
    pub open: bool,
    pub from_prior_turn: bool,
    pub answers: Vec<String>,
    pub selected: usize,
    pub custom: String,
    pub top: Option<u16>,
}

impl Pending {
    pub fn current(&self) -> &Question {
        &self.request.questions[self.answers.len()]
    }

    pub fn insert(&mut self, text: &str) {
        self.selected = self.current().options.len();
        self.custom
            .extend(text.chars().map(|c| if c.is_control() { ' ' } else { c }));
        self.top = None;
    }
}

impl State {
    pub fn ask(&mut self, request: Questions) {
        self.questions.push_back(Pending {
            request,
            open: false,
            from_prior_turn: false,
            answers: vec![],
            selected: 0,
            custom: String::new(),
            top: Some(0),
        });
        self.prefer_waiting();
    }

    pub fn wait_for_input(&mut self, id: &str) {
        // Enter may have removed the form while the wait update was in transit.
        if let Some(q) = self.questions.iter_mut().find(|q| q.request.id == id) {
            q.request.blocking = true;
            self.prefer_waiting();
        }
    }

    // Don't switch questions under a person's hands. Once the current form is
    // closed or submitted, surface the one blocking progress, with its draft.
    fn prefer_waiting(&mut self) {
        if !self.questions.front().is_some_and(|q| q.open)
            && let Some(index) = self.questions.iter().position(|q| q.request.blocking)
            && index > 0
        {
            let waiting = self.questions.remove(index).unwrap();
            self.questions.push_front(waiting);
        }
    }

    pub fn question_key(&mut self, key: KeyEvent) -> Effect {
        let q = self.questions.front_mut().unwrap();
        let count = q.current().options.len();
        let ctrl = key.modifiers.contains(Mods::CONTROL);
        match key.code {
            Esc | F(2) => {
                q.open = !q.open;
                self.prefer_waiting();
            }
            F(3) => return self.finish_questions(true),
            Char('c') if ctrl && self.busy.is_some() => return Effect::Send(Action::Cancel),
            Char('c') if ctrl => q.open = false,
            Char('u') if ctrl => q.custom.clear(),
            Up | Down | Tab | BackTab => {
                let step = if matches!(key.code, Up | BackTab) {
                    count
                } else {
                    1
                };
                q.selected = (q.selected + step) % (count + 1);
                q.top = None;
            }
            PageUp => q.top = Some(q.top.unwrap_or(0).saturating_sub(3)),
            PageDown => q.top = Some(q.top.unwrap_or(0).saturating_add(3)),
            Backspace => {
                q.custom.pop();
                q.selected = count;
                q.top = None;
            }
            Char(c) if !ctrl && !key.modifiers.contains(Mods::ALT) => q.insert(&c.to_string()),
            Enter => {
                let value = q
                    .current()
                    .options
                    .get(q.selected)
                    .unwrap_or(&q.custom)
                    .trim();
                if value.is_empty() {
                    return Effect::None;
                }
                q.answers.push(value.to_owned());
                if q.answers.len() == q.request.questions.len() {
                    return self.finish_questions(false);
                }
                q.top = Some(0);
                q.custom.clear();
                q.selected = 0;
            }
            _ => {}
        }
        Effect::None
    }

    fn finish_questions(&mut self, skip: bool) -> Effect {
        let q = self.questions.pop_front().unwrap();
        self.prefer_waiting();
        Effect::Send(Action::Answer {
            session: self.view.id.clone(),
            id: q.request.id,
            answers: (!skip).then_some(q.answers),
        })
    }
}
