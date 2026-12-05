use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{js_string, paths::Platform, trim, truthy};

pub const LIST_LIMIT: usize = 5;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    subject: String,
    send_at: Value,
    status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Prompt {
    count: usize,
    items: Vec<Item>,
    hidden: usize,
    uncertain: bool,
}

/// None means listing failed. Date formatting belongs to the dialog adapter.
pub fn prompt(rows: Option<&Value>) -> Option<Prompt> {
    let Some(rows) = rows else {
        return Some(Prompt {
            count: 0,
            items: vec![],
            hidden: 0,
            uncertain: true,
        });
    };
    let pending = rows
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| truthy(row) && row["status"] != "failed");
    let count = pending.clone().count();
    (count > 0).then(|| Prompt {
        count,
        items: pending
            .take(LIST_LIMIT)
            .map(|row| {
                let subject = if truthy(&row["subject"]) {
                    js_string(&row["subject"])
                } else {
                    String::new()
                };
                let subject = trim(&subject);
                Item {
                    subject: if subject.is_empty() {
                        "(no subject)"
                    } else {
                        subject
                    }
                    .into(),
                    send_at: if truthy(&row["sendAt"]) {
                        row["sendAt"].clone()
                    } else {
                        json!("")
                    },
                    status: if row["status"] == "sending" {
                        "sending"
                    } else {
                        "pending"
                    },
                }
            })
            .collect(),
        hidden: count.saturating_sub(LIST_LIMIT),
        uncertain: false,
    })
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Event {
    Close,
    BeforeQuit,
    OrdinaryChoice { quit: bool },
    OrdinaryCleanupFinished,
    StartUpdate { aborted: bool },
    UpdateChoice { quit: bool, aborted: bool },
    AbortUpdatePrompt,
    UpdateCleanupFinished { ok: bool, aborted: bool },
    UpdateBeforeExitFinished { ok: bool, aborted: bool },
    UpdateQuitFinished { ok: bool },
    ResumeUpdate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    Allow,
    Hide,
    Blocked,
    Cleanup,
    Prompt,
    CleanupForUpdate,
    BeforeExit,
    QuitApp,
    Busy,
    Stayed,
    Aborted,
    Failed,
    Updated,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Update {
    #[default]
    Idle,
    Prompt,
    Cleanup,
    BeforeExit,
    Quitting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Ordinary,
    Update,
}

#[derive(Default)]
pub struct Controller {
    confirmed: bool,
    cleaning: bool,
    cleaned: Option<Mode>,
    prompting: Option<Mode>,
    update: Update,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub confirmed: bool,
    pub cleaning: bool,
    pub update_ready: bool,
}

impl Controller {
    pub fn state(&self) -> State {
        State {
            confirmed: self.confirmed,
            cleaning: self.cleaning,
            update_ready: self.cleaned == Some(Mode::Update),
        }
    }

    fn ordinary_prompt(&mut self) -> Decision {
        if self.prompting.is_none() {
            self.prompting = Some(Mode::Ordinary);
            Decision::Prompt
        } else {
            Decision::Blocked
        }
    }

    fn finish_update(&mut self, decision: Decision) -> Option<Decision> {
        self.update = Update::Idle;
        if self.cleaned.is_none() {
            self.cleaning = false;
        }
        Some(decision)
    }

    /// A prompt decision blocks the native event and asks the adapter to present the supplied prompt.
    /// Cleanup completion arrives after the ordinary retry timer, or after each awaited update step.
    pub fn transition(
        &mut self,
        event: Event,
        platform: Platform,
        needs_prompt: bool,
    ) -> Option<Decision> {
        use Decision as D;
        use Event as E;
        Some(match event {
            E::Close => {
                if self.cleaned.is_some() {
                    D::Allow
                } else if self.update != Update::Idle || self.cleaning || self.confirmed {
                    D::Blocked
                } else if platform == Platform::Darwin && self.prompting.is_none() {
                    D::Hide
                } else if needs_prompt {
                    self.ordinary_prompt()
                } else {
                    D::Allow
                }
            }
            E::BeforeQuit => {
                if self.cleaned.is_some() {
                    D::Allow
                } else if self.update != Update::Idle || self.cleaning {
                    D::Blocked
                } else if self.confirmed || !needs_prompt {
                    self.cleaning = true;
                    D::Cleanup
                } else {
                    self.ordinary_prompt()
                }
            }
            E::OrdinaryChoice { quit } if self.prompting == Some(Mode::Ordinary) => {
                self.prompting = None;
                if !quit || self.confirmed || self.cleaning {
                    return None;
                }
                self.confirmed = true;
                D::QuitApp
            }
            E::OrdinaryCleanupFinished
                if self.cleaning && self.update == Update::Idle && self.cleaned.is_none() =>
            {
                self.cleaned = Some(Mode::Ordinary);
                D::QuitApp
            }
            E::StartUpdate { aborted } => {
                if self.prompting.is_some()
                    || self.cleaning
                    || self.confirmed
                    || self.update != Update::Idle
                {
                    D::Busy
                } else if aborted {
                    D::Aborted
                } else if needs_prompt {
                    self.update = Update::Prompt;
                    self.prompting = Some(Mode::Update);
                    D::Prompt
                } else {
                    self.update = Update::Cleanup;
                    self.cleaning = true;
                    D::CleanupForUpdate
                }
            }
            E::AbortUpdatePrompt if self.update == Update::Prompt => {
                return self.finish_update(D::Aborted)
            }
            E::UpdateChoice { quit, aborted } if self.prompting == Some(Mode::Update) => {
                self.prompting = None;
                if self.update != Update::Prompt {
                    return None;
                }
                if !quit {
                    return self.finish_update(D::Stayed);
                }
                if aborted {
                    return self.finish_update(D::Aborted);
                }
                self.update = Update::Cleanup;
                self.cleaning = true;
                D::CleanupForUpdate
            }
            E::UpdateCleanupFinished { ok, aborted } if self.update == Update::Cleanup => {
                if !ok || aborted {
                    return self.finish_update(if ok { D::Aborted } else { D::Failed });
                }
                self.update = Update::BeforeExit;
                D::BeforeExit
            }
            E::UpdateBeforeExitFinished { ok, aborted } if self.update == Update::BeforeExit => {
                if !ok || aborted {
                    return self.finish_update(if ok { D::Aborted } else { D::Failed });
                }
                self.update = Update::Quitting;
                self.cleaned = Some(Mode::Update);
                D::QuitApp
            }
            E::UpdateQuitFinished { ok } if self.update == Update::Quitting => {
                if !ok {
                    self.cleaned = None;
                }
                return self.finish_update(if ok { D::Updated } else { D::Failed });
            }
            E::ResumeUpdate if self.cleaned == Some(Mode::Update) => {
                self.cleaned = None;
                self.cleaning = false;
                return None;
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_during_prompt_leaves_dialog_busy_until_settled() {
        let mut app = Controller::default();
        let mut run = |event| app.transition(event, Platform::Win32, true);
        assert_eq!(
            run(Event::StartUpdate { aborted: false }),
            Some(Decision::Prompt)
        );
        assert_eq!(run(Event::AbortUpdatePrompt), Some(Decision::Aborted));
        assert_eq!(
            run(Event::StartUpdate { aborted: false }),
            Some(Decision::Busy)
        );
        assert_eq!(
            run(Event::UpdateChoice {
                quit: true,
                aborted: true
            }),
            None
        );
        assert_eq!(
            run(Event::StartUpdate { aborted: false }),
            Some(Decision::Prompt)
        );
    }
}
