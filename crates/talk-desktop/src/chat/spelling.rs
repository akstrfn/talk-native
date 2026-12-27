//! On-demand Linux spelling suggestions. Send only the selected word to
//! Hunspell over stdin. Never write a dictionary or change text automatically.
use super::coordinator::Inner;
use crate::driver::Action;
use std::{process::Stdio, time::Duration};
use talk_core::application::{DraftEdit, operations::Operation};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

impl Inner {
    pub(super) fn check_spelling(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.get_composing() || !ui.get_writable() || ui.get_modal() || ui.get_backgrounded() {
            return;
        }
        let text = ui.get_draft();
        let (a, b) = (ui.get_anchor(), ui.get_cursor());
        let Some(word) = text
            .get(a.min(b) as usize..a.max(b) as usize)
            .filter(|s| !s.is_empty() && s.len() <= 128 && s.chars().all(char::is_alphabetic))
        else {
            self.notice.show("Select one word to check its spelling.");
            return;
        };
        let token = ui.get_active();
        let word = word.to_owned();
        let op = Operation::local(self.destination(&token), Action::Lookup, async move {
            Ok(
                tokio::time::timeout(Duration::from_secs(2), suggestions(&word))
                    .await
                    .ok()
                    .flatten(),
            )
        });
        self.run_action(op, move |i, result| {
            let Some(ui) = i.ui.upgrade() else { return };
            if !ui.get_composing()
                || ui.get_backgrounded()
                || ui.get_modal()
                || ui.get_draft() != text
                || (ui.get_anchor(), ui.get_cursor()) != (a, b)
            {
                return;
            }
            let Ok(Some(words)) = result else {
                i.notice
                    .show("Spelling needs Hunspell and a dictionary for your language.");
                return;
            };
            if words.is_empty() {
                i.notice.show("No spelling suggestions for this word.");
                return;
            }
            let mut menu = i.menu(&token, "Spelling suggestions");
            for word in words {
                let text = text.clone();
                menu.item(word.clone(), move |i| {
                    let Some(ui) = i.ui.upgrade() else { return };
                    if ui.get_writable() && ui.get_draft() == text && !i.ui_has_preedit(&ui) {
                        ui.invoke_select_draft(a, b);
                        i.edit_draft(DraftEdit::Insert(&word));
                    }
                });
            }
            menu.show(i);
        });
    }
}

async fn suggestions(word: &str) -> Option<Vec<String>> {
    let mut child = Command::new("/usr/bin/hunspell")
        .args(["-a", "-i", "UTF-8"])
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    // In pipe mode ^ treats the rest of the line as text, never a command.
    child
        .stdin
        .take()?
        .write_all(format!("^{word}\n").as_bytes())
        .await
        .ok()?;
    let mut reply = String::new();
    child
        .stdout
        .take()?
        .take(8192)
        .read_to_string(&mut reply)
        .await
        .ok()?;
    if reply.len() >= 8192 || !child.wait().await.ok()?.success() {
        return None;
    }
    let line = reply.lines().nth(1)?;
    Some(line.split_once(": ").map_or_else(Vec::new, |(_, words)| {
        words
            .split(", ")
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.contains(char::is_control))
            .take(6)
            .map(str::to_owned)
            .collect()
    }))
}
