use std::sync::Arc;

use anyhow::{bail, Context, Result};
use cipher::{BlockEncrypt, KeyInit};
use des::Des;
use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::frame_diff;
use super::zrle;

/// Input event forwarded from VNC client to the input subsystem.
#[derive(Debug, Clone)]
pub enum InputEvent {
    Pointer { button_mask: u8, x: u16, y: u16 },
    Key { down: bool, keysym: u32 },
}

/// A dirty rectangle to send to the client.
#[derive(Clone)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// BGRA pixel data for this rectangle, row-major.
    pub data: Vec<u8>,
}

/// RFB has a u16 rectangle count, not a limit on dirty tiles. If an extremely
/// fragmented update exceeds that wire field, refresh the complete current
/// frame rather than truncating/wrapping the count or dropping client changes.
fn fit_update_rectangles(rects: Vec<Rect>, frame: &[u8], width: u16, height: u16) -> Vec<Rect> {
    if rects.len() <= usize::from(u16::MAX) { return rects; }
    vec![Rect { x: 0, y: 0, width, height, data: frame.to_vec() }]
}

/// Client-negotiated pixel format.
#[derive(Clone, Debug)]
struct ClientPixelFormat {
    bpp: u8,
    depth: u8,
    big_endian: bool,
    red_max: u16,
    green_max: u16,
    blue_max: u16,
    red_shift: u8,
    green_shift: u8,
    blue_shift: u8,
}

impl ClientPixelFormat {
    /// Our server's default: 32bpp LE, red=16, green=8, blue=0 (BGRX byte order).
    fn server_default() -> Self {
        Self {
            bpp: 32,
            depth: 24,
            big_endian: false,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 16,
            green_shift: 8,
            blue_shift: 0,
        }
    }

    fn from_bytes(buf: &[u8]) -> Self {
        Self {
            bpp: buf[0],
            depth: buf[1],
            big_endian: buf[2] != 0,
            red_max: u16::from_be_bytes([buf[4], buf[5]]),
            green_max: u16::from_be_bytes([buf[6], buf[7]]),
            blue_max: u16::from_be_bytes([buf[8], buf[9]]),
            red_shift: buf[10],
            green_shift: buf[11],
            blue_shift: buf[12],
        }
    }

    fn valid(&self) -> bool {
        if !matches!(self.bpp, 8 | 16 | 32) || self.depth == 0 || self.depth > self.bpp {
            return false;
        }
        let mut used = 0u64;
        for (max, shift) in [(self.red_max, self.red_shift), (self.green_max, self.green_shift), (self.blue_max, self.blue_shift)] {
            if max == 0 || !(u32::from(max) + 1).is_power_of_two() || shift >= self.bpp {
                return false;
            }
            let mask = u64::from(max) << shift;
            if mask >= (1u64 << self.bpp) || mask & used != 0 { return false; }
            used |= mask;
        }
        used.count_ones() <= u32::from(self.depth)
    }

    fn cpixel(&self) -> std::ops::Range<usize> {
        let bpp = usize::from(self.bpp / 8);
        if self.bpp == 32 && self.depth <= 24 {
            let mask = (u32::from(self.red_max) << self.red_shift)
                | (u32::from(self.green_max) << self.green_shift)
                | (u32::from(self.blue_max) << self.blue_shift);
            if mask & 0xff000000 == 0 {
                return if self.big_endian { 1..4 } else { 0..3 };
            }
            if mask & 0x000000ff == 0 {
                return if self.big_endian { 0..3 } else { 1..4 };
            }
        }
        0..bpp
    }

    fn matches_server_default(&self) -> bool {
        self.bpp == 32
            && !self.big_endian
            && self.red_max == 255
            && self.green_max == 255
            && self.blue_max == 255
            && self.red_shift == 16
            && self.green_shift == 8
            && self.blue_shift == 0
    }
}

/// Convert BGRA pixel data to the client's requested pixel format.
fn convert_pixels(bgra: &[u8], pf: &ClientPixelFormat) -> Vec<u8> {
    let bytes_pp = (pf.bpp / 8) as usize;
    let num_pixels = bgra.len() / 4;
    let mut out = Vec::with_capacity(num_pixels * bytes_pp);

    for i in 0..num_pixels {
        let off = i * 4;
        let b = bgra[off] as u32;
        let g = bgra[off + 1] as u32;
        let r = bgra[off + 2] as u32;

        let rs = if pf.red_max == 255 {
            r
        } else {
            r * pf.red_max as u32 / 255
        };
        let gs = if pf.green_max == 255 {
            g
        } else {
            g * pf.green_max as u32 / 255
        };
        let bs = if pf.blue_max == 255 {
            b
        } else {
            b * pf.blue_max as u32 / 255
        };

        let pixel = (rs << pf.red_shift) | (gs << pf.green_shift) | (bs << pf.blue_shift);

        match bytes_pp {
            4 => {
                if pf.big_endian {
                    out.extend_from_slice(&pixel.to_be_bytes());
                } else {
                    out.extend_from_slice(&pixel.to_le_bytes());
                }
            }
            2 => {
                if pf.big_endian {
                    out.extend_from_slice(&(pixel as u16).to_be_bytes());
                } else {
                    out.extend_from_slice(&(pixel as u16).to_le_bytes());
                }
            }
            1 => {
                out.push(pixel as u8);
            }
            _ => {
                // Shouldn't happen with standard VNC clients
                out.extend_from_slice(&{ pixel }.to_le_bytes()[..bytes_pp]);
            }
        }
    }

    out
}

/// Server-side pixel format: 32bpp, depth 24, little-endian,
/// true-color, blue at bits 0-7, green at 8-15, red at 16-23.
/// This matches BGRA byte order in memory.
const PIXEL_FORMAT: [u8; 16] = [
    32, // bits-per-pixel
    24, // depth
    0,  // big-endian-flag (little-endian)
    1,  // true-colour-flag
    0, 255, // red-max (255)
    0, 255, // green-max (255)
    0, 255, // blue-max (255)
    16,  // red-shift
    8,   // green-shift
    0,   // blue-shift
    0, 0, 0, // padding
];

/// Compute the VNC DES response for a given password and 16-byte challenge.
///
/// VNC DES key derivation (VNC-specific):
/// 1. Password is truncated/zero-padded to 8 bytes
/// 2. Each byte's bit order is reversed (MSB <-> LSB)
/// 3. DES ECB encrypts the 16-byte challenge as two 8-byte blocks
fn vnc_des_auth(password: &str, challenge: &[u8; 16]) -> [u8; 16] {
    let mut key_bytes = [0u8; 8];
    for (i, &b) in password.as_bytes().iter().take(8).enumerate() {
        key_bytes[i] = b;
    }
    // Reverse bit order of each byte (VNC-specific quirk)
    for byte in &mut key_bytes {
        *byte = byte.reverse_bits();
    }

    let cipher = Des::new_from_slice(&key_bytes).expect("DES key is always 8 bytes");

    let mut result = [0u8; 16];
    result.copy_from_slice(challenge);

    let (block0, block1) = result.split_at_mut(8);
    cipher.encrypt_block(block0.into());
    cipher.encrypt_block(block1.into());

    result
}

/// Perform VNC Authentication (Type 2) challenge-response.
/// Returns Ok(true) if auth succeeded, Ok(false) if failed.
async fn perform_vnc_auth(stream: &mut TcpStream, password: &str) -> Result<bool> {
    let challenge: [u8; 16] = rand::rng().random();

    stream
        .write_all(&challenge)
        .await
        .context("send VNC auth challenge")?;

    let mut response = [0u8; 16];
    stream
        .read_exact(&mut response)
        .await
        .context("read VNC auth response")?;

    let expected = vnc_des_auth(password, &challenge);
    Ok(response == expected)
}

/// Handle a single VNC client connection.
pub async fn handle_client(
    mut stream: TcpStream,
    width: u16,
    height: u16,
    mut frame_rx: watch::Receiver<Arc<Vec<u8>>>,
    input_tx: mpsc::Sender<InputEvent>,
    password: Option<&str>,
    compression_level: Option<u32>,
) -> Result<()> {
    // Batch framebuffer writes below; do not let Nagle/delayed ACK hold the
    // final small chunk of an interactive update or a handshake response.
    stream.set_nodelay(true).context("enable TCP_NODELAY")?;
    // === RFB Handshake ===

    stream
        .write_all(b"RFB 003.008\n")
        .await
        .context("send protocol version")?;

    let mut ver_buf = [0u8; 12];
    stream
        .read_exact(&mut ver_buf)
        .await
        .context("read client version")?;

    // Parse client version to determine the RFB minor version.
    // Format: "RFB 003.MMM\n"
    let rfb_minor = std::str::from_utf8(&ver_buf)
        .ok()
        .and_then(|s| s.get(8..11))
        .and_then(|m| m.parse::<u16>().ok())
        .unwrap_or(8);
    tracing::info!("Client requested RFB 003.{:03}", rfb_minor);

    match rfb_minor {
        // RFB 3.3 (and older): server dictates security type as u32, no SecurityResult.
        0..=6 => {
            if let Some(pw) = password {
                // Type 2: VNC Authentication
                stream
                    .write_all(&2u32.to_be_bytes())
                    .await
                    .context("send security type 2 (3.3)")?;
                if !perform_vnc_auth(&mut stream, pw).await? {
                    // RFB 3.3: no SecurityResult, just close the connection
                    bail!("VNC authentication failed");
                }
            } else {
                stream
                    .write_all(&1u32.to_be_bytes())
                    .await
                    .context("send security type (3.3)")?;
            }
        }
        // RFB 3.7: security type list + client selection, but no SecurityResult.
        7 => {
            if let Some(pw) = password {
                stream
                    .write_all(&[1, 2])
                    .await
                    .context("send security types (3.7)")?;

                let mut sec_type = [0u8; 1];
                stream
                    .read_exact(&mut sec_type)
                    .await
                    .context("read security type selection (3.7)")?;
                if sec_type[0] != 2 {
                    bail!("Client selected unsupported security type {}", sec_type[0]);
                }
                if !perform_vnc_auth(&mut stream, pw).await? {
                    bail!("VNC authentication failed");
                }
            } else {
                stream
                    .write_all(&[1, 1])
                    .await
                    .context("send security types (3.7)")?;

                let mut sec_type = [0u8; 1];
                stream
                    .read_exact(&mut sec_type)
                    .await
                    .context("read security type selection (3.7)")?;
                if sec_type[0] != 1 {
                    bail!("Client selected unsupported security type {}", sec_type[0]);
                }
            }
        }
        // RFB 3.8+: security type list + client selection + SecurityResult.
        _ => {
            if let Some(pw) = password {
                stream
                    .write_all(&[1, 2])
                    .await
                    .context("send security types")?;

                let mut sec_type = [0u8; 1];
                stream
                    .read_exact(&mut sec_type)
                    .await
                    .context("read security type selection")?;
                if sec_type[0] != 2 {
                    bail!("Client selected unsupported security type {}", sec_type[0]);
                }

                if perform_vnc_auth(&mut stream, pw).await? {
                    // SecurityResult: OK
                    stream
                        .write_all(&0u32.to_be_bytes())
                        .await
                        .context("send security result")?;
                } else {
                    // SecurityResult: Failed
                    stream
                        .write_all(&1u32.to_be_bytes())
                        .await
                        .context("send security result (failed)")?;
                    let reason = b"Authentication failed";
                    stream
                        .write_all(&(reason.len() as u32).to_be_bytes())
                        .await
                        .ok();
                    stream.write_all(reason).await.ok();
                    bail!("VNC authentication failed");
                }
            } else {
                stream
                    .write_all(&[1, 1])
                    .await
                    .context("send security types")?;

                let mut sec_type = [0u8; 1];
                stream
                    .read_exact(&mut sec_type)
                    .await
                    .context("read security type selection")?;
                if sec_type[0] != 1 {
                    bail!("Client selected unsupported security type {}", sec_type[0]);
                }

                // SecurityResult: OK
                stream
                    .write_all(&0u32.to_be_bytes())
                    .await
                    .context("send security result")?;
            }
        }
    }

    // ClientInit
    let mut client_init = [0u8; 1];
    stream
        .read_exact(&mut client_init)
        .await
        .context("read ClientInit")?;

    // ServerInit
    let name = b"kmsvnc";
    let mut server_init = Vec::with_capacity(24 + name.len());
    server_init.extend_from_slice(&width.to_be_bytes());
    server_init.extend_from_slice(&height.to_be_bytes());
    server_init.extend_from_slice(&PIXEL_FORMAT);
    server_init.extend_from_slice(&(name.len() as u32).to_be_bytes());
    server_init.extend_from_slice(name);
    stream
        .write_all(&server_init)
        .await
        .context("send ServerInit")?;

    tracing::info!("VNC handshake complete ({}x{})", width, height);

    // === Message loop ===

    let (reader, writer) = stream.into_split();
    // Bounded per-client buffering, flushed at every update boundary (including
    // empty updates). No timer, frame queue, or waiting to fill the buffer.
    let mut writer = BufWriter::with_capacity(64 * 1024, writer);
    let (update_req_tx, mut update_req_rx) = mpsc::channel::<bool>(4);
    let (pf_tx, pf_rx) = watch::channel(ClientPixelFormat::server_default());
    let (zrle_tx, zrle_rx) = watch::channel(false);

    let mut reader_handle = tokio::spawn(async move {
        let r = read_client_messages(reader, update_req_tx, input_tx, pf_tx, zrle_tx).await;
        if let Err(e) = &r {
            tracing::debug!("Client reader ended: {e}");
        }
        r
    });

    // Writer: each client tracks its own prev-sent buffer for diffing
    let mut prev_sent: Option<Arc<Vec<u8>>> = None;
    let mut encoder = None; // Lazily allocated, retained until disconnect.
    let w32 = width as u32;
    let h32 = height as u32;

    let writer_loop = async {
        loop {
            let mut incremental = match update_req_rx.recv().await {
                Some(v) => v,
                None => return Ok::<(), anyhow::Error>(()),
            };

            if incremental || prev_sent.is_none() {
                // Always wait for a fresh capture on the first request.
                if prev_sent.is_none() {
                    frame_rx.borrow_and_update();
                }
                // Wait for a new frame from the capture loop
                if frame_rx.changed().await.is_err() {
                    return Ok(());
                }
            }

            // Drain queued requests (coalesce)
            while let Ok(next) = update_req_rx.try_recv() {
                incremental &= next; // A full refresh must not be lost.
            }

            let frame = frame_rx.borrow_and_update().clone();

            let rects = if incremental {
                frame_diff::compute_dirty_rects(prev_sent.as_ref().map(|f| f.as_slice()), &frame, w32, h32)
            } else {
                // Non-incremental: full frame
                vec![Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    data: (*frame).clone(),
                }]
            };

            let rects = fit_update_rectangles(rects, &frame, width, height);
            prev_sent = Some(frame.clone());

            // Get current client pixel format
            let pf = pf_rx.borrow().clone();
            let need_convert = !pf.matches_server_default();
            let zrle_level = compression_level.filter(|_| *zrle_rx.borrow());

            // Build FramebufferUpdate
            let num_rects = u16::try_from(rects.len()).context("FramebufferUpdate rectangle count overflow")?;
            let mut hdr = [0u8; 4];
            hdr[0] = 0; // type
                        // hdr[1] = 0; // padding (already zero)
            hdr[2..4].copy_from_slice(&num_rects.to_be_bytes());
            writer.write_all(&hdr).await.context("write fb header")?;

            for rect in &rects {
                let mut rhdr = [0u8; 12];
                rhdr[0..2].copy_from_slice(&rect.x.to_be_bytes());
                rhdr[2..4].copy_from_slice(&rect.y.to_be_bytes());
                rhdr[4..6].copy_from_slice(&rect.width.to_be_bytes());
                rhdr[6..8].copy_from_slice(&rect.height.to_be_bytes());
                let encoding = if zrle_level.is_some() { zrle::ENCODING } else { 0 };
                rhdr[8..12].copy_from_slice(&encoding.to_be_bytes());
                writer.write_all(&rhdr).await.context("write rect header")?;

                let converted;
                let pixels = if need_convert {
                    converted = convert_pixels(&rect.data, &pf);
                    converted.as_slice()
                } else {
                    rect.data.as_slice()
                };
                if let Some(level) = zrle_level {
                    let encoder = encoder.get_or_insert_with(|| zrle::Encoder::new(level));
                    // Compression is CPU work; let the multithread runtime
                    // schedule input/other connections while this runs.
                    let compressed = tokio::task::block_in_place(|| encoder.encode(
                        pixels, usize::from(rect.width), usize::from(rect.height),
                        usize::from(pf.bpp / 8), pf.cpixel(),
                    ))?;
                    let len = u32::try_from(compressed.len()).context("ZRLE rectangle too large")?;
                    writer.write_all(&len.to_be_bytes()).await.context("write ZRLE length")?;
                    writer.write_all(&compressed).await.context("write ZRLE data")?;
                } else {
                    writer.write_all(pixels).await.context("write raw rect data")?;
                }
            }

            writer.flush().await.context("flush framebuffer update")?;
        }
    };

    tokio::select! {
        r = writer_loop => {
            reader_handle.abort();
            r
        }
        r = &mut reader_handle => r?,
    }
}

async fn read_client_messages(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    update_req_tx: mpsc::Sender<bool>,
    input_tx: mpsc::Sender<InputEvent>,
    pf_tx: watch::Sender<ClientPixelFormat>,
    zrle_tx: watch::Sender<bool>,
) -> Result<()> {
    loop {
        let mut msg_type = [0u8; 1];
        reader
            .read_exact(&mut msg_type)
            .await
            .context("read message type")?;

        match msg_type[0] {
            // SetPixelFormat
            0 => {
                let mut buf = [0u8; 19]; // 3 padding + 16 pixel format
                reader
                    .read_exact(&mut buf)
                    .await
                    .context("read SetPixelFormat")?;
                let pf = ClientPixelFormat::from_bytes(&buf[3..19]);
                if buf[6] == 0 || !pf.valid() { bail!("Unsupported client pixel format"); }
                tracing::info!(
                    "Client SetPixelFormat: {}bpp {}, r_shift={} g_shift={} b_shift={}, \
                     r_max={} g_max={} b_max={}",
                    pf.bpp,
                    if pf.big_endian { "BE" } else { "LE" },
                    pf.red_shift,
                    pf.green_shift,
                    pf.blue_shift,
                    pf.red_max,
                    pf.green_max,
                    pf.blue_max,
                );
                let _ = pf_tx.send(pf);
            }
            // SetEncodings
            2 => {
                let mut buf = [0u8; 3]; // 1 padding + 2 number-of-encodings
                reader
                    .read_exact(&mut buf)
                    .await
                    .context("read SetEncodings header")?;
                let num_enc = u16::from_be_bytes([buf[1], buf[2]]) as usize;
                let mut enc_buf = vec![0u8; num_enc * 4];
                reader
                    .read_exact(&mut enc_buf)
                    .await
                    .context("read SetEncodings body")?;
                let supports = enc_buf.chunks_exact(4).any(|e| e == zrle::ENCODING.to_be_bytes());
                let _ = zrle_tx.send(supports);
            }
            // FramebufferUpdateRequest
            3 => {
                let mut buf = [0u8; 9];
                reader
                    .read_exact(&mut buf)
                    .await
                    .context("read FramebufferUpdateRequest")?;
                let incremental = buf[0] != 0;
                let _ = update_req_tx.send(incremental).await;
            }
            // KeyEvent
            4 => {
                let mut buf = [0u8; 7];
                reader.read_exact(&mut buf).await.context("read KeyEvent")?;
                let down = buf[0] != 0;
                let keysym = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]);
                let _ = input_tx.send(InputEvent::Key { down, keysym }).await;
            }
            // PointerEvent
            5 => {
                let mut buf = [0u8; 5];
                reader
                    .read_exact(&mut buf)
                    .await
                    .context("read PointerEvent")?;
                let button_mask = buf[0];
                let x = u16::from_be_bytes([buf[1], buf[2]]);
                let y = u16::from_be_bytes([buf[3], buf[4]]);
                let _ = input_tx
                    .send(InputEvent::Pointer { button_mask, x, y })
                    .await;
            }
            // ClientCutText
            6 => {
                let mut buf = [0u8; 7];
                reader
                    .read_exact(&mut buf)
                    .await
                    .context("read ClientCutText header")?;
                let len = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]) as usize;
                let mut text_buf = vec![0u8; len];
                reader
                    .read_exact(&mut text_buf)
                    .await
                    .context("read ClientCutText body")?;
            }
            other => {
                bail!("Unknown client message type: {other}");
            }
        }
    }
}

#[cfg(test)]
mod update_delivery_tests {
    use super::*;

    #[test]
    fn protocol_count_overflow_refreshes_every_pixel_instead_of_dropping_tiles() {
        let rects = (0..=u16::MAX).map(|_| Rect {
            x: 0, y: 0, width: 0, height: 0, data: Vec::new(),
        }).collect();
        let frame = vec![9; 2 * 4];
        let fitted = fit_update_rectangles(rects, &frame, 2, 1);
        assert_eq!(fitted.len(), 1);
        assert_eq!((fitted[0].x, fitted[0].y, fitted[0].width, fitted[0].height), (0, 0, 2, 1));
        assert_eq!(fitted[0].data, frame);
    }

    #[test]
    fn normal_update_regions_are_not_recopied() {
        let data = vec![1; 4];
        let pointer = data.as_ptr();
        let fitted = fit_update_rectangles(vec![Rect { x: 0, y: 0, width: 1, height: 1, data }], &[1; 4], 1, 1);
        assert_eq!(fitted[0].data.as_ptr(), pointer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nodelay_and_small_full_or_empty_updates_are_delivered_without_waiting() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = std::net::TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        client.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let server = server.into_std().unwrap();
        let option_probe = server.try_clone().unwrap();
        let server = TcpStream::from_std(server).unwrap();
        let pixels = Arc::new(vec![17, 34, 51, 255]);
        let (frames, receiver) = watch::channel(pixels.clone());
        let (input, _events) = mpsc::channel(1);
        let handler = tokio::spawn(handle_client(server, 1, 1, receiver, input, None, Some(3)));
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let publisher = std::thread::spawn(move || {
            for _ in 0..400 {
                if done.load(Ordering::Relaxed) || frames.send(pixels.clone()).is_err() { break; }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut banner = [0; 12]; client.read_exact(&mut banner)?;
            assert_eq!(&banner, b"RFB 003.008\n");
            client.write_all(&banner)?;
            let mut security = [0; 2]; client.read_exact(&mut security)?;
            assert_eq!(security, [1, 1]); client.write_all(&[1])?;
            let mut status = [0; 4]; client.read_exact(&mut status)?; assert_eq!(status, [0; 4]);
            client.write_all(&[1])?;
            let mut init = [0; 24]; client.read_exact(&mut init)?;
            let name_len = u32::from_be_bytes(init[20..24].try_into().unwrap()) as usize;
            let mut name = vec![0; name_len]; client.read_exact(&mut name)?;
            client.write_all(&[2, 0, 0, 1, 0, 0, 0, 0])?; // RAW
            client.write_all(&[3, 0, 0, 0, 0, 0, 0, 1, 0, 1])?;
            let mut update = [0; 4]; client.read_exact(&mut update)?;
            assert_eq!(update, [0, 0, 0, 1]);
            let mut rect = [0; 12]; client.read_exact(&mut rect)?;
            assert_eq!(rect, [0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
            let mut pixel = [0; 4]; client.read_exact(&mut pixel)?;
            assert_eq!(pixel, [17, 34, 51, 255]);
            client.write_all(&[3, 1, 0, 0, 0, 0, 0, 1, 0, 1])?;
            client.read_exact(&mut update)?; assert_eq!(update, [0; 4]);
            Ok(())
        }).await;
        stop.store(true, Ordering::Relaxed);
        publisher.join().unwrap();
        assert!(option_probe.nodelay().unwrap());
        result.unwrap().unwrap();
        let _ = handler.await.unwrap(); // clean EOF or frame-channel shutdown
    }
}

#[cfg(test)]
mod pixel_format_tests {
    use super::*;

    #[test]
    fn cpixel_layouts_and_validation() {
        let mut pf = ClientPixelFormat::server_default();
        assert!(pf.valid());
        assert_eq!(pf.cpixel(), 0..3);
        pf.big_endian = true;
        assert_eq!(pf.cpixel(), 1..4);
        pf.red_shift = 24;
        pf.green_shift = 16;
        pf.blue_shift = 8;
        assert!(pf.valid());
        assert_eq!(pf.cpixel(), 0..3);
        pf.big_endian = false;
        assert_eq!(pf.cpixel(), 1..4);
        pf.bpp = 16;
        pf.depth = 16;
        pf.red_max = 31;
        pf.green_max = 63;
        pf.blue_max = 31;
        pf.red_shift = 11;
        pf.green_shift = 5;
        pf.blue_shift = 0;
        assert!(pf.valid());
        assert_eq!(pf.cpixel(), 0..2);
        pf.red_shift = 31;
        assert!(!pf.valid());
    }
}
