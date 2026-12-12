use adw::prelude::*;

#[derive(Default)]
pub(super) struct Preview {
    text: String,
    truncated: bool,
    control_sequence: bool,
}

impl Preview {
    pub(super) fn new(text: &str) -> Self {
        let end = text.char_indices().nth(512).map_or(text.len(), |(i, _)| i);
        Self {
            text: text[..end].to_owned(),
            truncated: end < text.len(),
            control_sequence: text.contains("\x1b[201~"),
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

    pub(super) fn dialog(&self, target: &str, remote: Option<&str>) -> adw::AlertDialog {
        let heading = if self.control_sequence {
            "Paste Text With Control Sequences?"
        } else {
            "Paste Multiple Lines?"
        };
        let mut warning = String::from("Pasting this text could run commands immediately.");
        if remote.is_some() {
            warning.push_str(
                " The remote daemon already has the text. Cancel prevents delivery to the program.",
            );
        }
        if self.truncated {
            warning.push_str(" Only the first 512 characters are shown.");
        }
        let destination = match remote {
            Some(name) => format!("{target} on {name}"),
            None => target.to_owned(),
        };
        let destination = gtk::Label::builder()
            .label(&destination)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .css_classes(["heading"])
            .build();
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
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.append(&destination);
        content.append(&scroll);
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(warning)
            .extra_child(&content)
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("paste", "Paste Anyway");
        dialog.set_response_appearance("paste", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog
    }
}
