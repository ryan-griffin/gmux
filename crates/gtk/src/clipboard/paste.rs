use adw::prelude::*;

#[derive(Default)]
pub(super) struct Preview {
    text: String,
    truncated: bool,
}

impl Preview {
    pub(super) fn new(text: &str) -> Self {
        let end = text.char_indices().nth(512).map_or(text.len(), |(i, _)| i);
        Self {
            text: text[..end].to_owned(),
            truncated: end < text.len(),
        }
    }

    fn display_text(&self) -> String {
        let mut result = String::new();
        for c in self.text.chars() {
            match c {
                '\n' => result.push_str("↵\n"),
                '\r' => result.push('␍'),
                '\t' => result.push('⇥'),
                '\x1b' => result.push('␛'),
                c if c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
                {
                    result.extend(c.escape_default())
                }
                c => result.push(c),
            }
        }
        result
    }

    pub(super) fn dialog(&self, pane: u64, remote: Option<&str>) -> adw::AlertDialog {
        let mut warning = String::from("Pasting this text could run commands immediately.");
        if remote.is_some() {
            warning.push_str(" The remote daemon has already received the text. Cancel keeps it from reaching the program.");
        }
        if self.truncated {
            warning.push_str(" Only the first 512 characters are shown.");
        }
        let heading = match remote {
            Some(name) => format!("Paste Into Pane {} on {name}?", pane),
            None => format!("Paste Into Pane {}?", pane),
        };
        let label = gtk::Label::builder()
            .label(self.display_text())
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(42)
            .css_classes(["monospace"])
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .child(&label)
            .propagate_natural_height(true)
            .max_content_height(160)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(warning)
            .extra_child(&scroll)
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("paste", "Paste Anyway");
        dialog.set_response_appearance("paste", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog
    }
}
