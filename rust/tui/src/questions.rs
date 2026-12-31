//! Question input is independent of the prompt editor, even across Esc and F2.
use crate::{
    Action,
    input::{Effect, State},
};
use crossterm::event::{KeyCode::*, KeyEvent, KeyEventKind, KeyModifiers as Mods};
use freehand_core::questions::{Answer, Question, Questions};

pub(crate) struct Draft {
    // Moving the highlight must never grant consent to the highlighted option.
    pub selected: usize,
    pub answer: Answer,
}

impl Draft {
    pub fn custom(&self) -> &str {
        match &self.answer {
            Answer::Text(s) => s,
            Answer::Choice(_) => "",
        }
    }
}

pub(crate) struct Pending {
    pub request: Questions,
    pub open: bool,
    pub from_prior_turn: bool,
    pub drafts: Vec<Draft>,
    // The page after the last question is the review (multi-question only).
    pub at: usize,
    pub top: u16,
    pub follow: bool,
}

impl Pending {
    pub fn current(&self) -> Option<&Question> {
        self.request.questions.get(self.at)
    }

    pub fn answers(&self) -> impl Iterator<Item = (&Question, &str)> {
        self.request
            .questions
            .iter()
            .zip(&self.drafts)
            .map(|(q, d)| (q, d.answer.value(q)))
    }

    fn visit(&mut self, index: usize) {
        self.at = index;
        self.top = 0;
        self.follow = false;
        if let Some(draft) = self.drafts.get_mut(index) {
            draft.selected = match &draft.answer {
                Answer::Choice(i) => *i,
                Answer::Text(text) if !text.is_empty() => {
                    self.request.questions[index].options.len()
                }
                _ => draft.selected,
            };
            self.follow = draft.selected > 0
                || !draft
                    .answer
                    .value(&self.request.questions[index])
                    .is_empty();
        }
    }

    fn typing(&mut self) -> Option<&mut String> {
        let draft = self.drafts.get_mut(self.at)?;
        draft.selected = self.request.questions[self.at].options.len();
        self.follow = true;
        if matches!(draft.answer, Answer::Choice(_)) {
            draft.answer = Answer::Text(String::new());
        }
        match &mut draft.answer {
            Answer::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn insert(&mut self, text: &str) {
        if !text.is_empty()
            && let Some(custom) = self.typing()
        {
            custom.extend(text.chars().map(|c| if c.is_control() { ' ' } else { c }));
        }
    }

    // Only Enter on review or a confirmed single answer can submit the form.
    fn confirm(&mut self) -> bool {
        if let Some(draft) = self.drafts.get_mut(self.at) {
            if draft.selected < self.request.questions[self.at].options.len() {
                draft.answer = Answer::Choice(draft.selected);
            } else if draft.custom().trim().is_empty() {
                return false;
            }
            if self.drafts.len() > 1 {
                self.visit(self.at + 1);
                return false;
            }
        }
        let missing = self.answers().position(|(_, value)| value.is_empty());
        if let Some(index) = missing {
            self.visit(index);
            return false;
        }
        true
    }

    fn edit(&mut self, key: KeyEvent) -> bool {
        let multiple = self.drafts.len() > 1;
        let plain = !key.modifiers.intersects(Mods::CONTROL | Mods::ALT);
        let count = self.current().map_or(0, |q| q.options.len());
        let review = self.at == self.drafts.len();
        match key.code {
            Left | BackTab if multiple => self.visit(self.at.saturating_sub(1)),
            Right | Tab if multiple && !review => self.visit(self.at + 1),
            PageUp | PageDown => {
                self.follow = false;
                self.top = if key.code == PageUp {
                    self.top.saturating_sub(3)
                } else {
                    self.top.saturating_add(3)
                };
            }
            Enter => return self.confirm(),
            Char(c @ '1'..='9') if plain && (review || self.drafts[self.at].selected < count) => {
                let i = (c as u8 - b'1') as usize;
                if review {
                    if i < self.drafts.len() {
                        self.visit(i);
                    }
                } else if i <= count {
                    self.drafts[self.at].selected = i;
                    self.follow = true;
                    return i < count && self.confirm();
                }
            }
            Up | Down | Tab | BackTab if !review => {
                let draft = &mut self.drafts[self.at];
                let step = if matches!(key.code, Up | BackTab) {
                    count
                } else {
                    1
                };
                draft.selected = (draft.selected + step) % (count + 1);
                self.follow = true;
            }
            Backspace => {
                self.typing().and_then(String::pop);
            }
            Char('u') if key.modifiers.contains(Mods::CONTROL) => {
                if let Some(custom) = self.typing() {
                    custom.clear();
                }
            }
            Char(c) if plain => self.insert(&c.to_string()),
            _ => {}
        }
        false
    }
}

impl State {
    pub fn ask(&mut self, request: Questions, answers: Option<Vec<Answer>>) {
        let count = request.questions.len();
        let review = answers.is_some() && count > 1;
        let mut answers = answers.unwrap_or_default().into_iter();
        let drafts = (0..count)
            .map(|_| Draft {
                selected: 0,
                answer: answers
                    .next()
                    .unwrap_or_else(|| Answer::Text(String::new())),
            })
            .collect();
        let mut form = Pending {
            drafts,
            request,
            open: false,
            from_prior_turn: self.busy.is_none(),
            at: 0,
            top: 0,
            follow: false,
        };
        form.visit(if review { count } else { 0 });
        self.questions.push_back(form);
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
        // Holding a shortcut must not answer another page or send the review.
        if key.kind == KeyEventKind::Repeat
            && matches!(key.code, Enter | F(2) | F(3) | Char('1'..='9'))
        {
            return Effect::None;
        }
        let q = self.questions.front_mut().unwrap();
        let ctrl = key.modifiers.contains(Mods::CONTROL);
        match key.code {
            Esc | F(2) => {
                q.open = !q.open;
                self.prefer_waiting();
            }
            F(3) => return self.finish_questions(true),
            Char('c') if ctrl && self.busy.is_some() => return Effect::Send(Action::Cancel),
            Char('c') if ctrl => q.open = false,
            _ => {
                if q.edit(key) {
                    return self.finish_questions(false);
                }
            }
        }
        Effect::None
    }

    fn finish_questions(&mut self, skip: bool) -> Effect {
        let q = self.questions.pop_front().unwrap();
        self.prefer_waiting();
        let answers = (!skip).then(|| q.drafts.into_iter().map(|d| d.answer).collect());
        Effect::Send(Action::Answer {
            session: self.view.id.clone(),
            id: q.request.id,
            answers,
        })
    }
}
