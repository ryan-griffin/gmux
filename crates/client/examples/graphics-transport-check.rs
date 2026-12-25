//! Verify pane snapshots and clipboard traffic over a throttled daemon stream.
use anyhow::Context as _;
use gmux_client::{ipc::Endpoint, remote::SessionManager};
use gmux_protocol::{
    clipboard::{Destination, Event, ReadEvent},
    theme::Theme,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

fn wait(mut ready: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready()? {
        anyhow::ensure!(
            Instant::now() < deadline,
            "Timed out waiting for client snapshot"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [control, stream, directory, image_id, text_id, pixels] = args.as_slice() else {
        anyhow::bail!(
            "Expected control socket, stream socket, fixture directory, pane IDs and pixel count"
        );
    };
    let directory = PathBuf::from(directory);
    let (image_id, text_id, pixels): (u64, u64, usize) =
        (image_id.parse()?, text_id.parse()?, pixels.parse()?);
    let endpoint = Endpoint::unix(control.into(), stream.into());
    let mut client =
        SessionManager::connect_at(endpoint, gmux_platform::unix::ipc::Wake::new()?, true)?;
    client.execution_state()?;
    let theme = Theme::adwaita(true);
    let image = client.attach(image_id, &theme)?;
    let text = client.attach(text_id, &theme)?;
    image.borrow_mut().resize(40, 8, 8, 16, 320, 128)?;
    text.borrow_mut().resize(80, 24, 8, 16, 640, 384)?;
    client.set_subscription([image_id, text_id].into_iter().collect(), false)?;
    client.set_clipboard_reads(true)?;
    text.borrow().clipboard_changed(Destination::Clipboard, 1)?;
    wait(|| {
        client.poll();
        Ok(image.borrow().text().contains("BEFORE_IMAGE")
            && text.borrow().text().contains("BEFORE_INPUT"))
    })?;
    std::fs::write(directory.join("graphics-client-ready"), [])?;

    wait(|| {
        client.poll();
        let image = image.borrow();
        anyhow::ensure!(
            image
                .snapshot()
                .graphics
                .is_none_or(|graphics| graphics.placements.is_empty()),
            "Partial graphics became visible"
        );
        Ok(directory.join("graphics-client-transfer").exists())
    })?;
    image.borrow().send(b"INPUT_TO_IMAGE_PANE")?;
    image.borrow_mut().resize(42, 8, 8, 16, 336, 128)?;
    text.borrow().send(b"ECHO_REQUEST")?;
    text.borrow()
        .begin_clipboard_paste(Destination::Clipboard, 1, vec!["text/plain".into()])?;
    let mut pasted = false;
    let started = Instant::now();
    wait(|| {
        let mut reply = Ok(());
        client.poll_with_clipboard_events(|event| {
            if let Event::Read {
                pane,
                event: ReadEvent::PasteText { serial, epoch, .. },
            } = event
                && pane == text_id
            {
                pasted = true;
                reply = text.borrow().reply_clipboard_paste_text(
                    serial,
                    epoch,
                    "PASTE_DURING_IMAGE".into(),
                );
            }
        });
        reply?;
        anyhow::ensure!(
            started.elapsed() < Duration::from_secs(4),
            "Input waited behind the image"
        );
        let image = image.borrow();
        anyhow::ensure!(
            image
                .snapshot()
                .graphics
                .is_none_or(|graphics| graphics.placements.is_empty()),
            "Image completed before interactive traffic"
        );
        Ok(pasted
            && text.borrow().text().contains("ECHO_DURING_IMAGE")
            && image.text().contains("ECHO_IN_IMAGE_PANE")
            && image.snapshot().frame.cols == 42)
    })?;
    std::fs::write(directory.join("graphics-client-interactive"), [])?;

    wait(|| {
        client.poll();
        let image = image.borrow();
        let snapshot = image.snapshot();
        let has_latest_text = image.text().contains("ECHO_IN_IMAGE_PANE");
        let pictures = snapshot
            .graphics
            .filter(|graphics| !graphics.placements.is_empty());
        let Some(graphics) = pictures else {
            return Ok(false);
        };
        anyhow::ensure!(
            has_latest_text && snapshot.frame.cols == 42,
            "Completed image restored an older viewport"
        );
        let picture = graphics
            .image(graphics.placements[0].image)
            .context("Missing image generation")?;
        anyhow::ensure!(
            picture.pixels.len() == pixels
                && picture
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [255, 0, 0, 255]),
            "Incomplete image payload"
        );
        Ok(true)
    })?;
    Ok(())
}
