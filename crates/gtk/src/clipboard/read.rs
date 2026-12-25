//! Permission and asynchronous desktop reads for one frontend window.
use super::paste::Preview;
use crate::model::PaneRef;
use adw::prelude::*;
use gmux_client::remote::{RemoteSession, SessionHandle};
use gmux_protocol::{
    clipboard as protocol,
    clipboard::{
        Destination, ReadDescriptor, ReadEvent, ReadRequest, ReadResult, ReadStatus, Representation,
    },
};
use gtk::{gdk, gio, glib};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

/// One operation per desktop window. Clipboard bytes are never prefetched.
pub(crate) struct Desktop {
    clipboards: [gdk::Clipboard; 2],
    epochs: [Cell<u64>; 2],
    sessions: RefCell<Vec<Weak<RefCell<RemoteSession>>>>,
    active: RefCell<Option<Operation>>,
    handlers: RefCell<Vec<(gdk::Clipboard, glib::SignalHandlerId)>>,
}
struct Operation {
    pane: PaneRef,
    id: u64,
    destination: Destination,
    session: Weak<RefCell<RemoteSession>>,
    controls: super::Banner,
    cancel: gio::Cancellable,
    started: bool,
    paste: Option<Paste>,
}
enum Paste {
    Reading,
    Waiting(Preview),
    Confirm(adw::AlertDialog),
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if let Some(op) = self.active.get_mut().take() {
            op.cancel.cancel();
        }
        for (clipboard, handler) in self.handlers.get_mut().drain(..) {
            clipboard.disconnect(handler);
        }
    }
}
impl Desktop {
    pub(crate) fn new(standard: &gdk::Clipboard, primary: &gdk::Clipboard) -> Rc<Self> {
        let desktop = Rc::new(Self {
            clipboards: [standard.clone(), primary.clone()],
            epochs: [Cell::new(1), Cell::new(1)],
            sessions: RefCell::default(),
            active: RefCell::default(),
            handlers: RefCell::default(),
        });
        for destination in [Destination::Clipboard, Destination::Primary] {
            let weak = Rc::downgrade(&desktop);
            let clipboard = desktop.clipboard(destination);
            let handler = clipboard.connect_changed(move |_| {
                let Some(desktop) = weak.upgrade() else {
                    return;
                };
                let epoch = &desktop.epochs[destination as usize];
                epoch.set(
                    epoch
                        .get()
                        .checked_add(1)
                        .expect("Clipboard epoch exhausted"),
                );
                if desktop
                    .active
                    .borrow()
                    .as_ref()
                    .is_some_and(|op| op.started && op.destination == destination)
                {
                    desktop.finish(ReadStatus::IoError, true);
                }
                desktop.sessions.borrow_mut().retain(|weak| {
                    let Some(session) = weak.upgrade() else {
                        return false;
                    };
                    let _ = session.borrow().clipboard_changed(destination, epoch.get());
                    true
                });
            });
            desktop.handlers.borrow_mut().push((clipboard, handler));
        }
        desktop
    }
    pub(crate) fn clipboard(&self, destination: Destination) -> gdk::Clipboard {
        self.clipboards[destination as usize].clone()
    }
    pub(crate) fn track(&self, session: &SessionHandle) {
        self.sessions
            .borrow_mut()
            .retain(|weak| weak.strong_count() > 0);
        self.sessions.borrow_mut().push(Rc::downgrade(session));
        for destination in [Destination::Clipboard, Destination::Primary] {
            let _ = session
                .borrow()
                .clipboard_changed(destination, self.epochs[destination as usize].get());
        }
    }
    fn formats(&self, destination: Destination) -> gdk::ContentFormats {
        self.clipboard(destination)
            .formats()
            .union_serialize_mime_types()
    }
    fn targets(&self, destination: Destination) -> Vec<String> {
        // Office suites can offer more formats than a listing holds. List plain
        // text first so programs that request a listed format can still paste.
        let (plain, other): (Vec<_>, Vec<_>) = self
            .formats(destination)
            .mime_types()
            .into_iter()
            .partition(|mime| protocol::is_plain(mime));
        let mut result = Vec::new();
        let mut bytes = 0;
        for mime in plain.iter().chain(&other) {
            let mime = mime.as_str();
            if !protocol::valid_mime(mime)
                || !mime.contains('/')
                || result.iter().any(|s| s == mime)
            {
                continue;
            }
            if result.len() == protocol::MAX_TARGETS || bytes + mime.len() + 1 > 4096 {
                break;
            }
            bytes += mime.len() + 1;
            result.push(mime.to_owned());
        }
        result
    }
    pub(crate) fn paste_intent(
        self: &Rc<Self>,
        terminal: &Rc<crate::terminal::Terminal>,
        destination: Destination,
    ) -> anyhow::Result<()> {
        self.finish(ReadStatus::Busy, true);
        terminal.session.borrow().begin_clipboard_paste(
            destination,
            self.epochs[destination as usize].get(),
            self.targets(destination),
        )
    }
    pub(crate) fn cancel_pane(&self, pane: PaneRef, session: &SessionHandle) {
        session.borrow().cancel_clipboard_paste();
        if self
            .active
            .borrow()
            .as_ref()
            .is_some_and(|op| op.pane == pane)
        {
            self.finish(ReadStatus::Busy, true);
        }
    }
    fn clear_controls(controls: &super::Banner) {
        controls.dismiss();
    }

    fn finish(&self, status: ReadStatus, send: bool) {
        let Some(op) = self.active.borrow_mut().take() else {
            return;
        };
        op.cancel.cancel();
        Self::clear_controls(&op.controls);
        if let Some(paste) = op.paste {
            match paste {
                Paste::Reading => return,
                Paste::Waiting(_) => (),
                Paste::Confirm(dialog) => dialog.force_close(),
            }
            if send && let Some(session) = op.session.upgrade() {
                let _ = session.borrow().decide_clipboard_paste(op.id, false);
            }
            return;
        }
        if send && let Some(session) = op.session.upgrade() {
            let _ = session.borrow().clipboard_reply(
                ReadResult {
                    id: op.id,
                    status,
                    epoch: 0,
                    available: vec![],
                    contents: vec![],
                },
                vec![],
            );
        }
    }
    fn fail(session: &SessionHandle, id: u64, status: ReadStatus) {
        let _ = session.borrow().clipboard_reply(
            ReadResult {
                id,
                status,
                epoch: 0,
                available: vec![],
                contents: vec![],
            },
            vec![],
        );
    }
    pub(crate) fn handle(
        self: &Rc<Self>,
        terminal: &Rc<crate::terminal::Terminal>,
        target: &str,
        event: ReadEvent,
        remote: Option<&str>,
        active_window: bool,
    ) {
        match event {
            ReadEvent::Cancel { id } => {
                if self
                    .active
                    .borrow()
                    .as_ref()
                    .is_some_and(|op| op.pane == terminal.id && op.id == id && op.paste.is_none())
                {
                    self.finish(ReadStatus::Denied, false);
                }
            }
            ReadEvent::PasteResult { serial, confirm } => {
                let preview = {
                    let mut active = self.active.borrow_mut();
                    let Some(op) = active.as_mut().filter(|op| {
                        op.pane == terminal.id
                            && op.id == serial
                            && op.session.ptr_eq(&Rc::downgrade(&terminal.session))
                    }) else {
                        return;
                    };
                    let Some(Paste::Waiting(preview)) = &mut op.paste else {
                        return;
                    };
                    std::mem::take(preview)
                };
                if !confirm || !active_window || !terminal.root.is_mapped() {
                    self.active.borrow_mut().take();
                    if confirm {
                        let _ = terminal
                            .session
                            .borrow()
                            .decide_clipboard_paste(serial, false);
                    }
                    return;
                }
                self.confirm_paste(terminal, serial, preview.dialog(target, remote));
            }
            ReadEvent::PasteText {
                serial,
                destination,
                epoch,
            } => {
                if epoch != self.epochs[destination as usize].get()
                    || self.active.borrow().is_some()
                {
                    return;
                }
                self.active.replace(Some(Operation {
                    pane: terminal.id,
                    id: serial,
                    destination,
                    session: Rc::downgrade(&terminal.session),
                    controls: terminal.clipboard_controls.clone(),
                    cancel: gio::Cancellable::new(),
                    started: false,
                    paste: Some(Paste::Reading),
                }));
                self.read(
                    terminal,
                    ReadRequest {
                        id: serial,
                        destination,
                        mimes: vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
                        list: false,
                        name: String::new(),
                        granted: true,
                        epoch: Some(epoch),
                        paste_serial: Some(serial),
                    },
                    true,
                );
            }
            ReadEvent::Request { request } => {
                if request.validate().is_err() {
                    Self::fail(&terminal.session, request.id, ReadStatus::Unsupported);
                    return;
                }
                if request.mimes.is_empty() {
                    let available = if request.list {
                        self.targets(request.destination)
                    } else {
                        vec![]
                    };
                    let _ = terminal.session.borrow().clipboard_reply(
                        ReadResult {
                            id: request.id,
                            status: ReadStatus::Success,
                            epoch: self.epochs[request.destination as usize].get(),
                            available,
                            contents: vec![],
                        },
                        vec![],
                    );
                    return;
                }
                if self.active.borrow().is_some() {
                    Self::fail(&terminal.session, request.id, ReadStatus::Busy);
                    return;
                }
                if !active_window || !terminal.root.is_mapped() {
                    Self::fail(&terminal.session, request.id, ReadStatus::Denied);
                    return;
                }
                if request.granted
                    && request.epoch != Some(self.epochs[request.destination as usize].get())
                {
                    Self::fail(&terminal.session, request.id, ReadStatus::Denied);
                    return;
                }
                self.active.replace(Some(Operation {
                    pane: terminal.id,
                    id: request.id,
                    destination: request.destination,
                    session: Rc::downgrade(&terminal.session),
                    controls: terminal.clipboard_controls.clone(),
                    cancel: gio::Cancellable::new(),
                    started: false,
                    paste: None,
                }));
                let weak = Rc::downgrade(self);
                let pane = terminal.id;
                let id = request.id;
                glib::timeout_add_local_once(protocol::READ_TIMEOUT, move || {
                    if let Some(desktop) = weak.upgrade()
                        && desktop
                            .active
                            .borrow()
                            .as_ref()
                            .is_some_and(|op| op.pane == pane && op.id == id && op.paste.is_none())
                    {
                        desktop.finish(ReadStatus::Busy, true);
                    }
                });
                if request.granted {
                    self.read(terminal, request, false);
                    return;
                }
                let destination = if request.destination == Destination::Primary {
                    "primary selection"
                } else {
                    "clipboard"
                };
                let text = match remote {
                    Some(name) => format!("Share your {destination} with a program on {name}?"),
                    None => format!("Allow a program in this pane to read your {destination}?"),
                };
                let prompt = super::prompt::Prompt::new(&text);
                let deny = prompt.deny().clone();
                let allow = prompt.allow().clone();
                terminal.clipboard_controls.present(&prompt);
                let weak = Rc::downgrade(self);
                let pane = terminal.id;
                let id = request.id;
                deny.connect_clicked(move |_| {
                    if let Some(desktop) = weak.upgrade()
                        && desktop.active.borrow().as_ref().is_some_and(|op| {
                            op.pane == pane && op.id == id && op.paste.is_none() && !op.started
                        })
                    {
                        desktop.finish(ReadStatus::Denied, true);
                    }
                });
                let weak = Rc::downgrade(self);
                let pane = Rc::downgrade(terminal);
                allow.connect_clicked(move |_| {
                    if let (Some(desktop), Some(terminal)) = (weak.upgrade(), pane.upgrade()) {
                        desktop.read(&terminal, request.clone(), false);
                    }
                });
            }
        }
    }
    fn confirm_paste(
        self: &Rc<Self>,
        terminal: &Rc<crate::terminal::Terminal>,
        serial: u64,
        dialog: adw::AlertDialog,
    ) {
        self.active.borrow_mut().as_mut().unwrap().paste = Some(Paste::Confirm(dialog.clone()));
        let weak = Rc::downgrade(self);
        let pane = Rc::downgrade(terminal);
        dialog.connect_response(None, move |dialog, response| {
            let Some(desktop) = weak.upgrade() else {
                return;
            };
            if !desktop.active.borrow().as_ref().is_some_and(
                |op| matches!(&op.paste, Some(Paste::Confirm(current)) if current == dialog),
            ) {
                return;
            }
            desktop.active.borrow_mut().take();
            if let Some(terminal) = pane.upgrade() {
                let approve = response == "paste" && terminal.root.is_mapped();
                if let Err(error) = terminal
                    .session
                    .borrow()
                    .decide_clipboard_paste(serial, approve)
                {
                    terminal.report_desktop_error("Could not paste", &error.to_string());
                }
            }
        });
        dialog.present(Some(&terminal.root));
    }
    fn read(
        self: &Rc<Self>,
        terminal: &Rc<crate::terminal::Terminal>,
        request: ReadRequest,
        paste: bool,
    ) {
        let (cancel, epoch) = {
            let mut active = self.active.borrow_mut();
            let Some(op) = active.as_mut().filter(|op| {
                op.pane == terminal.id
                    && op.id == request.id
                    && op.paste.is_some() == paste
                    && !op.started
            }) else {
                return;
            };
            op.started = true;
            Self::clear_controls(&op.controls);
            (
                op.cancel.clone(),
                self.epochs[request.destination as usize].get(),
            )
        };
        let available = if request.list {
            self.targets(request.destination)
        } else {
            vec![]
        };
        let clipboard = self.clipboard(request.destination);
        let formats = self.formats(request.destination);
        let wanted: Vec<_> = request
            .mimes
            .iter()
            .filter(|m| formats.contain_mime_type(m))
            .fold(Vec::new(), |mut v, m| {
                if !v.contains(m) {
                    v.push(m.clone());
                }
                v
            });
        let weak = Rc::downgrade(self);
        let pane = Rc::downgrade(terminal);
        let timed = cancel.clone();
        glib::timeout_add_local_once(protocol::TRANSFER_TIMEOUT, move || timed.cancel());
        glib::spawn_future_local(async move {
            let operation = async {
                let mut contents = Vec::new();
                let mut total = 0;
                for mime in wanted {
                    let (stream, actual) = clipboard
                        .read_future(&[mime.as_str()], glib::Priority::DEFAULT)
                        .await?;
                    anyhow::ensure!(actual == mime, "Unexpected clipboard format");
                    let mut data = Vec::new();
                    loop {
                        let bytes = stream
                            .read_bytes_future(
                                protocol::READ_CHUNK.min(protocol::MAX_READ_BYTES - total + 1),
                                glib::Priority::DEFAULT,
                            )
                            .await?;
                        if bytes.is_empty() {
                            break;
                        }
                        anyhow::ensure!(
                            bytes.len() <= protocol::MAX_READ_BYTES - total,
                            "Clipboard is too large"
                        );
                        total += bytes.len();
                        data.extend_from_slice(&bytes);
                    }
                    let _ = stream.close_future(glib::Priority::DEFAULT).await;
                    if mime == "text/plain" || mime == "text/plain;charset=utf-8" {
                        anyhow::ensure!(
                            !data.contains(&0) && std::str::from_utf8(&data).is_ok(),
                            "Invalid clipboard text"
                        );
                    }
                    contents.push(Representation { mime, data });
                    if paste {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(contents)
            };
            let outcome = gio::CancellableFuture::new(operation, cancel.clone()).await;
            let (Some(desktop), Some(terminal)) = (weak.upgrade(), pane.upgrade()) else {
                return;
            };
            if !desktop
                .active
                .borrow()
                .as_ref()
                .is_some_and(|op| op.cancel == cancel)
            {
                return;
            }
            if desktop.epochs[request.destination as usize].get() != epoch {
                desktop.finish(ReadStatus::IoError, true);
                return;
            }
            match outcome {
                Ok(Ok(contents)) => {
                    let result = if paste {
                        let text = contents
                            .into_iter()
                            .next()
                            .map(|c| String::from_utf8(c.data).unwrap())
                            .unwrap_or_default();
                        desktop.active.borrow_mut().as_mut().unwrap().paste =
                            Some(Paste::Waiting(Preview::new(&text)));
                        let weak = Rc::downgrade(&desktop);
                        glib::timeout_add_local_once(protocol::DELIVERY_TIMEOUT, move || {
                            if let Some(desktop) = weak.upgrade()
                                && desktop.active.borrow().as_ref().is_some_and(|op| {
                                    op.cancel == cancel
                                        && matches!(op.paste, Some(Paste::Waiting(_)))
                                })
                            {
                                desktop.finish(ReadStatus::Busy, true);
                            }
                        });
                        terminal
                            .session
                            .borrow()
                            .reply_clipboard_paste_text(request.id, epoch, text)
                    } else {
                        desktop.active.borrow_mut().take();
                        let result = ReadResult {
                            id: request.id,
                            status: ReadStatus::Success,
                            epoch,
                            available,
                            contents: contents
                                .iter()
                                .map(|c| ReadDescriptor {
                                    mime: c.mime.clone(),
                                    len: c.data.len(),
                                })
                                .collect(),
                        };
                        terminal.session.borrow().clipboard_reply(result, contents)
                    };
                    if let Err(error) = result {
                        if paste {
                            desktop.finish(ReadStatus::IoError, false);
                            terminal.report_desktop_error("Could not paste", &error.to_string());
                        } else {
                            eprintln!("Could not deliver clipboard read: {error}");
                        }
                    }
                }
                Ok(Err(error)) => {
                    if paste {
                        terminal.report_desktop_error(
                            "Could not paste",
                            &format!("Could not read clipboard: {error}"),
                        );
                    }
                    desktop.finish(ReadStatus::IoError, true);
                }
                Err(_) => {
                    if paste {
                        terminal
                            .report_desktop_error("Could not paste", "Clipboard read timed out");
                    }
                    desktop.finish(ReadStatus::Busy, true);
                }
            }
        });
    }
}
