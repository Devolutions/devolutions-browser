//! The address field's text and selection, and how keys edit them.

/// A key the chrome or the page acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Character(char),
    Enter,
    Escape,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Tab,
    F4,
    F5,
    F11,
}

/// Clean display form of `url` when the address bar is not focused: elides `https://` and a trailing `/` on bare
/// origins, while preserving `http://` and other schemes as a security signal.
pub fn display_url(url: &str) -> String {
    let Some(rest) = url.strip_prefix("https://") else {
        return url.to_owned();
    };
    if let Some(bare) = rest.strip_suffix('/')
        && !bare.contains('/')
        && !bare.contains('?')
        && !bare.contains('#')
    {
        return bare.to_owned();
    }
    rest.to_owned()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

/// What a key did to the address field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressKey {
    /// The key is not the address field's, such as a character, which arrives as text instead.
    Unhandled,
    Consumed,
    /// Enter: go to this address, trimmed and possibly empty. The field lost focus but keeps the text until the
    /// address it leads to shows.
    Submit(String),
    /// Alt+Enter: open this address in a new tab.
    SubmitNewTab(String),
    /// Put this text, which the field copied or cut, on the clipboard.
    Copy(String),
    /// Paste the clipboard's text into the field.
    Paste,
    /// Escape or Tab: stop editing; the caller blurs the field back to the current address.
    Cancel,
}

/// The address field: its text, whether it has focus, and its selection as byte offsets of the text.
#[derive(Debug, Clone, Default)]
pub struct AddressField {
    text: String,
    focused: bool,
    cursor: usize,
    anchor: usize,
}

impl AddressField {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn focused(&self) -> bool {
        self.focused
    }

    /// The selection as (anchor, caret), in characters.
    pub fn selection(&self) -> (usize, usize) {
        (
            self.text[..self.anchor].chars().count(),
            self.text[..self.cursor].chars().count(),
        )
    }

    /// Selects from `anchor` to `caret`, in characters, as pointer input placed them.
    pub fn set_selection(&mut self, anchor: usize, caret: usize) {
        let byte = |chars: usize| {
            self.text
                .char_indices()
                .nth(chars)
                .map_or(self.text.len(), |(index, _)| index)
        };
        (self.anchor, self.cursor) = (byte(anchor), byte(caret));
    }

    /// Shows `address`, with the caret at its end.
    pub fn show(&mut self, address: &str) {
        address.clone_into(&mut self.text);
        self.cursor = self.text.len();
        self.anchor = self.cursor;
    }

    /// Gives up focus and shows `address`.
    pub fn blur(&mut self, address: &str) {
        self.focused = false;
        self.show(address);
    }

    /// Takes focus with everything selected.
    pub fn focus(&mut self) {
        self.focused = true;
        self.cursor = self.text.len();
        self.anchor = 0;
    }

    /// Takes focus for an address the user is about to type: the field starts empty while it shows `blank`, the
    /// address of a blank page.
    pub fn await_address(&mut self, blank: &str) {
        self.focus();
        if self.text == blank {
            self.text.clear();
            self.cursor = 0;
            self.anchor = 0;
        }
    }

    /// Replaces the selection with `text`, leaving the caret after it.
    pub fn insert(&mut self, text: &str) {
        let start = self.cursor.min(self.anchor);
        let end = self.cursor.max(self.anchor);
        self.text.replace_range(start..end, text);
        self.cursor = start + text.len();
        self.anchor = self.cursor;
    }

    /// Selects all text in the field.
    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    /// Currently selected text slice, or `None` when the selection is empty.
    pub fn selected_text(&self) -> Option<&str> {
        let (start, end) = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
        (start != end).then(|| &self.text[start..end])
    }

    /// Cuts the current selection, returning the removed text if non-empty.
    pub fn cut_selection(&mut self) -> Option<String> {
        let text = self.selected_text()?.to_owned();
        self.insert("");
        Some(text)
    }

    /// Selects the word (or separator run) containing the caret, as a double-click in an address bar does.
    pub fn select_word_at_cursor(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let pos = if self.cursor < self.text.len() {
            self.cursor
        } else {
            self.previous_boundary()
        };
        let Some(ch) = self.text[pos..].chars().next() else {
            return;
        };
        let word = is_word_char(ch);
        let mut start = pos;
        for (idx, c) in self.text[..pos].char_indices().rev() {
            if is_word_char(c) != word {
                break;
            }
            start = idx;
        }
        let mut end = pos + ch.len_utf8();
        for c in self.text[end..].chars() {
            if is_word_char(c) != word {
                break;
            }
            end += c.len_utf8();
        }
        self.anchor = start;
        self.cursor = end;
    }

    /// Types `text`, without its control characters.
    pub fn type_text(&mut self, text: &str) {
        let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
        self.insert(&clean);
    }

    /// Edits the field with `key` while it has focus.
    pub fn key(&mut self, key: Key, modifiers: Modifiers) -> AddressKey {
        if !self.focused {
            return AddressKey::Unhandled;
        }
        let word = modifiers.ctrl || modifiers.meta;
        if word {
            match key {
                Key::Character('a' | 'A') => {
                    self.select_all();
                    return AddressKey::Consumed;
                }
                Key::Character(key @ ('c' | 'C' | 'x' | 'X')) => {
                    let (start, end) = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
                    if start == end {
                        return AddressKey::Consumed;
                    }
                    let text = self.text[start..end].to_owned();
                    if key.eq_ignore_ascii_case(&'x') {
                        self.insert("");
                    }
                    return AddressKey::Copy(text);
                }
                Key::Character('v' | 'V') => return AddressKey::Paste,
                _ => {}
            }
        }
        match key {
            Key::Enter => {
                self.focused = false;
                let value = self.text.trim().to_owned();
                return if modifiers.alt {
                    AddressKey::SubmitNewTab(value)
                } else {
                    AddressKey::Submit(value)
                };
            }
            Key::Escape | Key::Tab => return AddressKey::Cancel,
            Key::Backspace => {
                if self.cursor == self.anchor {
                    self.anchor = if word {
                        self.previous_word_boundary()
                    } else {
                        self.previous_boundary()
                    };
                }
                self.insert("");
            }
            Key::Delete => {
                if self.cursor == self.anchor {
                    self.anchor = if word {
                        self.next_word_boundary()
                    } else {
                        self.next_boundary()
                    };
                }
                self.insert("");
            }
            Key::Left => {
                self.cursor = if !modifiers.shift && self.cursor != self.anchor {
                    self.cursor.min(self.anchor)
                } else if word {
                    self.previous_word_boundary()
                } else {
                    self.previous_boundary()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Right => {
                self.cursor = if !modifiers.shift && self.cursor != self.anchor {
                    self.cursor.max(self.anchor)
                } else if word {
                    self.next_word_boundary()
                } else {
                    self.next_boundary()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Home => {
                self.cursor = 0;
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::End => {
                self.cursor = self.text.len();
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            Key::Character(_) => return AddressKey::Unhandled,
            Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::F4 | Key::F5 | Key::F11 => {}
        }
        AddressKey::Consumed
    }

    fn previous_boundary(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |ch| self.cursor + ch.len_utf8())
    }

    fn previous_word_boundary(&self) -> usize {
        let mut iter = self.text[..self.cursor].char_indices().rev().peekable();
        let mut pos = self.cursor;
        while let Some(&(idx, ch)) = iter.peek() {
            if is_word_char(ch) {
                break;
            }
            pos = idx;
            iter.next();
        }
        while let Some(&(idx, ch)) = iter.peek() {
            if !is_word_char(ch) {
                break;
            }
            pos = idx;
            iter.next();
        }
        pos
    }

    fn next_word_boundary(&self) -> usize {
        let mut pos = self.cursor;
        let mut iter = self.text[self.cursor..].chars().peekable();
        while let Some(&ch) = iter.peek() {
            if is_word_char(ch) {
                break;
            }
            pos += ch.len_utf8();
            iter.next();
        }
        while let Some(&ch) = iter.peek() {
            if !is_word_char(ch) {
                break;
            }
            pos += ch.len_utf8();
            iter.next();
        }
        pos
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focused(text: &str) -> AddressField {
        let mut field = AddressField::default();
        field.show(text);
        field.focus();
        field
    }

    #[test]
    fn enter_submits_the_trimmed_text_and_gives_up_focus() {
        let mut field = focused(" example.com ");
        assert_eq!(
            field.key(Key::Enter, Modifiers::default()),
            AddressKey::Submit("example.com".to_owned())
        );
        assert!(!field.focused());
        // oracle: Chrome keeps the typed address until the navigation it starts commits.
        assert_eq!(field.text(), " example.com ");
    }

    #[test]
    fn cut_copies_the_selection_and_removes_it() {
        let mut field = focused("héllo");
        field.set_selection(1, 3);
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert_eq!(field.key(Key::Character('x'), ctrl), AddressKey::Copy("él".to_owned()));
        // mutant: byte offsets taken as characters would split "é" here.
        assert_eq!(field.text(), "hlo");
        assert_eq!(field.selection(), (1, 1));
    }

    #[test]
    fn backspace_removes_one_character_before_the_caret() {
        let mut field = focused("aé");
        field.key(Key::End, Modifiers::default());
        field.key(Key::Backspace, Modifiers::default());
        assert_eq!(field.text(), "a");
    }

    #[test]
    fn keys_do_nothing_without_focus() {
        let mut field = AddressField::default();
        field.show("a");
        assert_eq!(field.key(Key::Backspace, Modifiers::default()), AddressKey::Unhandled);
        assert_eq!(field.text(), "a");
    }

    #[test]
    fn awaiting_an_address_clears_a_blank_page() {
        let mut field = AddressField::default();
        field.show("about:blank");
        field.await_address("about:blank");
        assert_eq!(field.text(), "");
        let mut field = AddressField::default();
        field.show("https://a.b/");
        field.await_address("about:blank");
        assert_eq!(field.text(), "https://a.b/");
        assert_eq!(field.selection(), (0, 12));
    }

    #[test]
    fn ctrl_navigation_selection_and_deletion_step_by_word() {
        let mut field = focused("https://example.com/foo bar");
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::default()
        };
        field.key(Key::End, Modifiers::default());
        field.key(Key::Left, ctrl);
        assert_eq!(field.selection(), (24, 24), "before 'bar'");
        field.key(Key::Left, ctrl_shift);
        assert_eq!(field.selection(), (24, 20), "selects 'foo '");
        field.key(Key::Backspace, Modifiers::default());
        assert_eq!(field.text(), "https://example.com/bar");

        field.key(Key::Home, Modifiers::default());
        field.key(Key::Right, ctrl);
        assert_eq!(field.selection(), (5, 5), "after 'https'");
        field.key(Key::Delete, ctrl);
        assert_eq!(field.text(), "https.com/bar");

        field.key(Key::End, Modifiers::default());
        field.key(Key::Backspace, ctrl);
        assert_eq!(field.text(), "https.com/");
    }

    #[test]
    fn alt_enter_submits_in_new_tab() {
        let mut field = focused("  rust-lang.org  ");
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            field.key(Key::Enter, alt),
            AddressKey::SubmitNewTab("rust-lang.org".to_owned())
        );
        assert!(!field.focused());
    }

    #[test]
    fn select_word_at_cursor_selects_word_segment() {
        let mut field = focused("https://example.com/docs");
        field.set_selection(10, 10); // inside "example"
        field.select_word_at_cursor();
        assert_eq!(field.selection(), (8, 15));
    }

    #[test]
    fn display_url_elides_https_and_bare_trailing_slash() {
        assert_eq!(display_url("https://example.com/"), "example.com");
        assert_eq!(display_url("https://example.com/docs/"), "example.com/docs/");
        assert_eq!(display_url("https://example.com/?q=1"), "example.com/?q=1");
        assert_eq!(display_url("http://example.com/"), "http://example.com/");
        assert_eq!(display_url("about:blank"), "about:blank");
    }

    #[test]
    fn selected_text_and_cut_selection_operate_on_active_selection() {
        let mut field = focused("https://example.com");
        field.set_selection(8, 15);
        assert_eq!(field.selected_text(), Some("example"));
        assert_eq!(field.cut_selection().as_deref(), Some("example"));
        assert_eq!(field.text(), "https://.com");
        assert_eq!(field.selected_text(), None);
    }
}
