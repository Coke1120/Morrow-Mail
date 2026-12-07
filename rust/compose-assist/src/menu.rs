use std::collections::HashSet;

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuContext {
    pub editable: bool,
    pub password: bool,
    pub main_frame: bool,
    pub compose_page: bool,
}

impl MenuContext {
    pub fn eligible(&self) -> bool {
        self.editable && !self.password && self.main_frame && self.compose_page
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target<'a> {
    pub field: &'a str,
    pub compose_open: bool,
    pub focused: bool,
    pub disabled: bool,
    pub read_only: bool,
    pub content_editable: bool,
    pub busy: bool,
}

impl Target<'_> {
    fn editable(&self) -> bool {
        self.compose_open
            && self.focused
            && !self.disabled
            && !self.read_only
            && !self.busy
            && (self.field != "compose-editor" || self.content_editable)
    }

    pub fn eligible(&self) -> bool {
        matches!(
            self.field,
            "compose-editor"
                | "compose-subject"
                | "compose-to"
                | "compose-cc"
                | "compose-bcc"
                | "ai-prompt"
        ) && self.editable()
    }

    /// Recheck a captured target. The renderer compares its text and context
    /// and passes only the comparison results.
    pub fn current(&self, review: &Freshness) -> bool {
        self.editable()
            && review.alive_before
            && review.alive_after
            && review.same_sequence
            && review.connected
            && review.same_context
            && review.same_text
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Freshness {
    pub alive_before: bool,
    pub alive_after: bool,
    pub same_sequence: bool,
    pub connected: bool,
    pub same_context: bool,
    pub same_text: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options<'a> {
    pub translation: bool,
    pub spellcheck: bool,
    pub misspelled: bool,
    pub replace_misspelling: bool,
    #[serde(borrow)]
    pub suggestions: Vec<Option<&'a str>>,
    pub methods: Vec<&'a str>,
    pub enabled_flags: Vec<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Item<'a> {
    Suggestion {
        label: String,
        word: &'a str,
    },
    NoSuggestions,
    Separator,
    Translate,
    Edit {
        label: &'static str,
        method: &'static str,
        accelerator: Option<&'static str>,
        enabled: bool,
    },
}

pub fn items<'a>(options: &Options<'a>) -> Vec<Item<'a>> {
    use Item::*;
    let mut items = Vec::new();
    if options.spellcheck && options.misspelled && options.replace_misspelling {
        let mut seen = HashSet::new();
        for &word in options
            .suggestions
            .iter()
            .flatten()
            .filter(|&&word| {
                !word.is_empty()
                    && word.encode_utf16().count() <= 120
                    && !word.bytes().any(|byte| matches!(byte, 0..=31 | 127))
                    && seen.insert(word)
            })
            .take(8)
        {
            items.push(Suggestion {
                label: word.replace('&', "&&"),
                word,
            });
        }
        if items.is_empty() {
            items.push(NoSuggestions);
        }
        items.push(Separator);
    }
    if options.translation {
        items.extend([Translate, Separator]);
    }
    for (label, method, flag, accelerator) in [
        ("Undo", "undo", "canUndo", Some("CmdOrCtrl+Z")),
        ("Redo", "redo", "canRedo", Some("CmdOrCtrl+Shift+Z")),
        ("Cut", "cut", "canCut", Some("CmdOrCtrl+X")),
        ("Copy", "copy", "canCopy", Some("CmdOrCtrl+C")),
        ("Paste", "paste", "canPaste", Some("CmdOrCtrl+V")),
        (
            "Paste and match style",
            "pasteAndMatchStyle",
            "canPaste",
            None,
        ),
        (
            "Select all",
            "selectAll",
            "canSelectAll",
            Some("CmdOrCtrl+A"),
        ),
    ] {
        if options.methods.contains(&method) {
            items.push(Edit {
                label,
                method,
                accelerator,
                enabled: options.enabled_flags.contains(&flag),
            });
        }
    }
    items
}
