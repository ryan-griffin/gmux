use super::*;
use gmux_protocol::Cell;
use gmux_protocol::transport::{PaneHeader, RECORD_PREFIX_BYTES, Record};
use tokio::io::AsyncWriteExt;

fn record(sequence: u64, text: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    Packet::Pane(gmux_protocol::transport::PaneUpdate {
        header: PaneHeader {
            scroll_serial: sequence,
            notifications: vec!["x".repeat(text)],
            ..Default::default()
        },
        cells: vec![],
    })
    .encode_into(&mut bytes)
    .unwrap();
    bytes
}

#[test]
fn partial_bulk_records_cannot_block_small_streams_and_teardown_releases_credit() {
    let bulk = Arc::new(tokio::sync::Semaphore::new(incoming::MAX_BYTES));
    let small = Arc::new(tokio::sync::Semaphore::new(128 * 1024));
    let mut readers = Vec::new();
    let mut receivers = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..4 {
        let (socket, peer) = tokio::io::duplex(1024);
        let (sender, receiver) = incoming::channel_with_pools(
            incoming::MAX_BYTES,
            4,
            bulk.clone(),
            small.clone(),
            bulk.clone(),
        );
        let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
        readers.push(runtime::spawn(async move {
            read_packets(socket, &sender, &wake, Duration::from_secs(2)).await
        }));
        receivers.push(receiver);
        peers.push(peer);
    }
    // A hostile, but bounded, declaration consumes all bulk credit while waiting
    // for its JSON. Another bulk reader waits for credit. Neither can enter the
    // small pool's FIFO queue.
    let mut prefix = record(0, 0)[..RECORD_PREFIX_BYTES].to_vec();
    prefix[12..16].copy_from_slice(&(incoming::MAX_BYTES as u32).to_le_bytes());
    runtime::block_on(async {
        peers[0].write_all(&prefix).await.unwrap();
        peers[1].write_all(&prefix).await.unwrap();
        // Also keep a small record incomplete on another connection.
        peers[2]
            .write_all(&record(0, 0)[..RECORD_PREFIX_BYTES])
            .await
            .unwrap();
    });
    let start = Instant::now();
    while bulk.available_permits() != 0 {
        assert!(start.elapsed() < Duration::from_secs(1));
        std::thread::yield_now();
    }
    runtime::block_on(async {
        for sequence in 1..=3 {
            peers[3].write_all(&record(sequence, 0)).await.unwrap();
        }
    });
    let start = Instant::now();
    for sequence in 1..=3 {
        loop {
            if let Ok(packet) = receivers[3].try_recv() {
                assert_eq!(
                    packet.unwrap().as_pane().unwrap().header.scroll_serial,
                    sequence
                );
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "small update blocked behind another stream"
            );
            std::thread::yield_now();
        }
    }
    for reader in &readers {
        reader.abort();
    }
    for reader in readers {
        let _ = runtime::block_on(reader);
    }
    drop(receivers);
    assert_eq!(bulk.available_permits(), incoming::MAX_BYTES);
    assert_eq!(small.available_permits(), 128 * 1024);
}

#[test]
fn staged_pixels_wait_for_image_credit_and_can_interleave_bulk_records() {
    use gmux_protocol::graphics::{GraphicsUpdate, Image, Layer, PixelFormat, Placement};

    let pixels = vec![1, 2, 3, 4];
    let image = Arc::new(Image {
        key: 1,
        width: 1,
        height: 1,
        format: PixelFormat::Rgba,
        pixels: pixels.clone(),
    });
    let mut bytes = Vec::new();
    Packet::ImageStart(transport::ImageStart {
        pane: 1,
        images: vec![image.clone()],
    })
    .encode_into(&mut bytes)
    .unwrap();
    let start = Record::decode(bytes[..RECORD_PREFIX_BYTES].try_into().unwrap()).unwrap();
    let mut offer = Vec::new();
    Packet::ImageOffer(transport::ImageOffer {
        id: 1,
        bytes: start.decode_bytes(),
    })
    .encode_into(&mut offer)
    .unwrap();
    offer.extend_from_slice(&record(42, 96 * 1024));
    bytes.extend_from_slice(&record(43, 96 * 1024));
    Packet::ImageChunk(pixels.clone())
        .encode_into(&mut bytes)
        .unwrap();
    Packet::Pane(gmux_protocol::transport::PaneUpdate {
        header: PaneHeader {
            meta: gmux_protocol::transport::Metadata {
                id: 1,
                ..Default::default()
            },
            frame: Some(gmux_protocol::Frame {
                cols: 1,
                rows: 1,
                ..Default::default()
            }),
            graphics: Some(GraphicsUpdate {
                replace: true,
                cell_pixels: [8, 16],
                cell_subpixels: None,
                unicode_cell_pixels: None,
                frozen_cell_pixels: None,
                placements: vec![Placement {
                    image: 1,
                    layer: Layer::AboveText,
                    cell: [0, 0],
                    offset: [0, 0],
                    size: [1, 1],
                    source: [0, 0, 1, 1],
                    source_subpixels: None,
                    fit_rows: None,
                    sizing: None,
                }],
                images: vec![image],
            }),
            ..Default::default()
        },
        cells: vec![],
    })
    .encode_into(&mut bytes)
    .unwrap();
    let small_bytes = 64 * 1024;
    let bulk = Arc::new(tokio::sync::Semaphore::new(incoming::MAX_BYTES));
    let small = Arc::new(tokio::sync::Semaphore::new(small_bytes));
    let image_pool = Arc::new(tokio::sync::Semaphore::new(small_bytes));
    let (sender, receiver) = incoming::channel_with_pools(
        incoming::MAX_BYTES,
        4,
        bulk.clone(),
        small.clone(),
        image_pool.clone(),
    );
    let busy = image_pool
        .clone()
        .try_acquire_many_owned(small_bytes as u32)
        .unwrap();
    let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
    let mut progress = sender.image_progress();
    let (socket, mut peer) = tokio::io::duplex(1024);
    let reader = runtime::spawn(async move {
        read_packets(socket, &sender, &wake, Duration::from_secs(3)).await
    });
    runtime::block_on(async {
        peer.write_all(&offer).await.unwrap();
        let ordinary = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(packet) = receiver.try_recv() {
                    break packet.unwrap().into_pane().unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(ordinary.header.scroll_serial, 42);
        assert_eq!(progress.borrow().ready, 0);
        assert_eq!(small.available_permits(), small_bytes);
        assert_eq!(bulk.available_permits(), incoming::MAX_BYTES);
        drop(busy);
        tokio::time::timeout(Duration::from_secs(2), progress.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(progress.borrow().ready, 1);
        peer.write_all(&bytes).await.unwrap();
        drop(peer);
        assert_eq!(
            reader
                .await
                .unwrap()
                .unwrap_err()
                .downcast::<std::io::Error>()
                .unwrap()
                .kind(),
            std::io::ErrorKind::UnexpectedEof,
        );
    });
    let ordinary = receiver.try_recv().unwrap().unwrap().into_pane().unwrap();
    assert_eq!(ordinary.header.scroll_serial, 43);
    let packet = receiver.try_recv().unwrap().unwrap().into_pane().unwrap();
    assert_eq!(packet.header.graphics.unwrap().images[0].pixels, pixels);
    assert_eq!(bulk.available_permits(), incoming::MAX_BYTES);
    assert_eq!(image_pool.available_permits(), small_bytes);
}

#[test]
fn expired_partial_record_returns_its_decode_credit() {
    let shared = Arc::new(tokio::sync::Semaphore::new(incoming::MAX_BYTES));
    let (sender, receiver) = incoming::channel_with_budget(incoming::MAX_BYTES, 4, shared.clone());
    let (socket, mut peer) = tokio::io::duplex(1024);
    let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
    let bytes = record(1, 0);
    let reader = runtime::spawn(async move {
        read_packets(socket, &sender, &wake, Duration::from_millis(30)).await
    });
    runtime::block_on(async {
        peer.write_all(&bytes[..RECORD_PREFIX_BYTES]).await.unwrap();
    });
    assert!(
        runtime::block_on(reader)
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("deadline")
    );
    assert_eq!(shared.available_permits(), incoming::MAX_BYTES);
    drop(receiver);
}

#[test]
fn canceled_blocking_decode_keeps_credit_until_worker_and_result_are_dropped() {
    let shared = Arc::new(tokio::sync::Semaphore::new(incoming::MAX_BYTES));
    let (sender, receiver) = incoming::channel_with_budget(incoming::MAX_BYTES, 4, shared.clone());
    let bytes = record(1, 128 * 1024);
    let framing = Record::decode(bytes[..RECORD_PREFIX_BYTES].try_into().unwrap()).unwrap();
    let reservation = runtime::block_on(sender.reserve_decode(framing.decode_bytes())).unwrap();
    let (started, ready) = std::sync::mpsc::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    let (ended, done) = std::sync::mpsc::channel();
    let task = runtime::spawn(async move {
        runtime::blocking(move || {
            let header = framing.parse_header(&bytes[RECORD_PREFIX_BYTES..]).unwrap();
            started.send(()).unwrap();
            finished.recv().unwrap();
            // Returned values still hold credit if the async caller was aborted.
            ended.send(()).unwrap();
            (header, reservation)
        })
        .await
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    task.abort();
    let _ = runtime::block_on(task);
    assert_eq!(
        shared.available_permits(),
        incoming::MAX_BYTES - framing.decode_bytes()
    );
    // Executor work proceeds even while that worker is deliberately stalled.
    runtime::block_on(runtime::spawn(async {})).unwrap();
    finish.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(2)).unwrap();
    let start = Instant::now();
    while shared.available_permits() != incoming::MAX_BYTES {
        assert!(start.elapsed() < Duration::from_secs(1));
        std::thread::yield_now();
    }
    drop(receiver);
}

#[test]
fn a_ready_large_cell_decode_yields_before_delaying_other_io() {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    let packet = Packet::Pane(gmux_protocol::transport::PaneUpdate {
        header: PaneHeader {
            frame: Some(gmux_protocol::Frame {
                cols: 512,
                rows: 256,
                ..Default::default()
            }),
            rows: (0..256).collect(),
            ..Default::default()
        },
        cells: vec![Cell::default(); 512 * 256],
    });
    let mut bytes = Vec::new();
    packet.encode_into(&mut bytes).unwrap();
    let mut large = bytes.as_slice();
    let mut decoding = pin!(Packet::read_message_async(&mut large));
    let mut context = Context::from_waker(Waker::noop());
    // Even an always-ready reader exposing the entire record must yield.
    assert!(decoding.as_mut().poll(&mut context).is_pending());
    let small = record(42, 0);
    let mut small = small.as_slice();
    let mut other = pin!(Packet::read_message_async(&mut small));
    match other.as_mut().poll(&mut context) {
        Poll::Ready(Ok(Some(packet))) => {
            assert_eq!(packet.as_pane().unwrap().header.scroll_serial, 42)
        }
        _ => panic!("small record could not progress while the large decode yielded"),
    }
    let packet = runtime::block_on(decoding).unwrap().unwrap();
    assert_eq!(packet.as_pane().unwrap().cells.len(), 512 * 256);
}

#[test]
fn fragmented_mixed_events_keep_order_and_release_credit() {
    let shared = Arc::new(tokio::sync::Semaphore::new(1024 * 1024));
    let (sender, receiver) = incoming::channel_with_budget(incoming::MAX_BYTES, 8, shared.clone());
    let text = format!("{}終🙂", "x".repeat(128 * 1024));
    let mut bytes = Vec::new();
    Packet::Clipboard(gmux_protocol::clipboard::Write {
        destination: gmux_protocol::clipboard::Destination::Clipboard,
        content: Some(text.clone().into()),
    })
    .encode_into(&mut bytes)
    .unwrap();
    let state = serde_json::from_value(serde_json::json!({
        "daemon":"01010101010101010101010101010101", "home_directory":"/tmp",
        "hostname":"host", "machine_kind":"server", "revision":3,
        "result":{"ok":true}, "execution":{"tabs":[]}, "metadata":[]
    }))
    .unwrap();
    for event in [
        Packet::Execution(state),
        Packet::Git(transport::GitMetadata {
            id: 7,
            directory: "/tmp".into(),
            branch: "main".into(),
        }),
        Packet::ClipboardRead(transport::ClipboardRead {
            pane: 7,
            event: gmux_protocol::clipboard::ReadEvent::Cancel { id: 9 },
        }),
        Packet::Clipboard(gmux_protocol::clipboard::Write {
            destination: gmux_protocol::clipboard::Destination::Primary,
            content: None,
        }),
    ] {
        event.encode_into(&mut bytes).unwrap();
    }
    bytes.extend_from_slice(&record(42, 0));
    let (socket, mut peer) = tokio::io::duplex(127);
    let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
    let reader = runtime::spawn(async move {
        read_packets(socket, &sender, &wake, Duration::from_secs(2)).await
    });
    let writer = runtime::spawn(async move {
        peer.write_all(&bytes).await.unwrap();
    });
    runtime::block_on(writer).unwrap();
    assert!(runtime::block_on(reader).unwrap().is_err()); // Peer closed after the ordered stream.
    let (clipboard, held) = receiver.try_recv_reserved().unwrap();
    let Packet::Clipboard(write) = clipboard.unwrap() else {
        panic!("expected clipboard");
    };
    let clipboard = write.content.unwrap();
    assert_eq!(clipboard.0[0].data, text.as_bytes());
    assert!(
        matches!(receiver.try_recv().unwrap().unwrap(), Packet::Execution(state) if state.revision == 3)
    );
    assert!(matches!(receiver.try_recv().unwrap().unwrap(), Packet::Git(git) if git.id == 7));
    assert!(
        matches!(receiver.try_recv().unwrap().unwrap(), Packet::ClipboardRead(read) if read.pane == 7)
    );
    assert!(
        matches!(receiver.try_recv().unwrap().unwrap(), Packet::Clipboard(write) if write.content.is_none())
    );
    assert_eq!(
        receiver
            .try_recv()
            .unwrap()
            .unwrap()
            .as_pane()
            .unwrap()
            .header
            .scroll_serial,
        42
    );
    assert!(shared.available_permits() < 1024 * 1024);
    drop(held);
    assert_eq!(shared.available_permits(), 1024 * 1024);
}
