//! RFB 3.3, 3.7 and 3.8 over a dedicated SSH direct-tcpip channel (RFC 6143).
//! The UI supplies clipboard text only on explicit user actions.
pub mod clipboard;
mod picture;
use anyhow::{Result, bail, ensure};
use des::{
    Des,
    cipher::{Block, BlockCipherEncrypt, KeyInit},
};
pub use picture::Depth;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

pub type Frame = SharedPixelBuffer<Rgba8Pixel>;
pub enum Status {
    Connecting,
    Password,
    Desktop(Frame, Depth),
    Closed(String),
}
pub enum Input {
    Password(Zeroizing<String>),
    Paste(clipboard::Paste),
    Key(u32, bool),
    Pointer(u8, u16, u16),
}

fn new_frame(w: u16, h: u16) -> Result<Frame> {
    let (w, h) = (u32::from(w), u32::from(h));
    ensure!(
        w > 0 && h > 0 && w <= 8192 && h <= 8192 && w * h <= 16_777_216,
        "Unsupported desktop size ({w} × {h})"
    );
    Ok(Frame::new(w, h))
}

fn response(password: &str, challenge: &mut [u8; 16]) {
    // Classic VNC uses the first eight bytes with reversed bit order.
    let mut key = Zeroizing::new([0u8; 8]);
    for (byte, src) in key.iter_mut().zip(password.bytes()) {
        *byte = src.reverse_bits();
    }
    let cipher = Des::new((&*key).into());
    for block in challenge.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(<&mut Block<Des>>::from(block));
    }
}

async fn skip(r: &mut (impl AsyncRead + Unpin), count: u64) -> Result<()> {
    ensure!(count <= 4 * 1024 * 1024, "VNC message too large");
    ensure!(
        tokio::io::copy(&mut r.take(count), &mut tokio::io::sink()).await? == count,
        "VNC connection closed"
    );
    Ok(())
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    state: &watch::Sender<Status>,
    inputs: &mut mpsc::Receiver<Input>,
) -> Result<Frame> {
    let mut banner = [0; 12];
    io.read_exact(&mut banner).await?;
    ensure!(
        &banner[..8] == b"RFB 003."
            && banner[11] == b'\n'
            && banner[8..11].iter().all(u8::is_ascii_digit),
        "Expected a VNC server"
    );
    let minor = std::str::from_utf8(&banner[8..11])?.parse::<u16>()?;
    ensure!(minor >= 3, "Unsupported VNC version");
    let version = match minor {
        3..=6 => 3,
        7 => 7,
        _ => 8,
    };
    io.write_all(format!("RFB 003.{version:03}\n").as_bytes())
        .await?;
    let unsupported = "This server requires a different security type. Try the external viewer.";
    let auth = if version == 3 {
        io.read_u32().await?
    } else {
        let n = io.read_u8().await?;
        ensure!(n > 0, "VNC server refused the connection");
        let mut types = vec![0; n as usize];
        io.read_exact(&mut types).await?;
        let choice = if types.contains(&2) {
            2
        } else if types.contains(&1) {
            1
        } else {
            bail!(unsupported)
        };
        io.write_u8(choice).await?;
        u32::from(choice)
    };
    match auth {
        1 => {}
        2 => {
            let mut challenge = [0; 16];
            io.read_exact(&mut challenge).await?;
            state.send_replace(Status::Password);
            let Some(Input::Password(password)) = inputs.recv().await else {
                bail!("VNC login cancelled")
            };
            state.send_replace(Status::Connecting);
            response(&password, &mut challenge);
            drop(password);
            io.write_all(&challenge).await?;
        }
        0 => bail!("VNC server refused the connection"),
        _ => bail!(unsupported),
    }
    if version == 8 || auth == 2 {
        ensure!(
            io.read_u32().await? == 0,
            "VNC login failed. Check the password and reconnect."
        );
    }
    io.write_u8(1).await?; // Share the desktop with existing viewers.
    let frame = new_frame(io.read_u16().await?, io.read_u16().await?)?;
    skip(io, 16).await?;
    let len = io.read_u32().await?;
    skip(io, len.into()).await?;
    // Start with true colour. Request CopyRect, Raw, DesktopSize and extended clipboard.
    io.write_all(&Depth::High.format()).await?;
    io.write_all(&[
        2, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0, 255, 255, 255, 33, 0xc0, 0xa1, 0xe5, 0xce,
    ])
    .await?;
    Ok(frame)
}

async fn update(
    r: &mut (impl AsyncRead + Unpin),
    frame: &mut Frame,
    depth: Depth,
) -> Result<(bool, usize)> {
    let mut raw_bytes = 0;
    r.read_u8().await?;
    let count = r.read_u16().await?;
    let mut resized = false;
    // Bound work per update, including repeated CopyRect operations that
    // otherwise require very little network traffic to trigger large copies.
    let mut budget = 4 * 16_777_216usize;
    for idx in 0..count {
        let (x, y, w, h) = (
            r.read_u16().await?,
            r.read_u16().await?,
            r.read_u16().await?,
            r.read_u16().await?,
        );
        let encoding = r.read_i32().await?;
        if encoding == -223 {
            ensure!(idx + 1 == count, "Invalid desktop resize");
            *frame = new_frame(w, h)?;
            resized = true;
            continue;
        }
        let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
        let (width, height) = (frame.width() as usize, frame.height() as usize);
        ensure!(x + w <= width && y + h <= height, "Invalid VNC rectangle");
        ensure!(w > 0 && h > 0 && w * h <= budget, "Invalid VNC update size");
        budget -= w * h;
        let pixels = frame.make_mut_bytes();
        match encoding {
            0 => {
                raw_bytes += w * h * depth.bytes();
                for line in y..y + h {
                    let offset = 4 * (line * width + x);
                    let row = &mut pixels[offset..offset + 4 * w];
                    r.read_exact(&mut row[..w * depth.bytes()]).await?;
                    depth.expand(row);
                }
            }
            1 => {
                let (sx, sy) = (r.read_u16().await? as usize, r.read_u16().await? as usize);
                ensure!(
                    sx + w <= width && sy + h <= height,
                    "Invalid VNC copy source"
                );
                for line in 0..h {
                    let offset = if sy < y { h - 1 - line } else { line };
                    let from = 4 * ((sy + offset) * width + sx);
                    pixels.copy_within(from..from + 4 * w, 4 * ((y + offset) * width + x));
                }
            }
            _ => bail!("Unsupported VNC encoding {encoding}"),
        }
    }
    Ok((resized, raw_bytes))
}

pub async fn run<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    state: &watch::Sender<Status>,
    mut inputs: mpsc::Receiver<Input>,
    mut clipboard: clipboard::Peer,
    quality: watch::Receiver<Option<Depth>>,
) -> Result<()> {
    let mut frame = tokio::time::timeout(
        Duration::from_secs(90),
        handshake(&mut io, state, &mut inputs),
    )
    .await
    .map_err(|_| anyhow::anyhow!("VNC login timed out"))??;
    let (read, mut write) = tokio::io::split(io);
    let mut read = BufReader::new(read);
    // Keep partial rectangle reads alive while sending keys and mouse events.
    let (requests, mut next) = mpsc::channel(1);
    let (messages, mut clips) = mpsc::channel(1);
    let receive = async {
        let mut full = true;
        let mut depth = Depth::High;
        let mut auto = picture::Auto::default();
        let mut next_depth = quality.borrow().unwrap_or(depth);
        loop {
            let change = (depth != next_depth).then_some(next_depth);
            depth = next_depth;
            requests
                .send((
                    full || change.is_some(),
                    frame.width() as u16,
                    frame.height() as u16,
                    change,
                ))
                .await?;
            loop {
                match read.read_u8().await? {
                    0 => break,
                    1 => {
                        skip(&mut read, 3).await?;
                        let n = read.read_u16().await?;
                        skip(&mut read, 6 * u64::from(n)).await?;
                    }
                    2 => {} // Bell
                    3 => {
                        messages.send(clipboard::receive(&mut read).await?).await?;
                    }
                    _ => bail!("Unknown VNC message"),
                }
            }
            let started = std::time::Instant::now();
            let (resized, bytes) = update(&mut read, &mut frame, depth).await?;
            let elapsed = started.elapsed();
            full = resized;
            if !full {
                state.send_replace(Status::Desktop(frame.clone(), depth));
            }
            // Never reinterpret a rectangle already on the wire. Switch only
            // between completed updates, then request the same dimensions in full.
            next_depth = quality
                .borrow()
                .unwrap_or_else(|| auto.choose(depth, bytes, elapsed, std::time::Instant::now()));
        }
    };
    let send = async {
        // Throttle frame requests, not the reader. Clipboard notifications
        // can immediately follow a frame, even on an otherwise idle desktop.
        let mut frame_due = tokio::time::Instant::now();
        loop {
            tokio::select! {
                Some((full,w,h,change)) = async {
                    if frame_due > tokio::time::Instant::now() {
                        tokio::time::sleep_until(frame_due).await;
                    }
                    next.recv().await
                } => {
                    if let Some(depth) = change {write.write_all(&depth.format()).await?;}
                    write.write_all(&[3, u8::from(!full),0,0,0,0]).await?;
                    write.write_u16(w).await?;
                    write.write_u16(h).await?;
                    frame_due = tokio::time::Instant::now() + Duration::from_millis(20);
                }
                Some(msg) = clips.recv() => clipboard.handle(&mut write, msg).await?,
                event = inputs.recv() => match event {
                    Some(Input::Paste(paste)) => clipboard.paste(&mut write, paste).await?,
                    Some(Input::Key(code,down)) => {
                        write.write_all(&[4,down as u8,0,0]).await?;
                        write.write_u32(code).await?;
                    }
                    Some(Input::Pointer(mask,x,y)) => {
                        write.write_all(&[5,mask]).await?;
                        write.write_u16(x).await?;
                        write.write_u16(y).await?;
                    }
                    Some(Input::Password(_)) => continue,
                    None => return Ok(()),
                }
            }
            write.flush().await?;
        }
    };
    tokio::select! { result = receive => result, result = send => result }
}

// Slint special keys to X11 keysyms used by RFB.
pub fn keysym(c: char) -> Option<u32> {
    Some(match c as u32 {
        8 => 0xff08,
        9 => 0xff09,
        10 | 13 => 0xff0d,
        27 => 0xff1b,
        127 => 0xffff,
        16 => 0xffe1,
        21 => 0xffe2,
        18 => 0xffe9,
        19 => 0xfe03,
        17 | 22 if cfg!(target_os = "macos") => 0xffeb,
        23 | 24 if cfg!(target_os = "macos") => 0xffe3,
        17 | 22 => 0xffe3,
        23 | 24 => 0xffeb,
        0xf700 => 0xff52,
        0xf701 => 0xff54,
        0xf702 => 0xff51,
        0xf703 => 0xff53,
        0xf727 => 0xff63,
        0xf729 => 0xff50,
        0xf72b => 0xff57,
        0xf72c => 0xff55,
        0xf72d => 0xff56,
        n @ 0xf704..=0xf71b => 0xffbe + n - 0xf704,
        n if (0xf700..=0xf8ff).contains(&n) => return None,
        _ if c.is_control() => return None,
        n @ 0..=255 => n,
        n => 0x01000000 | n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_and_modern_no_password_handshakes() {
        for version in [3, 7, 8] {
            let (mut client, mut server) = tokio::io::duplex(256);
            let (state, _) = watch::channel(Status::Connecting);
            let (_tx, mut rx) = mpsc::channel(1);
            server
                .write_all(format!("RFB 003.{version:03}\n").as_bytes())
                .await
                .unwrap();
            if version == 3 {
                server.write_u32(1).await.unwrap();
            } else {
                server.write_all(&[1, 1]).await.unwrap();
            }
            if version == 8 {
                server.write_u32(0).await.unwrap();
            }
            server.write_all(&[0, 5, 0, 4]).await.unwrap();
            server.write_all(&[0; 20]).await.unwrap();
            server.shutdown().await.unwrap();
            let frame = handshake(&mut client, &state, &mut rx).await.unwrap();
            assert_eq!((frame.width(), frame.height()), (5, 4));
        }
    }

    #[tokio::test]
    async fn malformed_frames_and_unsupported_authentication_are_rejected() {
        assert!(new_frame(0, 1).is_err());
        assert!(new_frame(u16::MAX, u16::MAX).is_err());
        let mut frame = new_frame(2, 2).unwrap();
        let outside = [0, 0, 1, 0, 1, 0, 0, 0, 2, 0, 1, 0, 0, 0, 0];
        assert!(
            update(&mut outside.as_slice(), &mut frame, Depth::High)
                .await
                .is_err()
        );
        let (mut client, mut server) = tokio::io::duplex(256);
        let (state, _) = watch::channel(Status::Connecting);
        let (_tx, mut rx) = mpsc::channel(1);
        server.write_all(b"RFB 003.008\n\x01\x13").await.unwrap();
        server.shutdown().await.unwrap();
        assert!(
            handshake(&mut client, &state, &mut rx)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("external viewer")
        );
    }

    #[tokio::test]
    async fn overlapping_copy_and_resize() {
        let mut f = new_frame(1, 3).unwrap();
        let raw = [
            0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 3, 0, 0, 0, 0, 1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0,
        ];
        assert!(
            !update(&mut raw.as_slice(), &mut f, Depth::High)
                .await
                .unwrap()
                .0
        );
        let copy = [0, 0, 1, 0, 0, 0, 1, 0, 1, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0];
        assert!(
            !update(&mut copy.as_slice(), &mut f, Depth::High)
                .await
                .unwrap()
                .0
        );
        assert_eq!(f.as_bytes(), &[1, 2, 3, 255, 1, 2, 3, 255, 4, 5, 6, 255]);
        let resize = [0, 0, 1, 0, 0, 0, 0, 0, 2, 0, 4, 255, 255, 255, 33];
        assert!(
            update(&mut resize.as_slice(), &mut f, Depth::High)
                .await
                .unwrap()
                .0
        );
        assert_eq!((f.width(), f.height()), (2, 4));
    }
}
